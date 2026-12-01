//! 壁纸宿主窗口：创建、绘制、消息循环。
//!
//! # 职责边界
//!
//! 本模块只做三件事：建一个无边框窗口、把客户区画满棋盘格、在自己线程里跑
//! 消息循环。**不做桌面挂载**——那是步骤 2 的事，单独一层，避免把两件风险
//! 不同的事揉在一起。
//!
//! # 为什么必须有自己的线程
//!
//! Win32 窗口消息是**线程亲和**的：窗口由哪个线程创建，它的消息就只能由那个
//! 线程取走，别的线程 `GetMessage` 拿不到。而 `eframe` 会独占主线程跑自己的
//! 事件循环。两者挤在一个线程里必然互相阻塞。
//!
//! 所以结构定为：**主线程跑管理界面，宿主窗口跑在独立线程**。
//! 这个划分顺带满足了产品要求里「管理界面关闭后壁纸继续播」——它由结构保证，
//! 不需要额外写逻辑。
//!
//! # 为什么画棋盘格而不是纯色
//!
//! 纯色只能证明「窗口存在」，证明不了「尺寸和坐标是对的」。棋盘格每个格子都是
//! 正方形：一旦 DPI 感知失效（系统按 96 DPI 虚拟化坐标），格子会明显变成长方形；
//! 铺不满、越界、被裁掉一条边也一眼能看出来。零成本的几何自检。
//!
//! 另外 [`sample_pixels`] 会把采样点的颜色读回来，让「到底画上去了没有」有客观
//! 证据，不依赖肉眼看截图。
//!
//! # 步骤 1 为什么不让窗口成为子窗口
//!
//! 挂载（`SetParent` 到桌面层）是步骤 2。这一步先把「窗口本身」验证干净：
//! 尺寸对不对、DPI 对不对、绘制出来没有、线程能不能干净退出。
//!
//! 两个变量分开验，出问题时才能立刻判断是「窗口有问题」还是「挂载有问题」。

use std::ffi::c_void;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{bail, Result};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, DrawTextW, EndPaint, FillRect, GetDC, GetMonitorInfoW, GetPixel, GetStockObject,
    MonitorFromPoint, ReleaseDC, SelectObject, SetBkMode, SetDCBrushColor, SetTextColor,
    UpdateWindow, CLR_INVALID, DC_BRUSH, DEFAULT_GUI_FONT, DT_CENTER, DT_NOPREFIX, DT_SINGLELINE,
    HBRUSH, HDC, MONITORINFO, MONITOR_DEFAULTTOPRIMARY, PAINTSTRUCT, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW,
    GetWindowLongPtrW, GetWindowRect, IsWindow, IsWindowVisible, PostMessageW, PostQuitMessage,
    RegisterClassW, SetTimer, ShowWindow, TranslateMessage, CS_HREDRAW, CS_VREDRAW, GWL_EXSTYLE,
    GWL_STYLE, HCURSOR, HICON, MSG, SW_SHOWNOACTIVATE, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE,
    WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_PAINT, WM_RBUTTONDOWN, WM_TIMER,
    WNDCLASSW, WNDCLASS_STYLES,
};

/// 窗口类名。注册一次，之后同一进程内所有宿主窗口共用。
const CLASS_NAME: &str = "TestWallpaperHost";

/// 自动关闭定时器的 ID。`WM_TIMER` 只靠这个 ID 区分，别和别的定时器撞号即可。
const TIMER_ID_AUTO_CLOSE: usize = 1;

/// 棋盘格在 96 DPI 下的边长，高 DPI 时按比例放大。
const CELL_SIZE_96DPI: i32 = 64;

// 颜色整体偏暗：这个窗口会铺满整个屏幕，亮色非常刺眼。
// 两块灰阶交替，反差足够看出格子边界，又不至于晃眼。
const COLOR_CELL_A: COLORREF = rgb(0x1B, 0x24, 0x30);
const COLOR_CELL_B: COLORREF = rgb(0x24, 0x30, 0x40);
/// 边框与十字线的颜色，和格子拉开色相，方便定位。
const COLOR_FRAME: COLORREF = rgb(0x3E, 0x8E, 0xF7);
const COLOR_TEXT: COLORREF = rgb(0xE6, 0xED, 0xF5);

/// 组装 `COLORREF`。
///
/// **注意字节序**：Win32 的 `COLORREF` 是 `0x00BBGGRR`，低字节是红。
/// 不能照 RGB 的书写顺序直接移位，否则红蓝会互换——这个坑极容易踩，
/// 而且只会表现为"颜色怪怪的"，不会报错。
const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(r as u32 | ((g as u32) << 8) | ((b as u32) << 16))
}

/// 窗口的显示方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowMode {
    /// 普通无边框窗口，居中、占屏幕一部分。
    ///
    /// 调试通道：同一份窗口代码，跳过挂载直接显示。
    /// 将来 mpv 画面是黑的，能立刻区分是「挂载错了」还是「渲染错了」。
    Windowed,
    /// 覆盖主屏的无边框窗口，但**尚未挂载**到桌面层。
    ///
    /// 用于验证全屏尺寸、DPI 换算和线程结构。此时它只是一个普通窗口，
    /// 会盖住桌面图标——所以必须配合自动关闭和点击关闭使用。
    Fullscreen,
}

impl WindowMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Windowed => "普通窗口（--windowed，调试用）",
            Self::Fullscreen => "全屏窗口（未挂载到桌面层）",
        }
    }

    /// 是否覆盖整个屏幕。调用方据此决定要不要打印"会盖住桌面"的提醒。
    pub fn is_fullscreen(self) -> bool {
        matches!(self, Self::Fullscreen)
    }
}

/// 创建窗口的参数。
#[derive(Debug, Clone)]
pub struct WindowConfig {
    pub mode: WindowMode,
    /// 自动关闭时长；`None` 表示一直显示，直到用户点击 / 按 ESC / 外部请求关闭。
    ///
    /// 默认给 12 秒：这一步的窗口会盖住整个桌面，如果退出路径有 bug，
    /// 用户至少不会面对一个关不掉的全屏窗口。
    pub auto_close: Option<Duration>,
}

impl Default for WindowConfig {
    fn default() -> Self {
        Self {
            mode: WindowMode::Fullscreen,
            auto_close: Some(Duration::from_secs(12)),
        }
    }
}

/// 窗口创建完成后回传给主线程的静态信息。
///
/// 全部是纯数据（`Copy`），可以安全跨线程传递——`HWND` 本身不是 `Send`，
/// 所以只传句柄的数值，需要用时再在当前线程包回 `HWND`。
#[derive(Debug, Clone, Copy)]
pub struct HostInfo {
    pub hwnd: isize,
    /// (左, 上, 宽, 高)，屏幕物理像素。
    pub rect: (i32, i32, i32, i32),
    pub dpi: u32,
    pub mode: WindowMode,
    pub visible: bool,
    pub style: u32,
    pub ex_style: u32,
}

/// 宿主窗口。
///
/// **必须在创建它的线程上使用**：消息循环、绘制、销毁都只能在那个线程调用。
pub struct HostWindow {
    hwnd: HWND,
    info: HostInfo,
}

impl HostWindow {
    /// 创建窗口，但**还不显示**（调用方设置好定时器后再 [`Self::show`]）。
    pub fn create(config: &WindowConfig) -> Result<Self> {
        ensure_class_registered()?;

        let (x, y, width, height) = match config.mode {
            WindowMode::Fullscreen => primary_monitor_rect()?,
            WindowMode::Windowed => windowed_rect_in(primary_monitor_rect()?),
        };

        // WS_POPUP：无边框无标题栏。这里先不给 WS_VISIBLE，等定时器挂好再显示，
        // 避免窗口先亮出来、随后才被自动关闭逻辑接管这一小段空窗期。
        //
        // WS_CLIPCHILDREN / WS_CLIPSIBLINGS：先在父窗口上设置好，将来 mpv 以子窗口
        // 形式渲染进来时，重绘才不会互相擦掉。
        let style = WINDOW_STYLE(WS_POPUP_BITS | WS_CLIPCHILDREN_BITS | WS_CLIPSIBLINGS_BITS);
        // WS_EX_TOOLWINDOW：不在 Alt-Tab 和任务栏里出现。壁纸窗口不该是一个"应用"。
        //
        // 这里**故意不加** WS_EX_NOACTIVATE：未挂载的窗口需要能被点击关闭，
        // 而 NOACTIVATE 会让它完全收不到鼠标激活。等步骤 2 挂载成子窗口后再加。
        let ex_style = WINDOW_EX_STYLE(WS_EX_TOOLWINDOW_BITS);

        let instance = unsafe { GetModuleHandleW(None) }?;

        // SAFETY: 类名已注册；父窗口传 None 表示顶层窗口；
        // 参数都是本函数刚算出来的合法值。
        let hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                w!("TestWallpaperHost"),
                w!("动态视频壁纸 · 宿主窗口"),
                style,
                x,
                y,
                width,
                height,
                None,
                None,
                Some(HINSTANCE(instance.0)),
                None,
            )
        }?;

        if let Some(limit) = config.auto_close {
            let millis = limit.as_millis().clamp(1, u32::MAX as u128) as u32;
            // SAFETY: hwnd 刚创建成功；回调传 None 表示"投递 WM_TIMER 到消息队列"。
            let id = unsafe { SetTimer(Some(hwnd), TIMER_ID_AUTO_CLOSE, millis, None) };
            if id == 0 {
                // 定时器建不起来不致命：还有点击 / ESC 两条退出路径。
                log::warn!("自动关闭定时器创建失败，窗口将一直显示直到手动关闭");
            }
        }

        // SW_SHOWNOACTIVATE：显示但**不抢焦点**。抢焦点会打断用户正在做的事，
        // 而且壁纸窗口本来就不该是前台窗口。
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        // UpdateWindow 强制立刻走一次 WM_PAINT，这样窗口一出现就是画好的，
        // 不会先闪一下未绘制的内容。也让后面的像素自检能马上读到颜色。
        unsafe {
            let _ = UpdateWindow(hwnd);
        }

        let info = collect_info(hwnd, config.mode);

        log::info!(
            "宿主窗口已创建 hwnd=0x{:08X} 位置=({}, {}) 尺寸={}x{} DPI={}",
            info.hwnd as u32,
            info.rect.0,
            info.rect.1,
            info.rect.2,
            info.rect.3,
            info.dpi
        );

        Ok(Self { hwnd, info })
    }

    pub fn info(&self) -> HostInfo {
        self.info
    }

    /// 窗口句柄的数值形式，可跨线程传递。
    pub fn hwnd_raw(&self) -> isize {
        self.info.hwnd
    }

    /// 跑消息循环，直到收到 `WM_QUIT`。
    ///
    /// 返回 `WM_QUIT` 带的退出码。阻塞，所以要在窗口所属线程上调用。
    pub fn run_message_loop(&self) -> Result<i32> {
        let mut msg = MSG::default();
        loop {
            // SAFETY: msg 是本函数的栈变量；hwnd 传 None 表示取本线程所有窗口的消息。
            let result = unsafe { GetMessageW(&mut msg, None, 0, 0) };

            // GetMessageW 的返回值是 BOOL，但语义有三态：
            // -1 出错、0 收到 WM_QUIT、其它表示取到一条消息。
            // `BOOL` 是 i32 包装，-1 为真值，所以必须先判 -1 再判 0。
            if result.0 == -1 {
                bail!("消息循环异常终止（GetMessageW 返回 -1）");
            }
            if result.0 == 0 {
                return Ok(msg.wParam.0 as i32);
            }

            // SAFETY: msg 是刚取到的有效消息。
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

impl Drop for HostWindow {
    fn drop(&mut self) {
        // 正常路径下消息循环退出前窗口已经销毁，这里只是兜底：
        // 万一中途出错返回，不能让一个覆盖全屏的窗口留在桌面上。
        // SAFETY: 只对仍然有效的句柄调用 DestroyWindow。
        unsafe {
            if IsWindow(Some(self.hwnd)).0 != 0 {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

/// 请求窗口关闭。
///
/// 用 `PostMessage(WM_CLOSE)` 而不是直接 `DestroyWindow`：这样所有关闭路径
/// （定时器、点击、ESC、其它线程调用）都汇入同一个处理分支，`WM_DESTROY` 里
/// 统一 `PostQuitMessage`，不会漏掉消息循环的退出。
///
/// 可以在任意线程调用——这正是它接受裸句柄而不是 `&HostWindow` 的原因。
pub fn request_close(hwnd: isize) {
    let hwnd = HWND(hwnd as *mut c_void);
    if hwnd.is_invalid() {
        return;
    }
    // SAFETY: PostMessageW 只投递消息，不进入目标线程，跨线程调用是安全的。
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
}

/// 读取客户区若干坐标的像素颜色，用于自检。
///
/// 返回 `None` 表示该点读不到（`GetPixel` 返回 `CLR_INVALID`，例如窗口已销毁
/// 或该 DC 不支持读取）。**不要**把它当业务功能，它只为验证绘制是否真的发生。
pub fn sample_pixels(hwnd: isize, points: &[(i32, i32)]) -> Vec<Option<(u8, u8, u8)>> {
    let hwnd = HWND(hwnd as *mut c_void);
    if hwnd.is_invalid() {
        return vec![None; points.len()];
    }

    // SAFETY: GetDC 返回窗口客户区的 DC，用完必须 ReleaseDC。
    let hdc = unsafe { GetDC(Some(hwnd)) };
    if hdc.is_invalid() {
        return vec![None; points.len()];
    }

    let samples = points
        .iter()
        .map(|&(x, y)| {
            // SAFETY: hdc 有效；坐标是调用方给的客户区坐标。
            let color = unsafe { GetPixel(hdc, x, y) };
            if color.0 == CLR_INVALID {
                None
            } else {
                Some(split_color(color))
            }
        })
        .collect();

    // SAFETY: hdc 来自本函数的 GetDC，配对的 ReleaseDC。
    unsafe { ReleaseDC(Some(hwnd), hdc) };
    samples
}

/// 把 `COLORREF`（0x00BBGGRR）拆成 (R, G, B)。
fn split_color(color: COLORREF) -> (u8, u8, u8) {
    (color.0 as u8, (color.0 >> 8) as u8, (color.0 >> 16) as u8)
}

/// 棋盘格绘制的自检结果。
#[derive(Debug, Clone, Copy)]
pub struct PaintCheck {
    /// 按 DPI 换算后的格子边长，顺带验证 DPI 是否生效。
    pub cell: i32,
    /// 第 0 行第 0 格中心的颜色。
    pub first: Option<(u8, u8, u8)>,
    /// 第 0 行第 1 格中心的颜色。
    pub second: Option<(u8, u8, u8)>,
}

impl PaintCheck {
    /// 是否与设计的两块底色完全一致。
    ///
    /// 这里不能只判"两个点颜色不同"——那只说明画了东西，不能排除
    /// 颜色通道颠倒之类的问题。必须分别等于两块预期底色才算通过。
    pub fn passed(&self) -> bool {
        self.first == Some(split_color(COLOR_CELL_A))
            && self.second == Some(split_color(COLOR_CELL_B))
    }
}

/// 采样两个相邻格子的中心，检查棋盘格是否真的画到了窗口上。
///
/// 存在的意义：在没有截图工具的环境里，"画了没有"这件事必须能被机器验证，
/// 而不是靠人工描述。
pub fn check_checkerboard(info: &HostInfo) -> PaintCheck {
    let cell = cell_size(info.dpi);
    let y = cell / 2;
    let samples = sample_pixels(info.hwnd, &[(cell / 2, y), (cell + cell / 2, y)]);
    PaintCheck {
        cell,
        first: samples[0],
        second: samples[1],
    }
}

/// 按 DPI 放大后的格子边长。
///
/// 进程是 Per-Monitor V2 感知，`GetDpiForWindow` 拿到的是物理像素密度，
/// 所以格子在 150% 缩放下应该变成 96px 而不是显示得更大——这样它才是正方形。
fn cell_size(dpi: u32) -> i32 {
    // DPI 下限按 96 处理：某些远程桌面/虚拟屏会返回 0。
    let scaled = CELL_SIZE_96DPI * (dpi.max(96) as i32) / 96;
    scaled.max(8)
}

/// 在给定显示器范围内居中放一个 960x540 的窗口。
///
/// 抽成纯函数是为了能单测：真实显示器尺寸在测试环境里没法假定。
fn windowed_rect_in(monitor: (i32, i32, i32, i32)) -> (i32, i32, i32, i32) {
    let (mon_x, mon_y, mon_w, mon_h) = monitor;

    const PREFERRED_W: i32 = 960;
    // 显示器比窗口还小时按 90% 收缩，避免窗口超出屏幕。
    let width = PREFERRED_W.min((mon_w * 9 / 10).max(320));
    let height = (width * 9 / 16).min((mon_h * 9 / 10).max(180));

    let x = mon_x + (mon_w - width) / 2;
    let y = mon_y + (mon_h - height) / 2;
    (x, y, width, height)
}

/// 主显示器的物理边界 (左, 上, 宽, 高)。
///
/// 用 `MonitorFromPoint((0,0), MONITOR_DEFAULTTOPRIMARY)` 而不是查询虚拟桌面：
/// 本阶段只覆盖主屏（已确认的决策），多显示器留到后续阶段。
fn primary_monitor_rect() -> Result<(i32, i32, i32, i32)> {
    // SAFETY: 只是查询，参数都是 Win32 预定义常量。
    let monitor = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
    if monitor.is_invalid() {
        bail!("拿不到主显示器句柄（MonitorFromPoint 返回无效值）");
    }

    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: info 已按 API 要求填好 cbSize。
    if unsafe { GetMonitorInfoW(monitor, &mut info) }.0 == 0 {
        bail!("读取主显示器信息失败：{}", std::io::Error::last_os_error());
    }

    let r = info.rcMonitor;
    Ok((r.left, r.top, r.right - r.left, r.bottom - r.top))
}

/// 汇总窗口当前状态，供主线程打印。
fn collect_info(hwnd: HWND, mode: WindowMode) -> HostInfo {
    let mut rect = RECT::default();
    // SAFETY: hwnd 有效；rect 是栈变量。
    let _ = unsafe { GetWindowRect(hwnd, &mut rect) };

    HostInfo {
        hwnd: hwnd.0 as isize,
        rect: (
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
        ),
        // SAFETY: 只读查询。
        dpi: unsafe { GetDpiForWindow(hwnd) },
        mode,
        visible: unsafe { IsWindowVisible(hwnd).0 != 0 },
        style: unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 },
        ex_style: unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 },
    }
}

// 样式位直接写数值，避免为组合样式逐个 import 常量：
// WS_POPUP | WS_CLIPCHILDREN | WS_CLIPSIBLINGS。
const WS_POPUP_BITS: u32 = 0x8000_0000;
const WS_CLIPCHILDREN_BITS: u32 = 0x0200_0000;
const WS_CLIPSIBLINGS_BITS: u32 = 0x0400_0000;
/// WS_EX_TOOLWINDOW
const WS_EX_TOOLWINDOW_BITS: u32 = 0x0000_0080;

/// 注册窗口类。`RegisterClassW` 同名重复注册会失败，所以用 `OnceLock` 保证只跑一次。
fn ensure_class_registered() -> Result<()> {
    static REGISTERED: OnceLock<Result<(), String>> = OnceLock::new();

    match REGISTERED.get_or_init(|| unsafe { register_class() }) {
        Ok(()) => Ok(()),
        Err(message) => bail!("注册窗口类失败：{message}"),
    }
}

/// # Safety
///
/// 只应在进程内第一次创建宿主窗口时调用一次（由 `ensure_class_registered` 保证）。
unsafe fn register_class() -> Result<(), String> {
    // SAFETY: GetModuleHandleW(None) 取当前可执行模块句柄，不需要释放。
    let instance = unsafe { GetModuleHandleW(None) }.map_err(|err| err.message())?;

    let class = WNDCLASSW {
        // CS_HREDRAW / CS_VREDRAW：窗口尺寸变化时整块重绘。
        // 不设的话拖动改变大小时会留下未重绘的边条。
        style: WNDCLASS_STYLES(CS_HREDRAW.0 | CS_VREDRAW.0),
        lpfnWndProc: Some(wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: HINSTANCE(instance.0),
        // 不设图标和光标：这个窗口没有标题栏也没有交互区，
        // 图标用不上；光标保持系统默认。
        hIcon: HICON(std::ptr::null_mut()),
        hCursor: HCURSOR(std::ptr::null_mut()),
        // 背景刷传 null，配合 WM_ERASEBKGND 返回 1：所有绘制都在 WM_PAINT 里
        // 一次完成，不让系统先刷一遍底色，避免闪烁。
        hbrBackground: HBRUSH(std::ptr::null_mut()),
        lpszMenuName: PCWSTR::null(),
        lpszClassName: w!("TestWallpaperHost"),
    };

    // SAFETY: class 是合法栈结构，class 名是静态宽字符串。
    let atom = unsafe { RegisterClassW(&class) };
    if atom == 0 {
        return Err(format!(
            "RegisterClassW 返回 0：{}",
            std::io::Error::last_os_error()
        ));
    }

    log::debug!("窗口类 {CLASS_NAME} 已注册，atom={atom}");
    Ok(())
}

/// 窗口过程。
///
/// Win32 回调，签名固定。返回 `LRESULT` 表示消息已处理；返回
/// `DefWindowProcW` 的结果表示交回系统默认处理。
unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            // SAFETY: BeginPaint/EndPaint 必须成对，中间做绘制。
            unsafe { paint(hwnd) };
            LRESULT(0)
        }
        // 返回非 0 表示"背景已擦除"，阻止系统用类背景刷再刷一遍。
        // 我们没有任何东西需要系统擦，所有像素都在 WM_PAINT 里画。
        WM_ERASEBKGND => LRESULT(1),
        // 未挂载时窗口可能盖住桌面，给三条退路：点击、右键、ESC。
        // 挂载成子窗口后这几条分支自然不会再触发（子窗口收不到激活点击）。
        WM_LBUTTONDOWN | WM_RBUTTONDOWN => {
            log::info!("窗口被鼠标点击，关闭（未挂载时的退路之一）");
            // SAFETY: 只是投递一条消息给自己的队列。
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if wparam.0 == VK_ESCAPE.0 as usize {
                log::info!("收到 ESC，关闭窗口");
                // SAFETY: 同上。
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
            LRESULT(0)
        }
        WM_TIMER => {
            // 只处理自己的定时器 ID，别的一律交回系统。
            if wparam.0 == TIMER_ID_AUTO_CLOSE {
                log::info!("自动关闭定时器触发，开始关闭窗口");
                // SAFETY: 同上。
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CLOSE => {
            // 所有关闭路径最终都汇聚到这里：定时器、点击、ESC、外部请求。
            // 打日志是为了在"窗口自己消失"时能立刻判断是哪条路径触发的。
            log::info!("收到 WM_CLOSE，销毁窗口");
            // SAFETY: DestroyWindow 会同步发 WM_DESTROY，之后句柄失效。
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // 窗口已销毁，窗口的句柄不能再用了。通知消息循环退出，
            // 让宿主线程能正常返回——这是"干净退出"的关键一步。
            // SAFETY: PostQuitMessage 只是向本线程消息队列投递 WM_QUIT。
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => {
            // SAFETY: 未处理的消息必须交回系统，否则窗口会失去默认行为
            // （比如被系统要求重绘、被销毁等）。
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

/// 处理 `WM_PAINT`：整块重绘。
unsafe fn paint(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    // SAFETY: hwnd 有效，ps 是本函数的栈变量。
    let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
    if hdc.is_invalid() {
        return;
    }

    // SAFETY: hdc 来自 BeginPaint，仅在本次绘制期间有效。
    unsafe { draw_checkerboard(hwnd, hdc) };

    // SAFETY: 与上面的 BeginPaint 配对。
    unsafe {
        let _ = EndPaint(hwnd, &ps);
    }
}

/// 把客户区铺满棋盘格，再叠边框、中心十字和一行说明文字。
unsafe fn draw_checkerboard(hwnd: HWND, hdc: HDC) {
    let mut client = RECT::default();
    // SAFETY: hwnd 有效，client 是栈变量。
    if unsafe { GetClientRect(hwnd, &mut client) }.is_err() {
        return;
    }

    let width = client.right - client.left;
    let height = client.bottom - client.top;
    if width <= 0 || height <= 0 {
        // 最小化时客户区为 0，直接跳过，避免生成无效矩形。
        return;
    }

    // SAFETY: 只读查询。
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let cell = cell_size(dpi);

    // DC_BRUSH 是"库存画刷"：句柄全局共享，颜色用 SetDCBrushColor 随时改。
    // 用它就不必为几百个格子逐个 CreateSolidBrush / DeleteObject——
    // 那样既有句柄泄漏风险，也慢得多。
    // SAFETY: GetStockObject 返回的库存对象不需要（也不能）释放。
    let brush = HBRUSH(unsafe { GetStockObject(DC_BRUSH) }.0);

    // 向上取整算出需要多少行多少列，最后一行/列按剩余尺寸裁剪。
    // 手写 `(n + cell - 1) / cell` 而不是 `n.div_ceil(cell)`：后者的有符号整数
    // 版本在稳定版 Rust 里还没开放，用了会编译不过。
    let rows = (height + cell - 1) / cell;
    let cols = (width + cell - 1) / cell;

    for row in 0..rows {
        for col in 0..cols {
            let color = if (row + col) % 2 == 0 {
                COLOR_CELL_A
            } else {
                COLOR_CELL_B
            };
            let rect = RECT {
                left: col * cell,
                top: row * cell,
                right: ((col + 1) * cell).min(width),
                bottom: ((row + 1) * cell).min(height),
            };

            // SAFETY: rect 是合法矩形；brush 是库存对象，只在本 DC 上使用。
            unsafe {
                SetDCBrushColor(hdc, color);
                FillRect(hdc, &rect, brush);
            }
        }
    }

    let inset = 24 * dpi as i32 / 96;
    let thickness = (3 * dpi as i32 / 96).max(1);

    // 内嵌边框：判断"铺满整屏但被裁掉一条边"这种事，没有边框很难看出来。
    // SAFETY: 矩形都在客户区内。
    unsafe { SetDCBrushColor(hdc, COLOR_FRAME) };
    for rect in [
        RECT {
            left: inset,
            top: inset,
            right: width - inset,
            bottom: inset + thickness,
        },
        RECT {
            left: inset,
            top: height - inset - thickness,
            right: width - inset,
            bottom: height - inset,
        },
        RECT {
            left: inset,
            top: inset,
            right: inset + thickness,
            bottom: height - inset,
        },
        RECT {
            left: width - inset - thickness,
            top: inset,
            right: width - inset,
            bottom: height - inset,
        },
    ] {
        // SAFETY: 同上。
        unsafe {
            FillRect(hdc, &rect, brush);
        }
    }

    // 中心十字：交点必须正好落在客户区中心。位置偏了说明坐标换算有问题。
    let center_x = width / 2;
    let center_y = height / 2;
    let arm = cell * 2;
    let half = thickness / 2;
    for rect in [
        RECT {
            left: center_x - half,
            top: center_y - arm,
            right: center_x - half + thickness,
            bottom: center_y + arm,
        },
        RECT {
            left: center_x - arm,
            top: center_y - half,
            right: center_x + arm,
            bottom: center_y - half + thickness,
        },
    ] {
        // SAFETY: 同上。
        unsafe {
            FillRect(hdc, &rect, brush);
        }
    }

    // 一行状态文字：尺寸、DPI、格子边长。核对 DPI 是否生效时直接看这行。
    let label = format!("{width} × {height}   ·   {dpi} DPI   ·   格 {cell}px");
    let mut wide: Vec<u16> = label.encode_utf16().collect();

    // SAFETY: 字体是库存对象，用完把旧字体选回去即可（库存对象不释放）。
    let font = unsafe { GetStockObject(DEFAULT_GUI_FONT) };
    let old_font = unsafe { SelectObject(hdc, font) };
    let mut text_rect = RECT {
        left: 0,
        top: center_y + cell,
        right: width,
        bottom: center_y + cell + 48,
    };

    // SAFETY: wide 是本地缓冲区；text_rect 在客户区内。
    unsafe {
        // TRANSPARENT：只画字，不画文字背景色块，否则会在棋盘格上留一条色带。
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, COLOR_TEXT);
        DrawTextW(
            hdc,
            &mut wide,
            &mut text_rect,
            DT_CENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        // 恢复原来的字体，避免影响后续绘制。
        SelectObject(hdc, old_font);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colorref_是_bgr_字节序() {
        // rgb(0x12, 0x34, 0x56) 应该得到 0x00563412：
        // 低字节是红 0x12，中间是绿 0x34，高字节是蓝 0x56。
        assert_eq!(rgb(0x12, 0x34, 0x56).0, 0x0056_3412);

        // 反向验证：纯红只能是 0x000000FF，如果写成 RGB 顺序会得到 0xFF0000。
        assert_eq!(rgb(0xFF, 0x00, 0x00).0, 0x0000_00FF);
    }

    #[test]
    fn 颜色拆分与组装互逆() {
        for (r, g, b) in [(0u8, 0u8, 0u8), (255, 255, 255), (0x1B, 0x24, 0x30)] {
            assert_eq!(split_color(rgb(r, g, b)), (r, g, b));
        }
    }

    #[test]
    fn 格子边长按_dpi_放大() {
        assert_eq!(cell_size(96), 64, "96 DPI 下应为原始值");
        assert_eq!(cell_size(144), 96, "150% 缩放");
        assert_eq!(cell_size(192), 128, "200% 缩放");
    }

    #[test]
    fn dpi_异常时回退到_96_且不塌缩() {
        assert_eq!(cell_size(0), 64, "DPI 为 0 时应回退到 96 而不是算成 0");
        assert!(cell_size(1) >= 8, "任何情况下格子都不能小到看不见");
    }

    #[test]
    fn 普通窗口在显示器内居中() {
        let (x, y, w, h) = windowed_rect_in((0, 0, 1920, 1080));
        assert_eq!(w, 960);
        assert_eq!(h, 540);
        assert_eq!(x, (1920 - 960) / 2);
        assert_eq!(y, (1080 - 540) / 2);

        // 必须在屏幕内。
        assert!(x >= 0 && y >= 0);
        assert!(x + w <= 1920 && y + h <= 1080);
    }

    #[test]
    fn 副屏负坐标下也能居中() {
        // 主屏左侧的副屏，左上角是负坐标。窗口位置必须跟着偏移，
        // 否则会跑到另一块屏幕上。
        let (x, y, w, h) = windowed_rect_in((-1920, 0, 1920, 1080));
        assert_eq!(x, -1920 + (1920 - w) / 2);
        assert!(y >= 0);
        assert_eq!(h, 540, "高度应与主屏一致");
        assert!(x + w <= 0, "窗口应完全落在这块副屏内");
    }

    #[test]
    fn 小屏幕上窗口会收缩而不是溢出() {
        let (x, y, w, h) = windowed_rect_in((0, 0, 800, 600));
        assert!(w <= 800 && h <= 600, "窗口不能大于显示器");
        assert!(x >= 0 && y >= 0, "收缩后仍要居中在屏幕内");
    }

    #[test]
    fn 模式标签可读() {
        assert!(WindowMode::Fullscreen.label().contains("全屏"));
        assert!(WindowMode::Windowed.label().contains("窗口"));
        assert!(WindowMode::Fullscreen.is_fullscreen());
        assert!(!WindowMode::Windowed.is_fullscreen());
    }
}
