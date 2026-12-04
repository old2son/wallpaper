//! 用 Windows 自带的 Shell 缩略图接口取预览图。
//!
//! 为什么不用解码库：界面上要预览的东西分三类（静态图、mp4、gif），
//! 自己解码意味着要么引入 `image` crate 还要再给视频找一套抽帧方案
//! （mpv 抓帧得额外起一个进程），要么只做一半。而 `IShellItemImageFactory`
//! 是资源管理器画缩略图用的**同一套**接口，系统已装好的解码器和缩略图
//! 提供者全都能复用，**零新依赖**，一条路径覆盖全部格式。
//!
//! 代价也要说清楚：它依赖系统的缩略图提供者。jpg/png/mp4 由 Windows 自带，
//! 一定有；mkv / webm 这类要看系统装了没有，没有就直接失败。调用方拿到
//! `Err` 时要显示占位框，而不能当成"文件损坏"。
//!
//! 线程约束：`GetImage` 是同步的，视频首帧可能要几百毫秒。所以本模块
//! **故意不做缓存、也不做线程内自旋**，只提供一个纯函数，由调用方丢到
//! 后台线程里跑（见 `ui::app` 的预览加载）。COM 也在本函数内部初始化，
//! 因为 `CoInitializeEx` 是**按线程**生效的。

use std::ffi::c_void;
use std::path::Path;

use anyhow::{bail, Context, Result};
use windows::core::PCWSTR;
use windows::Win32::Foundation::SIZE;
use windows::Win32::Graphics::Gdi::{
    DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, DIB_RGB_COLORS, HBITMAP, HGDIOBJ,
};
use windows::Win32::System::Com::{
    CoInitializeEx, CoUninitialize, IBindCtx, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
};
use windows::Win32::UI::Shell::{
    IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK, SIIGBF_RESIZETOFIT,
    SIIGBF_THUMBNAILONLY,
};

/// 一张已经转成 egui 能直接吃的预览图。
///
/// 像素格式固定 RGBA8、行优先、长度 `width * height * 4`：
/// 这是 [`eframe::egui::ColorImage::from_rgba_unmultiplied`] 的要求，
/// 在平台层就转换好，UI 层就不用碰 BGRA 这种细节。
pub struct Thumbnail {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// 把路径整理成 Shell 解析器能接受的绝对路径。
///
/// 三条约束，每条都对应一次实测踩坑：
///
/// 1. **必须是绝对路径**：给相对路径会返回 `0x80070002`，哪怕当前目录下
///    确实有那个文件。
/// 2. **不能是 `\\?\` verbatim 路径**：`canonicalize` 会加上这个前缀，
///    Shell 解析器不认，所以这里自己拼而不用它。
/// 3. **分隔符必须统一成反斜杠**：`PathBuf` 允许 `F:/dir\a.jpg` 这种混合写法，
///    但 `SHCreateItemFromParsingName` 会直接报 `0x80070057`（参数错误）。
///    用户从配置文件里手写的路径、或 Python 之类写出的正斜杠路径都会踩这条。
fn shell_path(path: &Path) -> Result<std::path::PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .context("取当前工作目录失败")?
            .join(path)
    };
    Ok(std::path::PathBuf::from(
        absolute.to_string_lossy().replace('/', "\\"),
    ))
}

/// 取 `path` 的缩略图，最长边不超过 `max_edge`。
///
/// `max_edge` 给的是"想要的显示尺寸"，实际返回可能更小（系统按原图比例
/// 缩放，且不会无谓放大）——所以调用方必须按返回的宽高算显示尺寸，
/// 不能假设它就等于 `max_edge`。
pub fn load(path: &Path, max_edge: u32) -> Result<Thumbnail> {
    if max_edge == 0 {
        bail!("缩略图尺寸不能为 0");
    }

    let _com = ComGuard::init();

    let absolute = shell_path(path)?;
    let wide = to_wide(&absolute.to_string_lossy());

    // SAFETY: wide 以 NUL 结尾且在本函数内存活；`None` 表示不需要绑定上下文。
    let factory: IShellItemImageFactory =
        unsafe { SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None::<&IBindCtx>) }
            .with_context(|| format!("系统不认识这个路径：{}", absolute.display()))?;

    let size = SIZE {
        cx: max_edge as i32,
        cy: max_edge as i32,
    };

    // 先严格要求"真缩略图"：只要缩略图，不要文件类型图标。
    // 拿到图标当预览会误导用户——他以为那是视频画面，其实是个 mkv 图标。
    // SAFETY: factory 已创建成功，size 合法。
    let bitmap = match unsafe { factory.GetImage(size, SIIGBF_THUMBNAILONLY | SIIGBF_BIGGERSIZEOK) }
    {
        Ok(bitmap) => bitmap,
        Err(_) => {
            // 没有缩略图提供者时（典型是 mkv / webm），退回"允许缩放原图"，
            // 也就是让系统自己决定能不能画。仍然失败就如实报错，
            // 由界面显示"无法预览"，不编造一张图。
            unsafe { factory.GetImage(size, SIIGBF_RESIZETOFIT | SIIGBF_BIGGERSIZEOK) }
                .with_context(|| format!("系统无法为该文件生成缩略图：{}", absolute.display()))?
        }
    };

    // 从这里开始必须释放 bitmap，用守卫保证任何分支都不漏。
    let _bitmap_guard = BitmapGuard(bitmap);
    to_thumbnail(bitmap)
}

/// 把 HBITMAP 转成 RGBA8。
fn to_thumbnail(bitmap: HBITMAP) -> Result<Thumbnail> {
    let mut info: BITMAP = BITMAP::default();

    // SAFETY: info 是栈上的合法 BITMAP，GetObjectW 只往里写数据。
    let copied = unsafe {
        GetObjectW(
            HGDIOBJ(bitmap.0),
            std::mem::size_of::<BITMAP>() as i32,
            Some(&mut info as *mut _ as *mut c_void),
        )
    };
    if copied == 0 {
        bail!("读取位图信息失败");
    }

    let width = info.bmWidth;
    let height = info.bmHeight;
    if width <= 0 || height <= 0 {
        bail!("缩略图尺寸异常：{width}x{height}");
    }

    // 负高度 = 自上而下存储。Shell 返回的位图是自下而上的，所以这里故意
    // 用负高度让 GetDIBits 直接给我们正序的行，省一次整块翻转。
    let mut dib = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut buffer = vec![0u8; width as usize * height as usize * 4];

    // GetDIBits 需要 DC，但 32 位 BI_RGB 的转换跟设备无关，用屏幕 DC 就够。
    // SAFETY: buffer 容量与上面申报的宽高严格匹配；DC 用完立刻释放。
    let screen = unsafe { GetDC(None) };
    if screen.is_invalid() {
        bail!("GetDC 失败，无法读取缩略图像素");
    }
    let lines = unsafe {
        GetDIBits(
            screen,
            bitmap,
            0,
            height as u32,
            Some(buffer.as_mut_ptr() as *mut c_void),
            &mut dib,
            DIB_RGB_COLORS,
        )
    };
    // SAFETY: screen 由 GetDC 取得，必须配对 ReleaseDC。
    unsafe { ReleaseDC(None, screen) };

    if lines == 0 {
        bail!("GetDIBits 失败，无法读取缩略图像素");
    }

    // BGRA → RGBA。
    //
    // alpha 要单独处理：Shell 有些提供者输出 32 位位图但 alpha 通道全是 0。
    // 直接把这种数据交给 egui，会得到一张**完全透明**的图——看起来就像
    // "缩略图加载失败"，其实是 alpha 没用。检测到全 0 就当不透明处理。
    let mut any_alpha = false;
    for pixel in buffer.chunks_exact_mut(4) {
        pixel.swap(0, 2);
        if pixel[3] != 0 {
            any_alpha = true;
        }
    }
    if !any_alpha {
        for pixel in buffer.chunks_exact_mut(4) {
            pixel[3] = 255;
        }
    }

    Ok(Thumbnail {
        width: width as u32,
        height: height as u32,
        pixels: buffer,
    })
}

/// COM 初始化守卫。
///
/// 缩略图接口是 COM 对象，调用前必须在本线程初始化 COM。本模块由后台
/// 线程调用，那个线程可能是复用的，也可能是新的，所以每次进来都初始化、
/// 离开就反初始化——`CoUninitialize` 与 `CoInitializeEx` 必须成对，
/// 多调会把别的组件初始化过的 COM 拆掉。
struct ComGuard {
    /// 只有**这次调用**真的把计数加上去时才能 Uninitialize。
    /// `RPC_E_CHANGED_MODE` 说明线程已经是另一种模型，COM 可用但不是我们
    /// 初始化的，这时反初始化会把别人的环境拆掉。
    owns_init: bool,
}

impl ComGuard {
    fn init() -> Self {
        // SAFETY: 无参数副作用；返回值只用来判断是否需要配对释放。
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        // S_OK / S_FALSE 都表示"本线程现在可用 COM"，需要配对 Uninitialize。
        Self {
            owns_init: hr.is_ok(),
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.owns_init {
            // SAFETY: 与上面的 CoInitializeEx 严格配对。
            unsafe { CoUninitialize() };
        }
    }
}

/// HBITMAP 释放守卫。Shell 返回的位图归调用方所有，不释放就是一次泄漏。
struct BitmapGuard(HBITMAP);

impl Drop for BitmapGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: 句柄由 GetImage 创建，且只在这里释放一次。
            // DeleteObject 返回 BOOL（成功与否），失败也没别的补救手段，
            // 显式忽略返回值，避免 `unused_must_use` 告警。
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.0 .0));
            }
        }
    }
}

fn to_wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 尺寸为零时直接报错() {
        // 传 0 会让 GetImage 的行为依赖系统实现，不如自己拒绝。
        // 用 `err()` 而不是 `unwrap_err()`：`Thumbnail` 不该为了测试去
        // derive Debug（那会把整块像素打进失败信息里）。
        let err = load(Path::new(r"C:\不存在.png"), 0)
            .err()
            .expect("尺寸为 0 应当被拒绝");
        assert!(err.to_string().contains("不能为 0"), "实际：{err}");
    }

    #[test]
    fn 不存在的文件返回错误() {
        // 这是界面能显示"无法预览"而不是崩溃的前提。
        let err = load(Path::new(r"C:\这个路径肯定不存在\a.png"), 64)
            .err()
            .expect("不存在的文件应当返回错误");
        let text = format!("{err:#}");
        assert!(!text.is_empty(), "错误信息不能为空，否则界面上没字可显示");
    }

    #[test]
    fn 混合分隔符会被统一成反斜杠() {
        // 实测踩坑：`F:/dir\a.jpg` 这种混合写法会让
        // SHCreateItemFromParsingName 返回 0x80070057（参数错误）。
        // 配置文件里手写的正斜杠路径就会走到这里。
        let fixed = shell_path(Path::new(r"F:/MyProject/test-wallpaper\a.jpg")).expect("应成功");
        assert_eq!(
            fixed.to_string_lossy(),
            r"F:\MyProject\test-wallpaper\a.jpg"
        );
    }

    #[test]
    fn 相对路径会被补成绝对路径() {
        let fixed = shell_path(Path::new("a.png")).expect("应成功");
        assert!(fixed.is_absolute(), "Shell 只认绝对路径：{fixed:?}");
    }
}
