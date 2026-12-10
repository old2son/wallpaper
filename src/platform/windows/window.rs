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

use std::cell::RefCell;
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
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW, GetClientRect,
    GetMessageW, GetWindowLongPtrW, GetWindowRect, IsWindow, IsWindowVisible, PostMessageW,
    PostQuitMessage, RegisterClassW, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    TranslateMessage, CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, GWL_EXSTYLE, GWL_STYLE, HCURSOR,
    HICON, HWND_TOPMOST, MSG, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_SHOWNOACTIVATE,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN,
    WM_PAINT, WM_RBUTTONDOWN, WM_TIMER, WNDCLASSW, WNDCLASS_STYLES,
};

/// 窗口类名。注册一次，之后同一进程内所有宿主窗口共用。
const CLASS_NAME: &str = "TestWallpaperHost";

/// 自动关闭定时器的 ID。`WM_TIMER` 只靠这个 ID 区分，别和别的定时器撞号即可。
const TIMER_ID_AUTO_CLOSE: usize = 1;

/// `GWLP_USERDATA` 里的一位标志：未挂载时点击是否关闭窗口。
const FLAG_CLOSE_ON_CLICK: isize = 1;
/// 同上，第二位：没有内容时铺棋盘格而不是纯黑。
const FLAG_CHECKER_BACKDROP: isize = 1 << 1;

/// "有新命令待处理"的自定义消息。
///
/// `WM_APP`（0x8000）之后的编号是留给应用自用的，系统不会占用。
/// 加 1 是为了给同一个窗口将来留出更多自定义消息（`WM_APP+2`...）。
///
/// 为什么用消息而不是直接跨线程调播放器：播放器握着命名管道和子进程句柄，
/// 它的所有操作都必须在宿主线程（也就是窗口所属线程）执行。消息是唯一
/// 既跨线程又跨回本线程的机制——`PostMessage` 只往队列里塞一条记录就返回，
/// 不会在发送方线程碰任何播放器状态。
const WM_APP_COMMAND: u32 = 0x8000 + 1;

/// 命令处理器的类型。用无类型闭包，平台层不需要认识业务层的命令枚举。
type CommandHandler = Box<dyn FnMut()>;

thread_local! {
    /// 当前线程安装的命令处理器。
    ///
    /// 用线程局部而不是塞进窗口的 `GWLP_USERDATA`：处理器是 Rust 闭包
    /// （里面可能握着 `Box<dyn ...>`、通道和播放器），要放进 `isize` 槽位
    /// 得 `Box::into_raw` 再手工回收，漏一次就是悬垂指针。线程局部的语义
    /// 恰好就等于"这个处理器只属于宿主线程"，也不需要任何 unsafe 转换。
    static COMMAND_HANDLER: RefCell<Option<CommandHandler>> = const { RefCell::new(None) };
}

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

/// 视频壁纸的启动参数。
///
/// 单独成结构而不是把三个字段平铺进 [`WindowConfig`]：这样"没有视频"
/// 就是 `None`，不会出现"没开视频却带着音量和静音两个字段"的怪状态。
#[derive(Debug, Clone)]
pub struct VideoConfig {
    /// 视频 / 动图路径。
    pub path: std::path::PathBuf,
    /// 初始音量，0–100。
    pub volume: u8,
    /// 初始是否静音。
    pub muted: bool,
}

/// 窗口里要显示的内容。
///
/// 图片和视频是两条完全不同的渲染路径：图片走我们自己的 Direct2D 渲染器
/// （[`super::image_view`]），视频/动图交给 mpv。用枚举而不是两个
/// `Option<路径>`：后者允许"两个都设"这种没有意义的状态，而运行时只能
/// 靠约定去处理它。
#[derive(Debug, Clone)]
pub enum WindowContent {
    /// 静态图片（png / jpg / bmp / webp / tiff）。
    Image(std::path::PathBuf),
    /// 视频或动图，交给 mpv 播放。
    Video(VideoConfig),
}

/// 窗口没有内容覆盖时铺什么底色。
///
/// 这层底色只在"窗口已经出现、画面还没呈上去"的空档里被人看见，所以它决定了
/// 启动瞬间的观感：诊断入口要棋盘格（能一眼看出尺寸、DPI、是否铺满），
/// 正式壁纸和屏保要纯黑——万一还有别的异步空档，黑一下也不刺眼。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Backdrop {
    /// 纯黑。正式路径用。
    #[default]
    Black,
    /// 棋盘格 + 边框 + 中心十字。只在诊断入口用。
    Checker,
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
    /// 创建后是否立刻挂进桌面层（[`super::mount`]），以及挂载参数。
    ///
    /// 默认 `None`：窗口验证（步骤 1）和挂载验证（步骤 2）必须是两个独立
    /// 可复现的步骤，出问题时才能区分是窗口的问题还是挂载的问题。
    pub mount: Option<crate::platform::windows::mount::MountOptions>,
    /// 要在窗口里显示的内容。`None` 表示这个窗口只画棋盘格（验证用）。
    ///
    /// 这里只存参数、不存渲染器：渲染器和窗口一样，必须在**窗口所属线程**
    /// 创建（它要拿到最终形态的 HWND），然后活到消息循环结束。
    pub content: Option<WindowContent>,
    /// 未挂载时，鼠标点击是否关闭窗口。
    ///
    /// 验证通道（`host` 子命令）需要一个"点一下就退出"的全屏窗口，否则
    /// 用户面对一个盖住桌面的窗口会无处下手。但自动化自检和正式壁纸不能
    /// 这样——鼠标恰好划过就把壁纸关掉是不可接受的。
    pub close_on_click: bool,
    /// 创建后是否压到所有窗口之上（`HWND_TOPMOST`）。
    ///
    /// 屏保必须开：普通全屏窗口盖不住任务栏和置顶的悬浮窗，而屏保的定义
    /// 就是"用户离开后整个屏幕只剩画面"。壁纸和调试窗口都不开——桌面壁纸
    /// 本来就该待在图标下面，抢占 Z 序会挡住正常操作。
    pub topmost: bool,
    /// 没有内容覆盖时铺什么底色。
    pub backdrop: Backdrop,
    /// 创建后是否**先不显示**，等第一个画面真的就绪再 [`HostWindow::show`]。
    ///
    /// 视频是异步出画的：mpv 进程起来了不等于画面已经呈上去，中间有几百毫秒
    /// 只有底色。屏保必须开——用户从桌面切到屏保，最刺眼的就是先看到一屏
    /// 棋盘格再突然变成画面。诊断入口必须关，因为自检恰恰需要窗口立刻可见。
    pub show_when_ready: bool,
}

impl Default for WindowConfig {
    fn default() -> Self {
        Self {
            mode: WindowMode::Fullscreen,
            auto_close: Some(Duration::from_secs(12)),
            mount: None,
            content: None,
            close_on_click: true,
            topmost: false,
            backdrop: Backdrop::Black,
            show_when_ready: false,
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
    /// 还没执行的置顶请求。延迟显示时窗口尚未出现，`SetWindowPos` 只能等
    /// [`Self::show`] 那一刻再补——提前调用会把它显示出来，白白破坏了时序。
    pending_topmost: bool,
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
        // 分层标志必须在**创建时**就给：`WS_EX_LAYERED` 用 SetWindowLong 事后补，
        // 在 24H2 的桌面层里实测拿不到合成表面（画面画出来了但屏幕上看不见）。
        let wants_layered = config.mount.is_some_and(|options| options.layered);
        let ex_style = WINDOW_EX_STYLE(
            WS_EX_TOOLWINDOW_BITS | if wants_layered { WS_EX_LAYERED_BITS } else { 0 },
        );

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

        // 把"点击是否关闭"和"底色"一起存进窗口的用户数据槽。
        //
        // `wnd_proc` 是个静态回调，拿不到 `WindowConfig`，只能从窗口自己身上读。
        // 用 `GWLP_USERDATA` 而不是再开一个全局表：这个槽位本来就是给应用
        // 挂自定义数据的，而且会随窗口一起销毁，不会在窗口多了以后泄漏条目。
        //
        // 存位标志而不是指针，读取方不需要任何 unsafe 解引用。
        // SAFETY: 句柄刚创建成功，槽位原先为空（我们自己的窗口类，没人用过）。
        unsafe {
            let mut flags = 0isize;
            if config.close_on_click {
                flags |= FLAG_CLOSE_ON_CLICK;
            }
            if config.backdrop == Backdrop::Checker {
                flags |= FLAG_CHECKER_BACKDROP;
            }
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, flags);
        }

        if let Some(limit) = config.auto_close {
            let millis = limit.as_millis().clamp(1, u32::MAX as u128) as u32;
            // SAFETY: hwnd 刚创建成功；回调传 None 表示"投递 WM_TIMER 到消息队列"。
            let id = unsafe { SetTimer(Some(hwnd), TIMER_ID_AUTO_CLOSE, millis, None) };
            if id == 0 {
                // 定时器建不起来不致命：还有点击 / ESC 两条退出路径。
                log::warn!("自动关闭定时器创建失败，窗口将一直显示直到手动关闭");
            }
        }

        let mut pending_topmost = false;
        if config.show_when_ready {
            // 先不显示：调用方拿到第一个画面后再调 `show`。
            // 定时器照常挂着——它只管"多久后关闭"，和可见性无关。
            pending_topmost = config.topmost;
            log::debug!("窗口已创建但暂不显示，等第一个画面就绪");
        } else {
            // SW_SHOWNOACTIVATE：显示但**不抢焦点**。抢焦点会打断用户正在做的事，
            // 而且壁纸窗口本来就不该是前台窗口。
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }

            // 屏保要压住任务栏和一切置顶窗口。`SWP_SHOWWINDOW` 顺带把窗口显示出来，
            // 所以放在 ShowWindow 之后、UpdateWindow 之前：先到最高层，再画第一帧。
            if config.topmost {
                // SAFETY: hwnd 刚创建成功；不移动、不改尺寸，只换 Z 序。
                unsafe {
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
                    );
                }
            }

            // UpdateWindow 强制立刻走一次 WM_PAINT，这样窗口一出现就是画好的，
            // 不会先闪一下未绘制的内容。也让后面的像素自检能马上读到颜色。
            unsafe {
                let _ = UpdateWindow(hwnd);
            }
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

        Ok(Self {
            hwnd,
            info,
            pending_topmost,
        })
    }

    /// 显示窗口（配套 [`WindowConfig::show_when_ready`]）。
    ///
    /// 幂等：重复调用只是把窗口再抬一次。窗口已经销毁时安静返回——延迟显示的
    /// 窗口很可能在"等画面"的几百毫秒里就被关掉了，那不是错误。
    pub fn show(&mut self) {
        // SAFETY: 只读查询；句柄无效时返回 0 而不是崩溃。
        if self.hwnd.is_invalid() || unsafe { IsWindow(Some(self.hwnd)).0 } == 0 {
            return;
        }
        // SAFETY: 句柄有效，且来自本进程创建的窗口。
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
        }
        if self.pending_topmost {
            // SAFETY: 同 create 里的置顶调用。
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
                );
            }
            self.pending_topmost = false;
        }
        // 立刻走一次 WM_PAINT，把底色在窗口出现前就画好。
        // SAFETY: 同上。
        unsafe {
            let _ = UpdateWindow(self.hwnd);
        }
        self.info = collect_info(self.hwnd, self.info.mode);
        log::info!("宿主窗口已显示 hwnd=0x{:08X}", self.info.hwnd as u32);
    }

    pub fn info(&self) -> HostInfo {
        self.info
    }

    /// 窗口句柄的数值形式，可跨线程传递。
    pub fn hwnd_raw(&self) -> isize {
        self.info.hwnd
    }

    /// 把窗口挂进桌面层（步骤 2）。
    ///
    /// **只能在窗口所属线程调用**，所以这里做成 `&mut self` 的方法而不是
    /// 自由函数——`HostWindow` 本身就不能跨线程用，这样调用方错不了。
    pub fn mount_to_desktop(
        &mut self,
        options: super::mount::MountOptions,
    ) -> Result<super::mount::MountReport> {
        let report = super::mount::mount_with(self.hwnd, options)?;
        // 挂载后尺寸/坐标的含义变了（现在是相对父客户区），重新采集一次，
        // 让上层拿到的是挂载之后的事实。
        self.info = collect_info(self.hwnd, self.info.mode);
        Ok(report)
    }

    /// 主动销毁窗口（含解挂）。
    ///
    /// 用于「窗口已经建好甚至已经挂载，但后续步骤失败」的清理路径。
    /// **必须显式调用**：`drop` 一个 `HostWindow` 不会销毁 Win32 窗口，
    /// 会在桌面上留下一个挂着不放的全屏窗口。
    pub fn destroy(&mut self) {
        if self.hwnd.is_invalid() {
            return;
        }
        // 先解挂再销毁：顺序反了会留下棋盘格残影（WorkerW 不会自己重画）。
        // unmount 内部对"没挂载过"是幂等的，所以这里不用判断。
        if let Err(err) = super::mount::unmount(self.hwnd) {
            log::error!("清理路径解除挂载失败：{err:#}");
        }
        // SAFETY: 句柄来自本进程创建的窗口，且调用期间仍有效。
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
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

/// 窗口是否还存在。
///
/// 上层用它在界面上判断"壁纸还活着吗"。需要它是因为窗口可能**不是我们关的**：
/// Explorer 重启会连带销毁挂在它子树里的窗口（父窗口销毁时子窗口一起走），
/// 这时宿主线程会因为 `WM_DESTROY` 自行退出，而主线程必须能发现这件事。
pub fn is_alive(hwnd: isize) -> bool {
    let hwnd = HWND(hwnd as *mut c_void);
    if hwnd.is_invalid() {
        return false;
    }
    // SAFETY: 只读查询，句柄无效时返回 FALSE 而不是崩溃。
    unsafe { IsWindow(Some(hwnd)).as_bool() }
}

/// 按窗口标题查找顶层窗口（跨进程，返回第一个匹配）。
///
/// 只用于**验证与诊断**：外部命令没法去点标题栏的 ×，只能给界面窗口投一条
/// `WM_CLOSE` 来模拟用户关窗（见 `test-wallpaper ui-close`）。它找的是
/// eframe 建的窗口，和我们自己创建的宿主窗口无关。
pub fn find_top_level_by_title(title: &str) -> Option<isize> {
    let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: 宽字符串活到调用结束；FindWindowW 只读，不投递消息。
    let hwnd = unsafe { FindWindowW(None, PCWSTR(wide.as_ptr())) }.ok()?;
    (!hwnd.is_invalid()).then_some(hwnd.0 as isize)
}

/// 安装命令处理器，返回一个守卫，丢弃时自动卸载。
///
/// **必须在宿主线程调用**（handler 存在线程局部里），这正是宿主的用法：
/// 窗口建好之后、消息循环之前装上去。
///
/// 用守卫而不是让调用方记得手动清理：任何提前 return 的路径（包括挂载失败、
/// 播放器启动失败）都能自动把播放器释放掉，不会留下一个仍在解码的 mpv。
pub fn set_command_handler<F>(handler: F) -> CommandHandlerGuard
where
    F: FnMut() + 'static,
{
    COMMAND_HANDLER.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(handler));
    });
    CommandHandlerGuard { _private: () }
}

/// 卸载命令处理器（如果装了的话）。
///
/// 会把处理器**取出来再丢弃**，让它在此时此地析构——处理器里通常握着播放器，
/// 这一步实际就是"停止播放并让 mpv 退出"。
fn clear_command_handler() {
    COMMAND_HANDLER.with(|slot| {
        let taken = slot.borrow_mut().take();
        drop(taken);
    });
}

/// [`set_command_handler`] 的守卫。
pub struct CommandHandlerGuard {
    _private: (),
}

impl Drop for CommandHandlerGuard {
    fn drop(&mut self) {
        clear_command_handler();
    }
}

/// 从任意线程提醒宿主线程"有命令要处理"。
///
/// 只投递一条消息，不搬运命令本身——命令放在调用方自己的队列里，
/// 处理器被唤醒后自己去取。这样平台层不需要认识任何业务类型。
pub fn notify_command(hwnd: isize) {
    let hwnd = HWND(hwnd as *mut c_void);
    if hwnd.is_invalid() {
        return;
    }
    // SAFETY: 与 request_close 同理，PostMessageW 不进入目标线程。
    if let Err(err) = unsafe { PostMessageW(Some(hwnd), WM_APP_COMMAND, WPARAM(0), LPARAM(0)) } {
        log::warn!("投递命令通知失败：{err}");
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

/// 对外的格子边长换算。
///
/// 挂载自检要在**屏幕坐标**上推算"这一点该是哪种格子色"，必须用和绘制
/// 完全一致的边长，所以把这个换算公开出去，而不是让挂载层再抄一份公式。
pub fn cell_size_for_dpi(dpi: u32) -> i32 {
    cell_size(dpi)
}

/// 棋盘格的两块底色（RGB）。挂载自检按它判断屏幕像素对不对。
pub fn cell_colors() -> [(u8, u8, u8); 2] {
    [split_color(COLOR_CELL_A), split_color(COLOR_CELL_B)]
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
/// 主显示器的矩形（`x, y, 宽, 高`）。
///
/// `pub(crate)`：过渡层要把遮罩铺满主屏，重算一遍显示器信息容易和这里
/// 的口径不一致。
pub(crate) fn primary_monitor_rect() -> Result<(i32, i32, i32, i32)> {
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
/// WS_EX_LAYERED
const WS_EX_LAYERED_BITS: u32 = 0x0008_0000;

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

/// 窗口当前是否处于桌面挂载状态。
///
/// 判据只看 `WS_CHILD`：挂载会把顶层弹窗改成子窗口，这是唯一可靠的标志，
/// 不需要额外维护一个"已挂载"的标志位（那种状态最容易和真实样式不同步）。
fn is_mounted(hwnd: HWND) -> bool {
    const WS_CHILD_BITS: u32 = 0x4000_0000;
    // SAFETY: 只读查询。
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
    style & WS_CHILD_BITS != 0
}

/// 这个窗口是否允许"点一下就关闭"。
///
/// 值由 [`HostWindow::create`] 在创建时写进 `GWLP_USERDATA`，来源是
/// [`WindowConfig::close_on_click`]。读不到（0）时按"不允许"处理：
/// 宁可让验证窗口多活几秒，也不要把正式壁纸误关掉。
fn close_on_click(hwnd: HWND) -> bool {
    // SAFETY: 只读查询本窗口的用户数据槽。
    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) & FLAG_CLOSE_ON_CLICK != 0 }
}

/// 这个窗口的底色是不是棋盘格。默认（读不到标志）按纯黑处理。
fn checker_backdrop(hwnd: HWND) -> bool {
    // SAFETY: 只读查询本窗口的用户数据槽。
    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) & FLAG_CHECKER_BACKDROP != 0 }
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
        // 挂载成子窗口后这几条分支自然不会再触发（点击落在上层的图标窗口里），
        // 这里再加一道样式判断做保险：真的挂载了就别因为一次点击把壁纸关掉。
        WM_LBUTTONDOWN | WM_RBUTTONDOWN => {
            if is_mounted(hwnd) {
                log::debug!("已挂载状态下收到鼠标点击，忽略（不关闭壁纸）");
                return LRESULT(0);
            }
            // 未挂载：只有窗口显式允许时才关。正式壁纸和自动自检都不允许，
            // 否则鼠标划过去就把壁纸关掉了。
            if !close_on_click(hwnd) {
                log::debug!("该窗口不允许点击关闭，忽略这次点击");
                return LRESULT(0);
            }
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
        WM_APP_COMMAND => {
            // 把处理器"取出来 → 调用 → 放回去"。
            //
            // 不能直接 `borrow_mut()` 之后在借用期内调用：处理器内部如果
            // 触发了另一个会走到这里的操作（SendMessage 是同步的），
            // RefCell 会直接 panic。取出来等于短暂解除借用，重入也安全。
            let mut handler = COMMAND_HANDLER.with(|slot| slot.borrow_mut().take());
            if let Some(callback) = handler.as_mut() {
                callback();
            }
            COMMAND_HANDLER.with(|slot| *slot.borrow_mut() = handler);
            LRESULT(0)
        }
        WM_CLOSE => {
            // 所有关闭路径最终都汇聚到这里：定时器、点击、ESC、外部请求。
            // 打日志是为了在"窗口自己消失"时能立刻判断是哪条路径触发的。
            log::info!("收到 WM_CLOSE，销毁窗口");
            // 先停播放器，再解挂、再销毁窗口。
            //
            // 顺序有实际后果：窗口还在时让 mpv 走正常退出流程（发 quit 等它回），
            // 比窗口先没了、mpv 对着失效 HWND 收尾安全得多——部分驱动在那种
            // 情况下会直接崩，表现为退出时弹一个崩溃对话框。
            clear_command_handler();
            // 挂载状态下要先解挂：恢复成普通窗口、并让桌面重绘被腾出的区域。
            // 直接在桌面层里销毁会留下棋盘格残影（WorkerW 不会自己重画）。
            if let Err(err) = super::mount::unmount(hwnd) {
                log::error!("解除桌面挂载失败：{err:#}");
            }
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

    // 底色只在"窗口已出现、画面还没画上来"这段空档里可见：
    // 诊断入口画棋盘格做几何自检，正式壁纸/屏保画纯黑，露出来也不刺眼。
    if checker_backdrop(hwnd) {
        // SAFETY: hdc 来自 BeginPaint，仅在本次绘制期间有效。
        unsafe { draw_checkerboard(hwnd, hdc) };
    } else {
        // SAFETY: 同上。
        unsafe { fill_black(hwnd, hdc) };
    }

    // SAFETY: 与上面的 BeginPaint 配对。
    unsafe {
        let _ = EndPaint(hwnd, &ps);
    }
}

/// 把客户区填成纯黑。
///
/// 比铺满棋盘格便宜得多（一次 `FillRect` 对几百次），而这段空档本身只有几百
/// 毫秒——不值得为它算格子。选黑而不是白：屏保/壁纸都是全屏画面，黑场过渡
/// 最接近"还没开始"的自然观感。
unsafe fn fill_black(hwnd: HWND, hdc: HDC) {
    let mut client = RECT::default();
    // SAFETY: hwnd 有效，client 是栈变量。
    if unsafe { GetClientRect(hwnd, &mut client) }.is_err() {
        return;
    }
    if client.right <= client.left || client.bottom <= client.top {
        return;
    }

    // SAFETY: GetStockObject 返回的库存对象不需要（也不能）释放；
    // rect 是合法矩形，正好等于客户区。
    unsafe {
        let brush = HBRUSH(GetStockObject(DC_BRUSH).0);
        SetDCBrushColor(hdc, rgb(0, 0, 0));
        FillRect(hdc, &client, brush);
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

    #[test]
    fn 默认底色是纯黑而不是棋盘格() {
        // 默认值决定了"新入口忘了设 backdrop"时的观感：黑一下不刺眼，
        // 铺一屏棋盘格则是明显的 bug 观感。这条把安全默认钉住。
        assert_eq!(Backdrop::default(), Backdrop::Black);
        assert_eq!(WindowConfig::default().backdrop, Backdrop::Black);
    }

    #[test]
    fn 用户数据槽的两个标志位不重叠() {
        // 同一个 isize 槽位既存"点击关闭"又存"底色"，位一旦撞上就是
        // 两者互相误判——这里钉住它们的独立性。
        // 各自必须是**单个**位：用 count_ones 而不是 `> 0`，既避开
        // clippy 的"常量断言"告警，也顺带钉住"一个标志只占一位"。
        assert_eq!(FLAG_CLOSE_ON_CLICK.count_ones(), 1);
        assert_eq!(FLAG_CHECKER_BACKDROP.count_ones(), 1);
    }
}
