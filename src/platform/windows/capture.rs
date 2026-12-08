//! 屏幕捕获：把当前桌面抓成一张 BMP。
//!
//! # 为什么需要它
//!
//! 这个项目里所有"画面对不对"的结论，最终都要落到**屏幕上真的出现了什么**。
//! 窗口属性、API 返回值、甚至回读校验都可能骗人（壁纸那个坑就是典型：
//! 回读成功但 GIF 只显示第一帧）。
//!
//! 之前试过用 PowerShell + `Add-Type` 调 .NET 截屏，被安全策略拦掉了。
//! 这里改用纯 GDI：`BitBlt` 从屏幕 DC 复制到 DIB 区，再自己写 BMP 文件头。
//! 零外部依赖，也不依赖任何脚本运行时。
//!
//! # 关键技术点
//!
//! - **必须带 `CAPTUREBLT`**：不带的话，带 `WS_EX_LAYERED` 的窗口（以及很多
//!   硬件叠加层）不会被复制进来。我们的壁纸窗口正是分层窗口，少了这个标志
//!   会抓到一张"壁纸窗口不存在"的假图。
//! - **DIB 用负高度**：表示自上而下存储，和 BMP 的行序一致，省一次翻转。
//! - 写出 24 位 BMP：32 位 BMP 的 alpha 通道在多数软件里不受支持，会显示成
//!   全黑或半透明，反而干扰判断。

use std::ffi::c_void;
use std::path::Path;

use anyhow::{bail, Context, Result};
use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, GetMonitorInfoW,
    MonitorFromPoint, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT,
    DIB_RGB_COLORS, HGDIOBJ, MONITORINFO, MONITOR_DEFAULTTOPRIMARY, SRCCOPY,
};
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowRect, GetWindowTextW, IsIconic, ShowWindow, SW_RESTORE,
};

/// `PW_RENDERFULLCONTENT`：让 `PrintWindow` 走 DWM 的完整内容渲染。
///
/// 不加这个标志时，DWM 合成的窗口（含所有 GPU 渲染的界面）只能抓到一片黑。
const PW_RENDERFULLCONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(0x0000_0002);

/// 抓**指定窗口**的内容并写成 24 位 BMP，返回图片尺寸。
///
/// 和 [`capture_screen_to_bmp`] 的区别：屏幕截图只能看到"最上面那个"，
/// 一旦桌面上有个置顶小工具（比如各种悬浮窗），界面下半截就永远抓不到；
/// `PrintWindow` 直接从窗口自己的渲染结果取图，被盖住也照样完整。
pub fn capture_window_to_bmp(title: &str, path: &Path) -> Result<(i32, i32)> {
    // 为什么不用 `FindWindowW`：它返回**第一个**标题匹配的窗口，而 eframe
    // 会额外建几个继承同一标题的辅助窗口（实测抓到过一个 160x28 的），
    // 抓到那个就等于什么都没抓到。这里枚举所有同名窗口，取面积最大的。
    let hwnd =
        find_largest_by_title(title).with_context(|| format!("没有找到标题为「{title}」的窗口"))?;

    // 最小化的窗口会被移到 (-32000,-32000) 且尺寸变成 160x28，
    // 直接抓只会得到一条边。先还原，再抓。
    // SAFETY: hwnd 有效；两个调用都只影响这一个窗口的状态。
    if unsafe { IsIconic(hwnd) }.as_bool() {
        log::info!("界面窗口处于最小化状态，先还原再抓取");
        unsafe {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        };
        std::thread::sleep(std::time::Duration::from_millis(300));
    }

    let mut rect = RECT::default();
    // SAFETY: hwnd 由 FindWindowW 得到且非空；rect 是有效的可写结构。
    unsafe { GetWindowRect(hwnd, &mut rect) }.context("读取窗口尺寸失败")?;
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    if width <= 0 || height <= 0 {
        bail!("窗口尺寸异常：{width}x{height}");
    }

    // SAFETY: 取屏幕 DC 只为"兼容 DC"的格式参考，用完由守卫释放。
    let screen = unsafe { GetDC(None) };
    if screen.is_invalid() {
        bail!("拿不到屏幕 DC");
    }
    let _screen_guard = ScreenDcGuard(screen);

    // SAFETY: 与屏幕 DC 兼容的内存 DC。
    let memory = unsafe { CreateCompatibleDC(Some(screen)) };
    if memory.is_invalid() {
        bail!("CreateCompatibleDC 失败");
    }
    let _memory_guard = MemoryDcGuard(memory);

    let info = BITMAPINFO {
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

    let mut bits: *mut c_void = std::ptr::null_mut();
    // SAFETY: info 已按 API 要求填好；bits 由系统填充为像素缓冲指针。
    let dib = unsafe { CreateDIBSection(Some(screen), &info, DIB_RGB_COLORS, &mut bits, None, 0) }
        .context("CreateDIBSection 失败")?;
    if bits.is_null() {
        // SAFETY: dib 刚创建成功，需要释放。
        unsafe {
            let _ = DeleteObject(HGDIOBJ(dib.0));
        }
        bail!("DIB 像素缓冲为空");
    }
    let _dib_guard = BitmapGuard(dib);

    // SAFETY: 把 DIB 选进内存 DC，PrintWindow 就会把窗口画到这块缓冲上。
    let previous = unsafe { SelectObject(memory, HGDIOBJ(dib.0)) };

    // SAFETY: hwnd / memory 均有效。
    let printed = unsafe { PrintWindow(hwnd, memory, PW_RENDERFULLCONTENT) };
    // SAFETY: 换回原位图，避免 DIB 被选在 DC 里就释放。
    if !previous.is_invalid() {
        unsafe { SelectObject(memory, previous) };
    }
    if !printed.as_bool() {
        bail!("PrintWindow 失败（窗口可能刚被销毁，或渲染后端不支持重定向绘制）");
    }

    // SAFETY: bits 指向 width*height*4 字节的 BGRA 缓冲，生命周期到 _dib_guard 释放为止。
    let pixels =
        unsafe { std::slice::from_raw_parts(bits as *const u8, (width * height * 4) as usize) };
    write_bmp_24(path, width, height, pixels)?;

    log::info!("窗口已捕获：{}（{width}x{height}）", path.display());
    Ok((width, height))
}

/// 抓主屏并写成 24 位 BMP，返回图片尺寸。
pub fn capture_screen_to_bmp(path: &Path) -> Result<(i32, i32)> {
    let (width, height) = primary_monitor_size();
    if width <= 0 || height <= 0 {
        bail!("主屏尺寸异常：{width}x{height}");
    }

    // SAFETY: GetDC(None) 取屏幕 DC，用完必须 ReleaseDC。这里用 Drop 守卫收尾。
    let screen = unsafe { GetDC(None) };
    if screen.is_invalid() {
        bail!("拿不到屏幕 DC（GetDC 返回无效句柄）");
    }
    let _screen_guard = ScreenDcGuard(screen);

    // SAFETY: 与屏幕 DC 兼容的内存 DC。
    let memory = unsafe { CreateCompatibleDC(Some(screen)) };
    if memory.is_invalid() {
        bail!("CreateCompatibleDC 失败");
    }
    let _memory_guard = MemoryDcGuard(memory);

    // 负高度 = 自上而下存像素，正好是 BMP 的行序。
    let info = BITMAPINFO {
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

    let mut bits: *mut c_void = std::ptr::null_mut();
    // SAFETY: info 已按 API 要求填好；bits 由系统填充为像素缓冲指针。
    let dib = unsafe { CreateDIBSection(Some(screen), &info, DIB_RGB_COLORS, &mut bits, None, 0) }
        .context("CreateDIBSection 失败（无法分配截图缓冲）")?;
    if bits.is_null() {
        // SAFETY: dib 刚创建成功，需要释放。
        unsafe {
            let _ = DeleteObject(HGDIOBJ(dib.0));
        }
        bail!("DIB 像素缓冲为空");
    }
    let _dib_guard = BitmapGuard(dib);

    // SAFETY: 把 DIB 选进内存 DC，之后往 DC 上画就是往这块缓冲写。
    let previous = unsafe { SelectObject(memory, HGDIOBJ(dib.0)) };

    // CAPTUREBLT 是关键：少了它抓不到分层窗口，会得到"我们的壁纸窗口看不见"
    // 这种假结论——正好是最需要看清的东西。
    // SAFETY: 两个 DC 都有效，尺寸来自主屏信息。
    if let Err(err) = unsafe {
        BitBlt(
            memory,
            0,
            0,
            width,
            height,
            Some(screen),
            0,
            0,
            SRCCOPY | CAPTUREBLT,
        )
    } {
        bail!("BitBlt 截图失败：{err}");
    }

    // SAFETY: 换回原来的位图，避免 DIB 被选在 DC 里就释放。
    if !previous.is_invalid() {
        unsafe { SelectObject(memory, previous) };
    }

    // SAFETY: bits 指向 width*height*4 字节的 BGRA 缓冲，生命周期到 _dib_guard 释放为止。
    let pixels =
        unsafe { std::slice::from_raw_parts(bits as *const u8, (width * height * 4) as usize) };
    write_bmp_24(path, width, height, pixels)?;

    log::info!("屏幕已捕获：{}（{width}x{height}）", path.display());
    Ok((width, height))
}

/// 枚举顶层窗口，返回标题完全匹配、面积最大的那个。
///
/// 同一标题在进程里可能对应多个窗口（主窗口 + 几个辅助窗口），
/// 取面积最大的那个才是用户看得见的界面。
fn find_largest_by_title(title: &str) -> Option<windows::Win32::Foundation::HWND> {
    struct Finder {
        title: Vec<u16>,
        best: Option<windows::Win32::Foundation::HWND>,
        best_area: i64,
    }

    unsafe extern "system" fn callback(
        hwnd: windows::Win32::Foundation::HWND,
        lparam: windows::Win32::Foundation::LPARAM,
    ) -> windows::core::BOOL {
        // SAFETY: lparam 是本函数里传进来的 &mut Finder，回调期间一直有效。
        let finder = unsafe { &mut *(lparam.0 as *mut Finder) };
        let mut buffer = [0u16; 512];
        // SAFETY: buffer 是有效的可写切片。
        let len = unsafe { GetWindowTextW(hwnd, &mut buffer) };
        if len > 0 && buffer[..len as usize] == finder.title[..] {
            let mut rect = RECT::default();
            // SAFETY: rect 是有效的可写结构。
            if unsafe { GetWindowRect(hwnd, &mut rect) }.is_ok() {
                let area = (rect.right - rect.left) as i64 * (rect.bottom - rect.top) as i64;
                if area > finder.best_area {
                    finder.best_area = area;
                    finder.best = Some(hwnd);
                }
            }
        }
        windows::core::BOOL(1)
    }

    let mut finder = Finder {
        title: title.encode_utf16().collect(),
        best: None,
        best_area: 0,
    };
    // SAFETY: 回调只读窗口信息；finder 在调用期间不会被移动。
    let _ = unsafe {
        EnumWindows(
            Some(callback),
            windows::Win32::Foundation::LPARAM(&mut finder as *mut Finder as isize),
        )
    };

    finder.best
}

/// 主屏尺寸（物理像素）。
fn primary_monitor_size() -> (i32, i32) {
    // SAFETY: 只读查询。
    let monitor = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: info 的 cbSize 已填好。
    if unsafe { GetMonitorInfoW(monitor, &mut info) }.0 == 0 {
        return (0, 0);
    }
    let rect = info.rcMonitor;
    (rect.right - rect.left, rect.bottom - rect.top)
}

/// 把 BGRA 像素写成 24 位 BMP。
///
/// BMP 的行必须按 4 字节对齐，所以每行末尾可能要补 1~3 个 0。
fn write_bmp_24(path: &Path, width: i32, height: i32, bgra: &[u8]) -> Result<()> {
    let width = width as usize;
    let height = height as usize;
    let row_stride = (width * 3).div_ceil(4) * 4;
    let image_size = row_stride * height;
    let file_size = 14 + 40 + image_size;

    let mut out = Vec::with_capacity(file_size);
    // BITMAPFILEHEADER
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_size as u32).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // 保留
    out.extend_from_slice(&0u16.to_le_bytes()); // 保留
    out.extend_from_slice(&54u32.to_le_bytes()); // 像素数据偏移

    // BITMAPINFOHEADER
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(width as i32).to_le_bytes());
    // 正高度 = 自下而上。输入缓冲是自上而下的，所以下面倒着写行。
    out.extend_from_slice(&(height as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // 平面数
    out.extend_from_slice(&24u16.to_le_bytes()); // 位深
    out.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    out.extend_from_slice(&(image_size as u32).to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes()); // 72 DPI
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());

    let mut row = vec![0u8; row_stride];
    for y in (0..height).rev() {
        let src = &bgra[y * width * 4..(y + 1) * width * 4];
        for x in 0..width {
            // 源是 BGRA，BMP 要 BGR，正好前三个字节顺序一致。
            row[x * 3] = src[x * 4];
            row[x * 3 + 1] = src[x * 4 + 1];
            row[x * 3 + 2] = src[x * 4 + 2];
        }
        // 补齐到 4 字节边界。
        for byte in row.iter_mut().skip(width * 3) {
            *byte = 0;
        }
        out.extend_from_slice(&row);
    }

    std::fs::write(path, &out).with_context(|| format!("写入截图失败：{}", path.display()))?;
    Ok(())
}

// 三个释放守卫：GDI 句柄忘了释放会泄漏，而且截图这种东西往往在出错路径上，
// 用 Drop 兜住比在每个 return 前手写一遍可靠。

struct ScreenDcGuard(windows::Win32::Graphics::Gdi::HDC);

impl Drop for ScreenDcGuard {
    fn drop(&mut self) {
        // SAFETY: 与 GetDC(None) 配对。
        unsafe {
            let _ = windows::Win32::Graphics::Gdi::ReleaseDC(None, self.0);
        }
    }
}

struct MemoryDcGuard(windows::Win32::Graphics::Gdi::HDC);

impl Drop for MemoryDcGuard {
    fn drop(&mut self) {
        // SAFETY: 与 CreateCompatibleDC 配对。
        unsafe {
            let _ = DeleteDC(self.0);
        }
    }
}

struct BitmapGuard(windows::Win32::Graphics::Gdi::HBITMAP);

impl Drop for BitmapGuard {
    fn drop(&mut self) {
        // SAFETY: 与 CreateDIBSection 配对。
        unsafe {
            let _ = DeleteObject(HGDIOBJ(self.0 .0));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bmp_行按四字节对齐() {
        // 3 像素宽：3*3=9 字节，补齐到 12。
        let pixels = vec![0u8; 3 * 4];
        let dir = std::env::temp_dir().join("wb_capture_test.bmp");
        write_bmp_24(&dir, 3, 1, &pixels).expect("写 BMP 应成功");

        let bytes = std::fs::read(&dir).expect("读回 BMP");
        let _ = std::fs::remove_file(&dir);

        assert_eq!(&bytes[0..2], b"BM");
        assert_eq!(bytes.len(), 54 + 12, "1 行 3 像素应补齐到 12 字节");
        // 像素偏移字段应为 54。
        assert_eq!(
            u32::from_le_bytes([bytes[10], bytes[11], bytes[12], bytes[13]]),
            54
        );
    }

    #[test]
    fn bmp_写入的颜色通道顺序为_bgr() {
        // 一个像素：BGRA = (0x11, 0x22, 0x33, 0xFF)，期望 BMP 里是 11 22 33。
        let pixels = vec![0x11u8, 0x22, 0x33, 0xFF];
        let dir = std::env::temp_dir().join("wb_capture_color.bmp");
        write_bmp_24(&dir, 1, 1, &pixels).expect("写 BMP 应成功");
        let bytes = std::fs::read(&dir).expect("读回 BMP");
        let _ = std::fs::remove_file(&dir);

        assert_eq!(&bytes[54..57], &[0x11, 0x22, 0x33]);
    }
}
