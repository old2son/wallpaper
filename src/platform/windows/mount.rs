//! 桌面挂载：把宿主窗口放到「桌面图标之后、静态壁纸之上」。
//!
//! # 这是整个项目唯一的真风险点
//!
//! 其它部分（窗口、绘制、mpv）出错只影响自己；挂载出错会影响用户桌面，
//! 所以本模块的原则是：**宁可明确失败，也不悄悄降级成置顶窗口**。
//! 置顶/全屏窗口盖住图标会让人没法用桌面，比"壁纸没生效"糟得多。
//!
//! # 实测结论（Windows 11 build 26300，本机逐条验证过，不是文档抄的）
//!
//! 这几条推翻了不少网上流传的写法，也是本模块所有设计取舍的依据：
//!
//! 1. **默认根本没有壁纸层。** 新架构下 `Progman` 只有一个子窗口
//!    `SHELLDLL_DefView`，微软文档说的"DefView 下方那个渲染壁纸的 WorkerW"
//!    在默认状态下并不存在，要发 `0x052C` 才会被创建。
//! 2. **GDI 内容进不了这棵树的合成。** 窗口自己画得再好，
//!    `GetDC` 读回来完全正确，屏幕上却什么都没有。所以"分层窗口 + 画位图"
//!    这条路在本机上是死的，`WS_EX_LAYERED` 反而是障碍——分层窗口的内容
//!    只能来自分层表面，会把 DXGI 呈现也一起堵死。
//! 3. **DXGI swapchain 可以。** 非分层子窗口 + `CreateSwapChainForHwnd`
//!    呈现的画面能正常合成。这是 mpv 将来能显示的唯一前提。
//! 4. **`Progman` 下的 WorkerW 是唯一正确的宿主。** 壁纸层一旦存在，
//!    它就成了桌面最底层的绘制者；窗口挂进它里面就是新的"壁纸"，
//!    图标层（`SysListView32`）永远在我们上面，可点可拖。
//! 5. **直接挂 `DefView` 是不可靠的兜底。** 图标列表是不透明窗口，
//!    会把我们整块盖住——只有在"桌面已升起"（壁纸层存在）时它才变透明。
//! 6. **退出必须重放系统壁纸。** 壁纸层是靠我们撑起来的，窗口一销毁那块
//!    区域就变成纯白；只有带 `SPIF_UPDATEINIFILE` 重设一次壁纸
//!    Explorer 才会重铺（只带 `SPIF_SENDCHANGE` 实测无效）。
//!
//! # 挂载通道（按可靠性从高到低）
//!
//! ```text
//! 1. Progman 下、Z 序在 DefView 之后的 WorkerW   ← 唯一实测可用的通道
//!        不存在就向 Progman 发 0x052C 催生它（会让桌面变白，正好由我们填上）
//! 2. DefView 本身，Z 序插在图标列表之下           ← 兜底，仅在图标层透明时可见
//! 3. 经典架构：DefView 所在 WorkerW 的下一个兄弟  ← Win10 ~ 23H2 的老结构
//!        三条都失败 → 报错返回，不动桌面
//! ```
//!
//! # 踩过的坑（都写进代码里了）
//!
//! - **先改样式再 `SetParent`**：反了会停在"半挂载"状态——已经是子窗口但
//!   没有 `WS_CHILD`，表现是窗口卡在屏幕左上角、尺寸错乱、点不到。
//! - **类名 `WorkerW` 不可靠**：同一个类名有近 20 个 Shell 内部窗口（实测这台
//!   机器全是 136x39 的隐藏窗口）。所以只认"Progman 的直接子窗口"这一条，
//!   不按类名全局搜。
//! - **不能 TopMost**：直接盖住一切，图标就废了。
//! - **不要给挂载后的窗口加 `WS_EX_LAYERED`**：它会让 DXGI 呈现静默失效，
//!   而且 alpha 默认为 0，看起来就像"挂载失败"。
//! - **退出时要主动重绘并重放壁纸**：壁纸层不会自己重画，否则桌面留白。

use std::ffi::c_void;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, GetPixel, InvalidateRect,
    RedrawWindow, ReleaseDC, SelectObject, UpdateWindow, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, CLR_INVALID, DIB_RGB_COLORS, HGDIOBJ, RDW_ALLCHILDREN,
    RDW_ERASE, RDW_INVALIDATE, RDW_UPDATENOW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetClientRect, GetLayeredWindowAttributes, GetParent, GetWindow,
    GetWindowLongPtrW, GetWindowRect, IsWindowVisible, SendMessageTimeoutW,
    SetLayeredWindowAttributes, SetParent, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    UpdateLayeredWindow, WindowFromPoint, GWL_EXSTYLE, GWL_STYLE, GW_HWNDNEXT, HWND_BOTTOM,
    LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, SMTO_ABORTIFHUNG, SMTO_NORMAL, SWP_FRAMECHANGED,
    SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE, SW_SHOW, ULW_ALPHA,
};

use super::desktop::{children_of, class_name};
use super::window;

/// 向 `Progman` 请求创建壁纸层的未文档化消息。
///
/// 它不是公开 API，参数组合在不同 Shell 版本上还不一致，所以下面按"逐个尝试 +
/// 每次验证"的方式用，绝不假定某一种参数一定成功。
const WM_SPAWN_WORKERW: u32 = 0x052C;

/// 尝试过的 (wParam, lParam) 组合，按出现频率从高到低。
///
/// - `(0xD, 1)`：社区在 24H2 上报告有效的组合；
/// - `(0, 1)`：早期资料里"lParam 传 1 才会在 DefView 之后创建"的写法；
/// - `(0, 0)`：最经典的写法，Win10 ~ 23H2 通用。
///
/// 每试一次就重新枚举，成功即停——**多发一次会多造一个 WorkerW**，
/// 那些多余的窗口会一直留在 Explorer 里。
const SPAWN_ATTEMPTS: [(usize, isize); 3] = [(0xD, 1), (0, 1), (0, 0)];

/// 发消息后等待 Explorer 建窗口的轮询节奏。
const SPAWN_POLL_INTERVAL: Duration = Duration::from_millis(30);
const SPAWN_POLL_TIMES: usize = 12;

/// 发送 `0x052C` 的超时（毫秒）。Explorer 卡住时不能让我们的线程一起挂。
const SPAWN_TIMEOUT_MS: u32 = 1200;

const CLASS_PROGMAN: &str = "Progman";
const CLASS_WORKERW: &str = "WorkerW";
const CLASS_DEFVIEW: &str = "SHELLDLL_DefView";
const CLASS_LISTVIEW: &str = "SysListView32";

// 样式位直接写数值，和 `window.rs` 保持同一套写法（那边也是这么做的）。
const WS_CHILD_BITS: u32 = 0x4000_0000;
const WS_POPUP_BITS: u32 = 0x8000_0000;
const WS_VISIBLE_BITS: u32 = 0x1000_0000;
const WS_CLIPCHILDREN_BITS: u32 = 0x0200_0000;
const WS_CLIPSIBLINGS_BITS: u32 = 0x0400_0000;
const WS_EX_LAYERED_BITS: u32 = 0x0008_0000;
const WS_EX_NOACTIVATE_BITS: u32 = 0x0800_0000;
const WS_EX_TOOLWINDOW_BITS: u32 = 0x0000_0080;

/// 挂载通道：最终把窗口挂到了哪一层。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountStrategy {
    /// `Progman` 下、Z 序位于 `DefView` 之后的 `WorkerW`（24H2 的壁纸渲染层）。
    WorkerWUnderProgman,
    /// `Progman` 本身，Z 序插在 `DefView` 正下方（官方文档描述的兜底做法）。
    ProgmanBelowDefView,
    /// 经典架构：`DefView` 所在 `WorkerW` 的下一个兄弟窗口。
    ClassicWorkerW,
    /// `SHELLDLL_DefView` 的子窗口，Z 序在 `SysListView32`（图标）之下。
    ///
    /// **只是兜底，不能当主方案**：实测图标列表是不透明窗口，会把我们整块
    /// 盖住。只有"桌面已升起"（壁纸层存在）时它才变透明，那时才看得见。
    DefViewUnderIcons,
    /// 完全不 SetParent：把窗口做成顶层分层窗口，压到 Z 序最底。
    ///
    /// 实验性方案。好处是彻底绕开跨进程父子关系（Explorer 重启也不会连带
    /// 销毁我们的窗口）；难点是"压在 Progman 之下"能不能透出来，取决于
    /// Progman 是否真的没有绘制内容。
    TopLevelBehindDesktop,
}

impl MountStrategy {
    pub fn label(self) -> &'static str {
        match self {
            Self::WorkerWUnderProgman => "Progman 下的 WorkerW（24H2 壁纸层）",
            Self::ProgmanBelowDefView => "Progman 直挂 + DefView 正下方（兜底）",
            Self::ClassicWorkerW => "经典架构的 WorkerW（Win10 ~ 23H2）",
            Self::DefViewUnderIcons => "DefView 之下、图标列表之下（兜底）",
            Self::TopLevelBehindDesktop => "顶层窗口压到 Z 序最底（不挂载）",
        }
    }

    /// 是不是兜底方案。兜底能显示，但更依赖分层窗口的合成行为。
    pub fn is_fallback(self) -> bool {
        matches!(self, Self::ProgmanBelowDefView)
    }
}

/// 挂载的可调参数。
///
/// 存在的理由：24H2 上的正确做法有多种说法（挂 Progman 还是 WorkerW、
/// 要不要 `WS_EX_LAYERED`），而官方文档与社区实践并不完全一致。与其相信
/// 某一方，不如把这些开关暴露出来，用同一台机器实测出哪一种真的能显示。
#[derive(Debug, Clone, Copy)]
pub struct MountOptions {
    /// 是否给窗口加 `WS_EX_LAYERED`。
    ///
    /// **默认关闭，且正常路径不该打开**：分层窗口的内容只能来自分层表面，
    /// 打开它等于让 DXGI 呈现静默失效。留着这个开关只为做对照实验
    /// （`--mount-layered`），验证"分层 + GDI"在本机到底能不能显示。
    pub layered: bool,
    /// 强制使用某种策略；`None` 表示按运行时探测结果自动选择。
    ///
    /// 强制指定时**不会**悄悄换成别的策略——失败就报错，这样实验结论才可信。
    pub force: Option<MountStrategy>,
}

// 下面这段"可以用 derive 代替"的手写 impl 是有意保留的：
// 每个字段的取值理由都写在注释里，derive 会把它们逼到没有人会去读的地方。
#[allow(clippy::derivable_impls)]
impl Default for MountOptions {
    fn default() -> Self {
        Self {
            // 默认**不加** WS_EX_LAYERED。
            //
            // 这是实测结论，不是偏好：分层窗口的内容只能来自分层表面，
            // 而 DXGI swapchain 无法呈现到分层窗口上——加了分层就等于
            // 把 mpv 的 GPU 呈现路堵死。24H2 的壁纸层里 GDI 内容根本进不了
            // 合成（实测窗口 DC 有正确像素、屏幕全无），所以能用的只有
            // 非分层 + DXGI 这一条路。
            layered: false,
            force: None,
        }
    }
}

impl MountOptions {
    /// 一条人类可读的配置描述，用于日志和报告。
    pub fn label(&self) -> String {
        format!(
            "{}{}",
            if self.layered {
                "分层窗口"
            } else {
                "非分层窗口"
            },
            match self.force {
                Some(strategy) => format!(" + 强制 {}", strategy.label()),
                None => " + 自动选层".to_string(),
            }
        )
    }
}

/// 屏幕上一个采样点。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SamplePoint {
    pub x: i32,
    pub y: i32,
    pub rgb: Option<(u8, u8, u8)>,
    /// 该点最上层的窗口类名（空字符串表示取不到）。
    pub top_class: &'static str,
}

/// 挂载结果与自检结论。
///
/// 这个结构是给**人**看的，所以每个字段都对应一个可独立验证的事实，
/// 而不是"成功/失败"一个布尔值——出问题时能立刻定位是哪一环。
#[derive(Debug, Clone)]
pub struct MountReport {
    pub strategy: MountStrategy,
    pub target: isize,
    pub target_class: String,
    pub defview: Option<isize>,
    /// 催生壁纸层的过程记录，每行一次尝试。
    pub spawn_log: Vec<String>,
    /// `GetParent(hwnd)` 是否等于目标窗口。
    pub parent_ok: bool,
    /// `WS_CHILD` 是否已置位（否则是"半挂载"）。
    pub child_style_ok: bool,
    /// 是否位于 `DefView` 之下。`None` 表示层级关系无法判定。
    pub z_order_ok: Option<bool>,
    /// 桌面中心点的命中窗口类名。
    pub hit_test_class: String,
    /// 命中测试是否通过（即点击没有被我们的窗口截走）。
    pub hit_test_ok: bool,
    /// 屏幕像素采样：与棋盘格设计色一致的点数。
    pub paint_matched: usize,
    /// 屏幕像素采样：明文不一致的点数（说明画面没上去或被擦掉）。
    pub paint_mismatched: usize,
    /// 屏幕像素采样：被其它窗口遮挡、不参与判定的点数。
    pub paint_covered: usize,
    /// 本次挂载是否做了**有意义的**像素判定。
    ///
    /// 只有调用方明确指定了期望颜色（`WB_EXPECT_RGB`）时才为 `true`。
    /// 正式运行时窗口里是视频帧，颜色无法预知，硬做比对方只会得到假失败。
    pub paint_checked: bool,
    /// 窗口自身 DC 采样：与设计色一致的点数。
    ///
    /// 这一项和 `paint_matched` 配合能区分两类完全不同的故障：
    /// 窗口 DC 有正确像素但屏幕没有 → 绘制没问题，是**合成/层级**没生效；
    /// 窗口 DC 也读不到正确像素 → 绘制本身就没发生。
    pub window_paint_matched: usize,
    /// 窗口自身 DC 采样：能读到像素的点数（0 常见于分层窗口读不了 DC）。
    pub window_paint_readable: usize,
    /// DWM 是否把窗口标记为 cloaked（`Some(0)` = 正常参与合成）。
    ///
    /// 这一项很关键：cloaked 窗口即使样式、Z 序、绘制全都正确，屏幕上也是空的。
    pub dwm_cloaked: Option<u32>,
    /// 不一致采样点的明细（坐标、期望色、实际色、该点最上层窗口类名）。
    ///
    /// 只保留前几条：诊断时需要的是"差在哪"，不是全部。
    pub paint_detail: Vec<String>,
}

impl MountReport {
    /// 全部自检是否通过。
    ///
    /// 注意 `paint_*` 只在有可用采样点时才参与判定：用户屏幕上可能全是
    /// 别的窗口，那种情况下"看不到"不代表挂载失败。
    pub fn passed(&self) -> bool {
        self.parent_ok
            && self.child_style_ok
            && self.z_order_ok != Some(false)
            && self.hit_test_ok
            // 像素只在"明确指定了期望颜色"时才参与判定，其余情况它没有意义。
            //
            // 判据是"至少一个采样点读到了期望色"，而不是"全部一致"：
            // 桌面图标、半透明标签、DWM 的色彩空间转换都会让个别点偏色，
            // 要求全中会把成功判成失败（实测吃过这个亏）。
            && (!self.paint_checked || self.paint_matched > 0)
    }

    /// 采样结论的一句话描述。
    pub fn paint_summary(&self) -> String {
        let total = self.paint_matched + self.paint_mismatched + self.paint_covered;
        if total == 0 {
            return "未采样".to_string();
        }
        if self.paint_matched == 0 && self.paint_covered == total {
            return format!("{total} 个采样点全被其它窗口遮挡，无法判定");
        }
        format!(
            "{}/{} 一致，{} 不一致，{} 被遮挡",
            self.paint_matched, total, self.paint_mismatched, self.paint_covered
        )
    }
}

/// 把窗口挂到桌面层（使用默认参数）。
///
/// 必须在窗口所属线程调用（本模块会被宿主线程调用）。成功返回自检报告，
/// 失败返回错误且**不改动桌面**——所有降级都在内部完成，仍失败才报错。
pub fn mount(hwnd: HWND) -> Result<MountReport> {
    mount_with(hwnd, MountOptions::default())
}

/// 带参数的挂载。参数说明见 [`MountOptions`]。
pub fn mount_with(hwnd: HWND, options: MountOptions) -> Result<MountReport> {
    if hwnd.is_invalid() {
        bail!("宿主窗口句柄无效，无法挂载");
    }

    // SAFETY: 只是按类名查顶层窗口，Explorer 没运行时返回错误。
    let progman = unsafe { FindWindowW(w!("Progman"), None) }
        .map_err(|err| anyhow!("找不到 Progman 窗口（Explorer 是否在运行？）：{err}"))?;

    let mut spawn_log = Vec::new();

    // 实验分支：不挂载，直接把窗口压到所有顶层窗口之下。
    if options.force == Some(MountStrategy::TopLevelBehindDesktop) {
        return mount_as_bottom_top_level(hwnd, options, progman);
    }

    let (target, defview, strategy) = resolve_target(progman, options, &mut spawn_log)?;

    log::info!(
        "挂载目标：{} 0x{:08X}（策略：{}，配置：{}）",
        class_of(target),
        target.0 as isize as u32,
        strategy.label(),
        options.label()
    );

    // 顺序很关键：改样式 → 设 alpha → SetParent → 定尺寸和 Z 序。
    apply_mount_styles(hwnd, options)?;

    // SAFETY: hwnd 有效；target 是刚验证存在的窗口。
    unsafe { SetParent(hwnd, Some(target)) }.context("SetParent 失败（可能被 UIPI 拦截）")?;

    let (width, height) = client_size(target)?;
    // Progman 兜底时要插到 DefView 正下方；挂在 WorkerW 下则直接沉到底部。
    let insert_after = match strategy {
        MountStrategy::ProgmanBelowDefView => defview,
        // 插到图标列表之下。没有列表窗口时沉到底部——同样在图标下面。
        MountStrategy::DefViewUnderIcons => {
            defview.and_then(|dv| child_of_class(dv, CLASS_LISTVIEW))
        }
        _ => None,
    };
    place_window(hwnd, insert_after, width, height)?;

    // 几何与层级快照：挂载失败时，靠它一眼区分"尺寸/坐标错了"和"合成没生效"。
    for line in geometry_dump(hwnd) {
        log::info!("{line}");
    }

    // 跨进程父子关系刚建立时，系统不会主动给我们发 WM_PAINT，
    // 必须自己催一次，否则第一帧要等到别的事件才出现。
    // SAFETY: hwnd 有效，重绘请求会被投递到本线程的消息队列。
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, true);
        let _ = UpdateWindow(hwnd);
    }

    // 实验：用 UpdateLayeredWindow 直接向合成器推一张纯色，绕过 GDI 重定向表面。
    // 24H2 下分层子窗口的 GDI 内容可能进不了合成，这一步就是用来确认这一点的。
    if let Ok(value) = std::env::var("WB_ULW") {
        match push_solid_layer(hwnd, parse_rgb(&value)) {
            Ok(()) => log::info!("已用 UpdateLayeredWindow 推入纯色 {value}"),
            Err(err) => log::warn!("UpdateLayeredWindow 失败：{err:#}"),
        }
    }

    // 实验：用 D3D11 swapchain 推一帧洋红。GDI 路线在本机实测不可见，
    // 这一步用来判断"换成 GPU 呈现能不能显示"——直接决定 mpv 方案可行性。
    if let Ok(value) = std::env::var("WB_DX") {
        let seconds: u64 = value.parse().unwrap_or(3);
        if let Err(err) = super::d3d_probe::present_solid(hwnd, seconds, [1.0, 0.0, 1.0, 1.0]) {
            log::warn!("D3D11 呈现失败：{err:#}");
        }
    }

    // 诊断实验：临时隐藏壁纸层再截图。
    // 它盖在同窗口的 GDI/分层子窗口之上——那 GDI 路线就不可能成功。
    if std::env::var("WB_HIDE_WALLPAPER").is_ok() {
        if let Some(defview) = defview {
            if let Some(worker) = wallpaper_layer_under_progman(progman, defview) {
                log::info!("诊断：临时隐藏壁纸层 0x{:08X}", worker.0 as isize as u32);
                // SAFETY: 只切换可见性，诊断结束后会恢复。
                unsafe {
                    let _ = ShowWindow(worker, SW_HIDE);
                }
                std::thread::sleep(Duration::from_millis(500));
                if let Ok(path) = std::env::var("WB_CAPTURE") {
                    let path = format!("{path}.nowall.bmp");
                    let _ = super::capture::capture_screen_to_bmp(std::path::Path::new(&path));
                }
                unsafe {
                    let _ = ShowWindow(worker, SW_SHOW);
                }
            }
        }
    }

    // 需要视觉证据时抓一张屏（环境变量控制，默认不抓，避免每次挂载都写 6MB 文件）。
    if let Ok(path) = std::env::var("WB_CAPTURE") {
        match super::capture::capture_screen_to_bmp(std::path::Path::new(&path)) {
            Ok((w, h)) => log::info!("已抓取挂载后的屏幕：{path}（{w}x{h}）"),
            Err(err) => log::warn!("抓取屏幕失败：{err:#}"),
        }
    }

    let mut report = verify(hwnd, target, defview, strategy, spawn_log);

    // 屏幕采样比任何窗口属性都更能说明"画面到底上没上去"。
    let (matched, mismatched, covered, samples) = sample_screen_against_checkerboard(hwnd);
    report.paint_matched = matched;
    report.paint_mismatched = mismatched;
    report.paint_covered = covered;
    report.paint_checked = expected_paint().is_some();

    // 把不一致的点翻译成人能看的证据：坐标 + 期望 + 实际 + 该点是谁。
    report.paint_detail = mismatch_detail(hwnd, &samples);

    // 再看一眼窗口自己的 DC：用来区分"没画"和"画了但没合成上去"。
    let (window_matched, window_readable) = sample_window_dc(hwnd);
    report.window_paint_matched = window_matched;
    report.window_paint_readable = window_readable;

    if report.passed() {
        log::info!("桌面挂载完成并通过自检：{}", report.paint_summary());
    } else {
        log::warn!("桌面挂载自检未全部通过：{report:?}");
    }

    Ok(report)
}

/// 实验分支：把窗口做成顶层分层窗口并压到 Z 序最底，不做 `SetParent`。
fn mount_as_bottom_top_level(
    hwnd: HWND,
    options: MountOptions,
    progman: HWND,
) -> Result<MountReport> {
    let style = window_style(hwnd);
    // 清掉 WS_CHILD（万一之前挂过），保留弹窗 + 可见。
    let new_style = (style & !WS_CHILD_BITS) | WS_POPUP_BITS | WS_VISIBLE_BITS;
    // SAFETY: 只改本进程窗口样式。
    unsafe { SetWindowLongPtrW(hwnd, GWL_STYLE, new_style as isize) };

    let mut ex = window_ex_style(hwnd) | WS_EX_NOACTIVATE_BITS | WS_EX_TOOLWINDOW_BITS;
    if options.layered {
        ex |= WS_EX_LAYERED_BITS;
    }
    unsafe { SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex as isize) };
    if options.layered {
        unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA) }
            .context("设置分层 alpha 失败")?;
    }

    let (width, height) = screen_size();
    // HWND_BOTTOM：排到所有顶层窗口之后。这不会置顶，也不会抢焦点。
    // SAFETY: 顶层窗口，坐标是屏幕坐标。
    unsafe {
        SetWindowPos(
            hwnd,
            Some(HWND_BOTTOM),
            0,
            0,
            width,
            height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_FRAMECHANGED,
        )
    }
    .context("SetWindowPos 压到底部失败")?;

    let mut report = verify(
        hwnd,
        progman,
        None,
        MountStrategy::TopLevelBehindDesktop,
        Vec::new(),
    );
    // 这个策略没有父窗口，"父窗口校验"改成"确认确实是顶层窗口"。
    report.parent_ok = unsafe { GetParent(hwnd) }.is_err();
    // Z 序改成比较顶层顺序：我们要在 Progman 之后（更靠下）。
    report.z_order_ok = top_level_order_ok(hwnd, progman);

    let (matched, mismatched, covered, samples) = sample_screen_against_checkerboard(hwnd);
    report.paint_matched = matched;
    report.paint_mismatched = mismatched;
    report.paint_covered = covered;
    report.paint_checked = expected_paint().is_some();
    report.paint_detail = mismatch_detail(hwnd, &samples);
    let (window_matched, window_readable) = sample_window_dc(hwnd);
    report.window_paint_matched = window_matched;
    report.window_paint_readable = window_readable;

    if let Ok(path) = std::env::var("WB_CAPTURE") {
        let _ = super::capture::capture_screen_to_bmp(std::path::Path::new(&path));
    }

    log::info!("顶层压底方案自检：{report:?}");
    Ok(report)
}

/// 比较两个顶层窗口的 Z 序：`a` 是否在 `b` 之后（更靠下）。
fn top_level_order_ok(a: HWND, b: HWND) -> Option<bool> {
    let tops = unsafe { top_level() };
    let index_a = tops.iter().position(|hwnd| same(*hwnd, a))?;
    let index_b = tops.iter().position(|hwnd| same(*hwnd, b))?;
    Some(index_a > index_b)
}

/// 把不一致的屏幕采样点翻译成可读明细。
fn mismatch_detail(host: HWND, samples: &[SamplePoint]) -> Vec<String> {
    let cell = window::cell_size_for_dpi(window_dpi(host));
    let [color_a, color_b] = window::cell_colors();
    let expected = expected_paint();
    samples
        .iter()
        .filter(|sample| is_desktop_layer_class(sample.top_class))
        .filter_map(|sample| {
            let rgb = sample.rgb?;
            let want = match expected {
                Some(ExpectedPaint::Solid(color)) => color,
                Some(ExpectedPaint::Checkerboard) | None => {
                    expected_cell_color(&(sample.x, sample.y), cell, color_a, color_b)
                }
            };
            if rgb_close(rgb, want, 8) {
                return None;
            }
            Some(format!(
                "({:>4},{:>4}) 期望 #{:02X}{:02X}{:02X} 实际 #{:02X}{:02X}{:02X} 最上层={}",
                sample.x, sample.y, want.0, want.1, want.2, rgb.0, rgb.1, rgb.2, sample.top_class
            ))
        })
        .take(6)
        .collect()
}

/// 选定挂载目标，必要时催生壁纸层。
fn resolve_target(
    progman: HWND,
    options: MountOptions,
    spawn_log: &mut Vec<String>,
) -> Result<(HWND, Option<HWND>, MountStrategy)> {
    // 新架构的判据：DefView 是 Progman 的直接子窗口。
    let defview_under_progman = child_of_class(progman, CLASS_DEFVIEW);

    // 用户强制指定策略时严格照办，不偷偷换方案——否则实验数据没有意义。
    match options.force {
        Some(MountStrategy::ProgmanBelowDefView) => {
            let defview = defview_under_progman
                .context("强制 Progman 直挂，但 Progman 下没有 SHELLDLL_DefView（不是新架构？）")?;
            spawn_log.push("按指定策略直接挂 Progman（跳过 WorkerW）".to_string());
            return Ok((progman, Some(defview), MountStrategy::ProgmanBelowDefView));
        }
        Some(MountStrategy::ClassicWorkerW) => {
            let (defview, worker) =
                classic_layer().context("强制经典架构，但没找到带 DefView 的 WorkerW")?;
            spawn_log.push("按指定策略使用经典架构 WorkerW".to_string());
            return Ok((worker, Some(defview), MountStrategy::ClassicWorkerW));
        }
        Some(MountStrategy::DefViewUnderIcons) => {
            let defview =
                defview_under_progman.context("强制 DefView 通道，但 Progman 下没有 DefView")?;
            spawn_log.push("按指定策略挂 DefView（不发 0x052C）".to_string());
            return Ok((defview, Some(defview), MountStrategy::DefViewUnderIcons));
        }
        Some(MountStrategy::TopLevelBehindDesktop) => {
            unreachable!("该策略在 mount_with 里已提前返回")
        }
        Some(MountStrategy::WorkerWUnderProgman) => {
            let defview =
                defview_under_progman.context("强制 WorkerW 策略，但 Progman 下没有 DefView")?;
            let worker = match wallpaper_layer_under_progman(progman, defview) {
                Some(worker) => worker,
                None => {
                    spawn_log.push("Progman 下没有 WorkerW，开始催生".to_string());
                    spawn_wallpaper_layer(progman, defview, spawn_log)
                        .context("强制 WorkerW 策略，但壁纸层催生失败")?
                }
            };
            return Ok((worker, Some(defview), MountStrategy::WorkerWUnderProgman));
        }
        None => {}
    }

    if let Some(defview) = defview_under_progman {
        // 新架构的自动首选：Progman 下的 WorkerW 壁纸层。
        return Ok(match wallpaper_layer_under_progman(progman, defview) {
            Some(worker) => (worker, Some(defview), MountStrategy::WorkerWUnderProgman),
            None => {
                // 24H2 的壁纸层是懒加载的，不存在就要催生。
                //
                // 实测（build 26300）：催生出来的 WorkerW 一开始是空的，
                // 桌面会变成纯白——**这正是我们要的效果**：它成了最底层的
                // 绘制者，我们的窗口挂进去就是新的"壁纸"。退出时必须重放
                // 系统壁纸让 Explorer 把原来的图铺回来（见 unmount）。
                spawn_log.push("Progman 下没有 WorkerW（壁纸层尚未创建），开始催生".to_string());
                match spawn_wallpaper_layer(progman, defview, spawn_log) {
                    Some(worker) => (worker, Some(defview), MountStrategy::WorkerWUnderProgman),
                    None => {
                        // 催不出来就挂 DefView：在旧结构上也能显示，
                        // 只是 24H2 的图标列表不透明时会被挡住。
                        spawn_log.push(
                            "催生失败，退到 DefView 通道（图标列表不透明时会被挡住）".to_string(),
                        );
                        (defview, Some(defview), MountStrategy::DefViewUnderIcons)
                    }
                }
            }
        });
    }

    // 经典架构：DefView 挂在某个顶层 WorkerW 下。
    if let Some((defview, worker)) = classic_layer() {
        spawn_log.push("判定为经典架构（DefView 在 WorkerW 下），无需催生".to_string());
        return Ok((worker, Some(defview), MountStrategy::ClassicWorkerW));
    }

    bail!(
        "既没在 Progman 下找到 SHELLDLL_DefView，也没找到经典架构的 WorkerW。\
         Explorer 可能没正常运行，或桌面被第三方软件改过结构。\
         请先运行 `test-wallpaper probe` 查看实际窗口树。"
    )
}

/// 找 Progman 下、Z 序位于 `defview` 之后的 `WorkerW`。
///
/// 只认"Progman 的直接子窗口"，不做全局类名搜索——同名窗口太多，
/// 全局搜必然选错。
fn wallpaper_layer_under_progman(progman: HWND, defview: HWND) -> Option<HWND> {
    // SAFETY: 两个句柄都来自上层验证。
    let children = unsafe { children_of(progman) };

    let defview_index = children.iter().position(|child| same(*child, defview))?;
    children
        .iter()
        .skip(defview_index + 1)
        .copied()
        .find(|child| is_class(*child, CLASS_WORKERW))
}

/// 经典架构：返回 (`DefView`, 它所在的 WorkerW 的下一个兄弟 WorkerW)。
fn classic_layer() -> Option<(HWND, HWND)> {
    // SAFETY: 枚举顶层窗口，只读。
    let tops = unsafe { top_level() };
    for top in tops {
        if !is_class(top, CLASS_WORKERW) {
            continue;
        }
        let Some(defview) = child_of_class(top, CLASS_DEFVIEW) else {
            continue;
        };
        // 经典结构里，壁纸层紧跟在图标层后面（Z 序更低）。
        let mut next = unsafe { GetWindow(top, GW_HWNDNEXT) }.ok();
        while let Some(hwnd) = next {
            if is_class(hwnd, CLASS_WORKERW) {
                return Some((defview, hwnd));
            }
            next = unsafe { GetWindow(hwnd, GW_HWNDNEXT) }.ok();
        }
    }
    None
}

/// 逐个参数组合催生壁纸层，成功即返回。
fn spawn_wallpaper_layer(
    progman: HWND,
    defview: HWND,
    spawn_log: &mut Vec<String>,
) -> Option<HWND> {
    for (index, (wparam, lparam)) in SPAWN_ATTEMPTS.iter().enumerate() {
        // SAFETY: 向 Explorer 的 Progman 投递一条自定义消息。
        // 用 SendMessageTimeout 而不是 SendMessage：Explorer 卡住时我们不会一起挂。
        let result = unsafe {
            SendMessageTimeoutW(
                progman,
                WM_SPAWN_WORKERW,
                windows::Win32::Foundation::WPARAM(*wparam),
                windows::Win32::Foundation::LPARAM(*lparam),
                SMTO_NORMAL | SMTO_ABORTIFHUNG,
                SPAWN_TIMEOUT_MS,
                None,
            )
        };
        spawn_log.push(format!(
            "第 {} 次：0x{WM_SPAWN_WORKERW:04X} wParam=0x{wparam:X} lParam={lparam} → 返回 {}",
            index + 1,
            result.0
        ));

        // 给 Explorer 一点时间建窗口，然后重新枚举。不要 sleep 固定 1 秒：
        // 正常情况 30~60 ms 就出来了，白等会让启动变慢。
        let deadline = Instant::now() + SPAWN_POLL_INTERVAL * SPAWN_POLL_TIMES as u32;
        while Instant::now() < deadline {
            if let Some(worker) = wallpaper_layer_under_progman(progman, defview) {
                spawn_log.push(format!("壁纸层已出现：{}", class_of(worker)));
                return Some(worker);
            }
            std::thread::sleep(SPAWN_POLL_INTERVAL);
        }
        spawn_log.push("  等待超时，壁纸层仍未出现".to_string());
    }

    spawn_log.push("三种参数组合都没能催生壁纸层，改用 Progman 直挂".to_string());
    None
}

/// 改样式：把顶层弹窗变成桌面层里的分层子窗口。
///
/// **必须在 `SetParent` 之前做**。反过来会停在"半挂载"状态——样式还是
/// `WS_POPUP` 却已经有了父窗口，窗口会卡在屏幕左上角、尺寸也不对。
fn apply_mount_styles(hwnd: HWND, options: MountOptions) -> Result<()> {
    let style = window_style(hwnd);
    let new_style = (style & !WS_POPUP_BITS)
        | WS_CHILD_BITS
        | WS_VISIBLE_BITS
        | WS_CLIPCHILDREN_BITS
        | WS_CLIPSIBLINGS_BITS;
    // SAFETY: 只改本进程创建的窗口的样式位。
    unsafe { SetWindowLongPtrW(hwnd, GWL_STYLE, new_style as isize) };

    let ex_style = window_ex_style(hwnd);
    let mut new_ex = ex_style | WS_EX_NOACTIVATE_BITS | WS_EX_TOOLWINDOW_BITS;
    // 默认不加 WS_EX_LAYERED：它会堵死 DXGI 呈现（分层窗口的内容只能来自
    // 分层表面）。保留开关是为了做"分层 + GDI"的对照实验。
    if options.layered {
        new_ex |= WS_EX_LAYERED_BITS;
    }
    // SAFETY: 同上。
    unsafe { SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_ex as isize) };

    if options.layered {
        // 新建分层窗口的默认 alpha 是 0（完全透明）。不设这一句的表现是
        // "挂载成功但屏幕上看不到任何东西"，极难排查，所以单独强调。
        // SAFETY: 窗口刚刚置上 WS_EX_LAYERED。
        unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA) }
            .context("设置分层窗口 alpha 失败（窗口会完全透明）")?;
    }

    Ok(())
}

/// 把窗口放到父窗口客户区 (0,0) 并铺满，同时调整 Z 序。
fn place_window(hwnd: HWND, insert_after: Option<HWND>, width: i32, height: i32) -> Result<()> {
    // SWP_FRAMECHANGED 不能省：`WS_EX_LAYERED` 是用 SetWindowLongPtr 后加的，
    // 不加这个标志时系统可能仍按旧样式合成——表现就是"窗口一切都对，但屏幕上
    // 什么都没有"。这类问题不会报任何错，只能靠这个标志解决。
    // SAFETY: 父窗口是刚 SetParent 的目标；坐标是父客户区坐标。
    unsafe {
        SetWindowPos(
            hwnd,
            Some(insert_after.unwrap_or(HWND_BOTTOM)),
            0,
            0,
            width,
            height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_FRAMECHANGED,
        )
    }
    .context("SetWindowPos 定位子窗口失败")
}

/// 自检：父窗口、样式、Z 序、命中测试。
fn verify(
    hwnd: HWND,
    target: HWND,
    defview: Option<HWND>,
    strategy: MountStrategy,
    spawn_log: Vec<String>,
) -> MountReport {
    let parent_ok = unsafe { GetParent(hwnd) }
        .map(|parent| same(parent, target))
        .unwrap_or(false);

    let child_style_ok = window_style(hwnd) & WS_CHILD_BITS != 0;

    // Z 序判定分三种关系：
    // - 挂在 DefView 下：我们自己就是 DefView 的子窗口，只需确认在图标列表之下；
    // - 同父（Progman 直挂）：比较兄弟顺序；
    // - 跨层（挂在 WorkerW 下）：比较 WorkerW 与 DefView 的兄弟顺序。
    let z_order_ok = match strategy {
        MountStrategy::DefViewUnderIcons => match defview {
            Some(defview) => match unsafe { GetParent(hwnd) } {
                Ok(parent) if same(parent, defview) => {
                    match child_of_class(defview, CLASS_LISTVIEW) {
                        Some(listview) => sibling_order_ok(defview, hwnd, listview),
                        // 没有图标列表时"在图标之下"自动成立。
                        None => Some(true),
                    }
                }
                _ => Some(false),
            },
            None => None,
        },
        _ => match defview {
            Some(defview) => match (unsafe { GetParent(defview) }, unsafe { GetParent(hwnd) }) {
                (Ok(def_parent), Ok(our_parent)) if same(def_parent, our_parent) => {
                    sibling_order_ok(our_parent, hwnd, defview)
                }
                (Ok(def_parent), Ok(our_parent)) => {
                    // 我们挂在 WorkerW 下：要求这个 WorkerW 本身在 DefView 之下。
                    sibling_order_ok(def_parent, our_parent, defview)
                }
                _ => None,
            },
            None => None,
        },
    };

    let hit = hit_test_center(hwnd);
    let hit_test_class = class_of(hit);
    let hit_test_ok = hit_test_verdict(hit, hwnd, &hit_test_class);

    MountReport {
        strategy,
        target: target.0 as isize,
        target_class: class_of(target),
        defview: defview.map(|hwnd| hwnd.0 as isize),
        spawn_log,
        parent_ok,
        child_style_ok,
        z_order_ok,
        hit_test_class,
        hit_test_ok,
        paint_matched: 0,
        paint_mismatched: 0,
        paint_covered: 0,
        paint_checked: false,
        window_paint_matched: 0,
        window_paint_readable: 0,
        dwm_cloaked: dwm_cloaked(hwnd),
        paint_detail: Vec::new(),
    }
}

/// 判断 `a` 是否在 `b` 之后（Z 序更低）。
///
/// 纯函数，方便单测：真实窗口顺序在测试环境里没法构造。
fn sibling_order_ok(parent: HWND, a: HWND, b: HWND) -> Option<bool> {
    // SAFETY: 只是枚举子窗口。
    let children = unsafe { children_of(parent) };
    let index_a = children.iter().position(|child| same(*child, a))?;
    let index_b = children.iter().position(|child| same(*child, b))?;
    Some(index_a > index_b)
}

/// 命中测试是否合格：屏幕上那一点不能是我们的窗口。
///
/// 不需要"必须命中 SysListView32"这么严：图标被用户隐藏、或鼠标位置落在
/// 任务栏上，都会返回别的窗口。真正的验收只有一条——**不能挡住点击**。
fn hit_test_verdict(hit: HWND, host: HWND, hit_class: &str) -> bool {
    if hit.is_invalid() || hit_class.is_empty() {
        // 取不到命中窗口时不能判失败，否则在无桌面图标的环境里会误报。
        return true;
    }
    !same(hit, host)
}

/// 桌面中心那一点命中的窗口。
fn hit_test_center(host: HWND) -> HWND {
    let mut rect = RECT::default();
    // SAFETY: 只读查询。
    if unsafe { GetClientRect(host, &mut rect) }.is_err() {
        return HWND::default();
    }
    let mut origin = POINT { x: 0, y: 0 };
    // 子窗口坐标是相对父客户区的，命中测试要屏幕坐标，所以先换算。
    // SAFETY: origin 是有效的栈变量。
    unsafe {
        let _ = windows::Win32::Graphics::Gdi::ClientToScreen(host, &mut origin);
    }
    let point = POINT {
        x: origin.x + (rect.right - rect.left) / 2,
        y: origin.y + (rect.bottom - rect.top) / 2,
    };
    // SAFETY: 只读查询。
    unsafe { WindowFromPoint(point) }
}

/// 屏幕像素与棋盘格设计色比对。
///
/// 这是"画面到底上没上去"最硬的证据：读的是**合成后的桌面像素**，
/// 不是窗口自己的 DC——后者在分层窗口上可能读出空白。
///
/// 返回 (一致, 不一致, 被遮挡, 采样点)。
fn sample_screen_against_checkerboard(host: HWND) -> (usize, usize, usize, Vec<SamplePoint>) {
    let points = screen_grid();
    let samples = sample_screen(&points);

    let cell = window::cell_size_for_dpi(window_dpi(host));
    let [color_a, color_b] = window::cell_colors();
    let expected = expected_paint();

    let (mut matched, mut mismatched, mut covered) = (0usize, 0usize, 0usize);
    for sample in &samples {
        if !is_desktop_layer_class(sample.top_class) {
            covered += 1;
            continue;
        }
        let Some(rgb) = sample.rgb else {
            covered += 1;
            continue;
        };
        let want = match expected {
            Some(ExpectedPaint::Solid(color)) => color,
            Some(ExpectedPaint::Checkerboard) | None => {
                expected_cell_color(&(sample.x, sample.y), cell, color_a, color_b)
            }
        };
        if rgb_close(rgb, want, 8) {
            matched += 1;
        } else {
            mismatched += 1;
        }
    }

    (matched, mismatched, covered, samples)
}

/// 采样窗口自身 DC，得到 (与设计色一致的点数, 能读到像素的点数)。
///
/// 用途是把故障分成两类：
/// - 窗口 DC 有正确像素、屏幕没有 → 绘制没问题，是层级/合成没生效；
/// - 窗口 DC 也读不到 → 绘制压根没发生（或分层窗口的 DC 读不出内容）。
fn sample_window_dc(host: HWND) -> (usize, usize) {
    let mut rect = RECT::default();
    // SAFETY: 只读查询。
    if unsafe { GetClientRect(host, &mut rect) }.is_err() {
        return (0, 0);
    }
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    if width <= 0 || height <= 0 {
        return (0, 0);
    }

    let cell = window::cell_size_for_dpi(window_dpi(host)).max(1);
    let [color_a, color_b] = window::cell_colors();

    // 按 3 格步长取样：跨过相邻格，能同时覆盖两种颜色，又不会被边框/十字
    // 这类装饰元素误导。
    let mut points = Vec::new();
    let mut expected = Vec::new();
    let mut y = cell / 2;
    while y < height {
        let mut x = cell / 2;
        while x < width {
            points.push((x, y));
            expected.push(expected_cell_color(&(x, y), cell, color_a, color_b));
            x += cell * 3;
        }
        y += cell * 3;
    }

    let samples = window::sample_pixels(host.0 as isize, &points);
    let mut readable = 0;
    let mut matched = 0;
    for (sample, want) in samples.iter().zip(expected.iter()) {
        let Some(rgb) = sample else {
            continue;
        };
        readable += 1;
        if rgb_close(*rgb, *want, 8) {
            matched += 1;
        }
    }
    (matched, readable)
}

/// 屏幕像素比对时用的"期望画面"。
#[derive(Debug, Clone, Copy)]
enum ExpectedPaint {
    /// 宿主窗口自己用 GDI 画的棋盘格，按坐标推算每个格子该是什么色。
    Checkerboard,
    /// 一整块纯色。DXGI 实验用：只要能读到这个色，就证明画面真的上了屏幕。
    Solid((u8, u8, u8)),
}

/// 从环境变量决定比对基准。
///
/// 默认不比对：正式运行时窗口里放的是 mpv 的视频帧，颜色是什么无法预知，
/// 硬拿棋盘格去比只会得到"挂载失败"的假结论（这一步踩过）。
/// 需要客观验证时设 `WB_EXPECT_RGB=r,g,b`。
fn expected_paint() -> Option<ExpectedPaint> {
    let text = std::env::var("WB_EXPECT_RGB").ok()?;
    if text.eq_ignore_ascii_case("checkerboard") {
        return Some(ExpectedPaint::Checkerboard);
    }
    Some(ExpectedPaint::Solid(parse_rgb(&text)))
}

/// 按坐标推算该点应属哪个格子、应是什么颜色。
fn expected_cell_color(
    (x, y): &(i32, i32),
    cell: i32,
    color_a: (u8, u8, u8),
    color_b: (u8, u8, u8),
) -> (u8, u8, u8) {
    let cell = cell.max(1);
    let col = x.div_euclid(cell);
    let row = y.div_euclid(cell);
    if (row + col) % 2 == 0 {
        color_a
    } else {
        color_b
    }
}

/// 找一批**真正露出桌面**的采样点。
///
/// 早先的做法是按固定比例在屏幕上取 5x4 个点，结果用户开着一堆窗口时，
/// 20 个点全被盖住，采样结论直接失真（还差点让我误判"挂载失败"）。
///
/// 现在改成扫描：用 `WindowFromPoint` 逐点问"这一点最上层是谁"，只挑
/// `SysListView32` / `SHELLDLL_DefView` 命中的位置——那是图标层，也就是
/// 桌面真正露出来的地方。
fn screen_grid() -> Vec<(i32, i32)> {
    const TARGET: usize = 20;
    let (width, height) = screen_size();
    let mut points = Vec::with_capacity(TARGET);

    // 先粗扫（24px 一步），命中后跳到 64px 之外，让采样点分散开。
    let mut y = 8;
    while y < height && points.len() < TARGET {
        let mut x = 8;
        while x < width && points.len() < TARGET {
            // SAFETY: 只读查询。
            let top = unsafe { WindowFromPoint(POINT { x, y }) };
            let class = class_of(top);
            let is_desktop = class.eq_ignore_ascii_case(CLASS_LISTVIEW)
                || class.eq_ignore_ascii_case(CLASS_DEFVIEW);
            if is_desktop {
                points.push((x, y));
                x += 64;
            } else {
                x += 24;
            }
        }
        y += 24;
    }

    points
}

/// 主屏尺寸（物理像素）。
fn screen_size() -> (i32, i32) {
    // SAFETY: 只读查询。
    let monitor = unsafe {
        windows::Win32::Graphics::Gdi::MonitorFromPoint(
            POINT { x: 0, y: 0 },
            windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTOPRIMARY,
        )
    };
    let mut info = windows::Win32::Graphics::Gdi::MONITORINFO {
        cbSize: std::mem::size_of::<windows::Win32::Graphics::Gdi::MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { windows::Win32::Graphics::Gdi::GetMonitorInfoW(monitor, &mut info) }.0 == 0 {
        return (1920, 1080);
    }
    let r = info.rcMonitor;
    (r.right - r.left, r.bottom - r.top)
}

/// 读屏幕像素 + 该点最上层窗口类名。
fn sample_screen(points: &[(i32, i32)]) -> Vec<SamplePoint> {
    // SAFETY: GetDC(None) 拿整个屏幕的 DC，用完必须 ReleaseDC(None, _)。
    let hdc = unsafe { GetDC(None) };
    if hdc.is_invalid() {
        return points
            .iter()
            .map(|&(x, y)| SamplePoint {
                x,
                y,
                rgb: None,
                top_class: "",
            })
            .collect();
    }

    let samples = points
        .iter()
        .map(|&(x, y)| {
            // SAFETY: hdc 有效；坐标是屏幕物理像素。
            let color = unsafe { GetPixel(hdc, x, y) };
            let rgb = if color.0 == CLR_INVALID {
                None
            } else {
                Some((color.0 as u8, (color.0 >> 8) as u8, (color.0 >> 16) as u8))
            };
            // SAFETY: 只读查询。
            let top = unsafe { WindowFromPoint(POINT { x, y }) };
            SamplePoint {
                x,
                y,
                rgb,
                top_class: leak_class(top),
            }
        })
        .collect();

    // SAFETY: 与上面的 GetDC 配对。
    unsafe { ReleaseDC(None, hdc) };
    samples
}

/// 把类名转成 `'static` 字符串，供采样结果携带。
///
/// 采样点最多几十个、每次挂载只跑一次，泄漏几个几十字节的字符串可以接受；
/// 换成 `String` 反而要在结构体里堆一堆生命周期。这里明确记录这个取舍。
fn leak_class(hwnd: HWND) -> &'static str {
    if hwnd.is_invalid() {
        return "";
    }
    let name = class_of(hwnd);
    if name.is_empty() {
        return "";
    }
    Box::leak(name.into_boxed_str())
}

/// 该点最上层窗口是否属于桌面层（说明我们的窗口理应在这里显示）。
fn is_desktop_layer_class(class: &str) -> bool {
    class.eq_ignore_ascii_case(CLASS_LISTVIEW)
        || class.eq_ignore_ascii_case(CLASS_DEFVIEW)
        || class.eq_ignore_ascii_case(CLASS_WORKERW)
        || class.eq_ignore_ascii_case(CLASS_PROGMAN)
}

/// 两个颜色是否接近（逐通道容差）。
///
/// 不做严格相等：DWM 合成会做色彩空间转换，读回来的值常有 ±1~3 的偏差。
fn rgb_close(a: (u8, u8, u8), b: (u8, u8, u8), tolerance: u8) -> bool {
    let diff = |x: u8, y: u8| x.abs_diff(y);
    diff(a.0, b.0) <= tolerance && diff(a.1, b.1) <= tolerance && diff(a.2, b.2) <= tolerance
}

/// 一次桌面采样快照，用于"退出后桌面是否恢复"的前后对比。
#[derive(Debug, Clone)]
pub struct ScreenSnapshot {
    pub points: Vec<SamplePoint>,
}

impl ScreenSnapshot {
    /// 与另一次快照比较，返回 (参与对比的点数, 变化的点数)。
    ///
    /// 只比较两次都读到了像素、且都属于桌面层的点：中途有窗口打开/关闭
    /// 不应该被误判成"桌面没恢复"。
    pub fn diff(&self, other: &Self) -> (usize, usize) {
        let mut compared = 0;
        let mut changed = 0;
        for (a, b) in self.points.iter().zip(other.points.iter()) {
            if !is_desktop_layer_class(a.top_class) || !is_desktop_layer_class(b.top_class) {
                continue;
            }
            let (Some(rgb_a), Some(rgb_b)) = (a.rgb, b.rgb) else {
                continue;
            };
            compared += 1;
            if !rgb_close(rgb_a, rgb_b, 12) {
                changed += 1;
            }
        }
        (compared, changed)
    }
}

/// 采样屏幕网格，并把每个点的"最上层窗口类名"一起返回。
///
/// 用于区分"桌面壁纸坏了"和"那一点被别的窗口盖住了"——只读像素分不清这两件事，
/// 必须同时知道那一点属于谁。
pub fn sample_desktop_grid() -> Vec<SamplePoint> {
    sample_screen(&screen_grid())
}

/// 拍一张桌面快照。
pub fn snapshot_desktop() -> ScreenSnapshot {
    let points = screen_grid();
    ScreenSnapshot {
        points: sample_screen(&points),
    }
}

/// 解析 `R,G,B` 形式的颜色，解析失败时用洋红（最显眼、绝不会和壁纸混淆）。
fn parse_rgb(text: &str) -> (u8, u8, u8) {
    let parts: Vec<u8> = text
        .split(',')
        .filter_map(|part| part.trim().parse::<u8>().ok())
        .collect();
    match parts.as_slice() {
        [r, g, b] => (*r, *g, *b),
        _ => (0xFF, 0x00, 0xFF),
    }
}

/// 实验用：用 `UpdateLayeredWindow` 直接把一整块颜色推给合成器。
///
/// 与 GDI 画法的本质区别：GDI 是先画进窗口的**重定向表面**再由 DWM 合成，
/// 而 `UpdateLayeredWindow` 是**我们自己提供表面内容**。如果这条能显示、
/// GDI 那条不能，就说明 24H2 下层子窗口根本没有可用的重定向表面。
fn push_solid_layer(hwnd: HWND, rgb: (u8, u8, u8)) -> Result<()> {
    let mut rect = RECT::default();
    // SAFETY: 只读查询。
    unsafe { GetClientRect(hwnd, &mut rect) }.context("读取窗口客户区失败")?;
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    if width <= 0 || height <= 0 {
        bail!("窗口客户区为空：{width}x{height}");
    }

    // SAFETY: 屏幕 DC 只用于创建兼容资源，用完释放。
    let screen = unsafe { GetDC(None) };
    if screen.is_invalid() {
        bail!("拿不到屏幕 DC");
    }
    let mem = unsafe { CreateCompatibleDC(Some(screen)) };
    if mem.is_invalid() {
        unsafe { ReleaseDC(None, screen) };
        bail!("CreateCompatibleDC 失败");
    }

    // 32 位 DIB + 每像素 alpha：这是 UpdateLayeredWindow 唯一支持的老实格式。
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
    let dib = unsafe { CreateDIBSection(Some(screen), &info, DIB_RGB_COLORS, &mut bits, None, 0) }
        .context("CreateDIBSection 失败")?;
    if bits.is_null() {
        unsafe {
            let _ = DeleteObject(HGDIOBJ(dib.0));
            let _ = DeleteDC(mem);
            let _ = ReleaseDC(None, screen);
        }
        bail!("DIB 缓冲为空");
    }

    // 填色：BGRA，alpha 拉满。
    let count = (width * height) as usize;
    let pixels = unsafe { std::slice::from_raw_parts_mut(bits as *mut u8, count * 4) };
    for chunk in pixels.chunks_exact_mut(4) {
        chunk[0] = rgb.2;
        chunk[1] = rgb.1;
        chunk[2] = rgb.0;
        chunk[3] = 255;
    }

    let previous = unsafe { SelectObject(mem, HGDIOBJ(dib.0)) };
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: 255,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    let dst = POINT { x: 0, y: 0 };
    let size = windows::Win32::Foundation::SIZE {
        cx: width,
        cy: height,
    };
    let src = POINT { x: 0, y: 0 };

    // SAFETY: 所有指针都指向本函数栈上的有效结构；mem 里已选入 32 位 DIB。
    let result = unsafe {
        UpdateLayeredWindow(
            hwnd,
            None,
            Some(&dst),
            Some(&size),
            Some(mem),
            Some(&src),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        )
    };

    // SAFETY: 无论成败都要还原并释放资源，顺序不能反（DIB 不能还选在 DC 里就被删）。
    unsafe {
        if !previous.is_invalid() {
            SelectObject(mem, previous);
        }
        let _ = DeleteObject(HGDIOBJ(dib.0));
        let _ = DeleteDC(mem);
        let _ = ReleaseDC(None, screen);
    }

    result.context("UpdateLayeredWindow 调用失败")
}

/// 查询 DWM 的 cloaked 状态。
///
/// 返回 `None` 表示查询失败（老系统没有这个属性）。`Some(0)` 才是"正常合成"，
/// 非 0 说明窗口被合成器排除在外——典型原因是它被当作另一个虚拟桌面/会话的
/// 窗口，或者属于某个被隐藏的父级合成树。
fn dwm_cloaked(hwnd: HWND) -> Option<u32> {
    let mut value: u32 = 0;
    // SAFETY: value 是 u32，cbattribute 与之匹配；属性 ID 固定。
    let result = unsafe {
        windows::Win32::Graphics::Dwm::DwmGetWindowAttribute(
            hwnd,
            windows::Win32::Graphics::Dwm::DWMWA_CLOAKED,
            &mut value as *mut u32 as *mut c_void,
            std::mem::size_of::<u32>() as u32,
        )
    };
    result.ok().map(|()| value)
}

/// 强制让桌面壁纸层重新绘制一次。
///
/// 目的：`0x052C` 催生出来的 `WorkerW` 一开始是空的。如果它抢在原有壁纸之前
/// 参与合成，桌面就会变成纯白——实测过。这里通过"隐藏 → 显示 → 重绘"逼
/// Explorer 重新把壁纸画进去。
///
/// 返回每一步的实际结果，便于判断哪一步生效。
pub fn force_desktop_repaint() -> Result<Vec<String>> {
    let mut log = Vec::new();

    // SAFETY: 只读查询。
    let progman = unsafe { FindWindowW(w!("Progman"), None) }
        .map_err(|err| anyhow!("找不到 Progman：{err}"))?;
    let Some(defview) = child_of_class(progman, CLASS_DEFVIEW) else {
        bail!("Progman 下没有 SHELLDLL_DefView");
    };
    let Some(worker) = wallpaper_layer_under_progman(progman, defview) else {
        // 没有壁纸层时，问题不在它身上，直接重绘 Progman。
        repair_desktop(progman);
        log.push("没有壁纸层，已重绘 Progman".to_string());
        return Ok(log);
    };
    log.push(format!(
        "壁纸层 = {} 0x{:08X}",
        class_of(worker),
        worker.0 as isize as u32
    ));

    // SAFETY: 只切换可见性，随后恢复。
    unsafe {
        let _ = ShowWindow(worker, SW_HIDE);
    }
    std::thread::sleep(Duration::from_millis(250));
    unsafe {
        let _ = ShowWindow(worker, SW_SHOW);
    }
    std::thread::sleep(Duration::from_millis(150));

    repair_desktop(progman);
    repair_desktop(worker);
    log.push("已对壁纸层与 Progman 下发重绘请求".to_string());

    Ok(log)
}

/// 让桌面重绘被腾出的矩形。
///
/// 必要性：WorkerW / Progman 不会自己重画"子窗口消失后露出来的那块"，
/// 不处理就会在桌面上留下永久残影。这是社区里被反复踩到的坑。
pub fn repair_desktop(target: HWND) {
    if target.is_invalid() {
        return;
    }
    // SAFETY: 只是请求重绘，跨进程调用是允许的。
    unsafe {
        let _ = RedrawWindow(
            Some(target),
            None,
            None,
            RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN | RDW_UPDATENOW,
        );
    }
}

/// 解除挂载：恢复成普通顶层窗口并让桌面重绘。
///
/// 退出流程里调用。若当前不在挂载态则什么也不做（幂等）。
pub fn unmount(hwnd: HWND) -> Result<()> {
    if hwnd.is_invalid() {
        return Ok(());
    }
    if window_style(hwnd) & WS_CHILD_BITS == 0 {
        // 没挂载过，不需要处理。
        return Ok(());
    }

    let parent = unsafe { GetParent(hwnd) }.ok();

    // 先隐藏再改样式：在可见状态下清除 WS_EX_LAYERED 会把当前帧
    // "烤"进桌面合成，留下残影。
    // SAFETY: 只操作本进程窗口。
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
    }

    // SAFETY: 解除父子关系。之前有父窗口，所以返回值不会是 NULL。
    unsafe { SetParent(hwnd, None) }.context("解除挂载（SetParent NULL）失败")?;

    let style = window_style(hwnd);
    let restored = (style & !WS_CHILD_BITS)
        | WS_POPUP_BITS
        | WS_VISIBLE_BITS
        | WS_CLIPCHILDREN_BITS
        | WS_CLIPSIBLINGS_BITS;
    // SAFETY: 同上。
    unsafe { SetWindowLongPtrW(hwnd, GWL_STYLE, restored as isize) };

    let ex_style = window_ex_style(hwnd);
    let restored_ex = ex_style & !(WS_EX_LAYERED_BITS | WS_EX_NOACTIVATE_BITS);
    unsafe { SetWindowLongPtrW(hwnd, GWL_EXSTYLE, restored_ex as isize) };

    if let Some(parent) = parent {
        repair_desktop(parent);
    }

    // 关键一步：让 Explorer 把壁纸重新铺一遍。
    //
    // 不做这一步的后果实测过：24H2 上壁纸层是我们撑起来的，窗口一销毁，
    // 那块区域就变成纯白，桌面看起来像坏了（只有重启 Explorer 才恢复）。
    // 重放系统壁纸是唯一可靠的恢复手段。
    if !super::desktop_wallpaper::repaint_desktop() {
        log::warn!("解挂后未能重放壁纸，桌面可能需要手动重设一次壁纸");
    }

    log::info!("已解除桌面挂载，桌面已请求重绘");
    Ok(())
}

/// 父窗口客户区尺寸。
fn client_size(hwnd: HWND) -> Result<(i32, i32)> {
    let mut rect = RECT::default();
    // SAFETY: 只读查询。
    unsafe { GetClientRect(hwnd, &mut rect) }.context("读取父窗口客户区失败")?;
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    if width <= 0 || height <= 0 {
        bail!("父窗口客户区尺寸异常：{width}x{height}");
    }
    Ok((width, height))
}

/// 打印一份"挂载现场"快照：我们自己的几何、父子关系、以及父窗口的子窗口 Z 序。
///
/// 存在的理由：挂载失败时的现象永远是"屏幕上看不到"，但成因至少有三类——
/// 尺寸/坐标不对、被同层窗口盖住、根本没有合成表面。窗口 DC 采样只能区分
/// 前两类之外的东西，剩下必须靠几何数据。这份输出都是只读查询，跨进程安全。
fn geometry_dump(hwnd: HWND) -> Vec<String> {
    let mut lines = Vec::new();

    let mut rect = RECT::default();
    // SAFETY: 只读查询。
    let _ = unsafe { GetWindowRect(hwnd, &mut rect) };
    let mut client = RECT::default();
    // SAFETY: 只读查询。
    let _ = unsafe { GetClientRect(hwnd, &mut client) };
    let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();

    // 分层属性是"看不见"的头号嫌疑：alpha = 0 时窗口完全透明，其它一切正常。
    let mut alpha: u8 = 0;
    let mut key = COLORREF(0);
    let mut flags: LAYERED_WINDOW_ATTRIBUTES_FLAGS = unsafe { std::mem::zeroed() };
    // SAFETY: 三个出参都指向本函数栈上的有效变量。
    let layered_ok = unsafe {
        GetLayeredWindowAttributes(hwnd, Some(&mut key), Some(&mut alpha), Some(&mut flags))
    }
    .is_ok();
    let layered_text = if layered_ok {
        format!(
            "分层=是 alpha={alpha} 透明色键=0x{:06X} flags=0x{:08X}",
            key.0, flags.0
        )
    } else {
        "分层=否".to_string()
    };

    lines.push(format!(
        "几何：屏幕矩形=({}, {}) {}x{} 客户区={}x{} 可见={} style=0x{:08X} ex=0x{:08X} {layered_text}",
        rect.left,
        rect.top,
        rect.right - rect.left,
        rect.bottom - rect.top,
        client.right - client.left,
        client.bottom - client.top,
        visible,
        window_style(hwnd),
        window_ex_style(hwnd)
    ));

    // SAFETY: 只读查询。
    if let Ok(parent) = unsafe { GetParent(hwnd) } {
        let (pw, ph) = client_size(parent).unwrap_or((0, 0));
        lines.push(format!(
            "父窗口：{} 0x{:08X} 客户区={}x{}",
            class_of(parent),
            parent.0 as isize as u32,
            pw,
            ph
        ));
        // SAFETY: 只枚举子窗口。
        for (index, child) in unsafe { children_of(parent) }.iter().enumerate() {
            let mut child_rect = RECT::default();
            // SAFETY: 只读查询。
            let _ = unsafe { GetWindowRect(*child, &mut child_rect) };
            let child_visible = unsafe { IsWindowVisible(*child) }.as_bool();
            let tag = if same(*child, hwnd) {
                "  <= 我们"
            } else {
                ""
            };
            lines.push(format!(
                "  子窗口[{index}] {} 0x{:08X} ({}, {}) {}x{} 可见={}{tag}",
                class_of(*child),
                child.0 as isize as u32,
                child_rect.left,
                child_rect.top,
                child_rect.right - child_rect.left,
                child_rect.bottom - child_rect.top,
                child_visible
            ));
        }
    }

    lines
}

fn window_style(hwnd: HWND) -> u32 {
    unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 }
}

fn window_ex_style(hwnd: HWND) -> u32 {
    unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 }
}

fn window_dpi(hwnd: HWND) -> u32 {
    unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd) }.max(96)
}

/// 读取窗口类名的安全包装。
///
/// 底层是 `GetClassNameW`，对无效句柄只返回 0，不会有内存安全问题；
/// 但 `desktop::class_name` 声明成 `unsafe fn`（它属于 Win32 调用面），
/// 所以在这里收口一次，避免调用点到处散落 `unsafe` 块。
fn class_of(hwnd: HWND) -> String {
    // SAFETY: GetClassNameW 只读取系统信息，对失效句柄返回 0（空字符串）。
    unsafe { class_name(hwnd) }
}

/// 类名相等（忽略大小写）。
fn is_class(hwnd: HWND, class: &str) -> bool {
    class_of(hwnd).eq_ignore_ascii_case(class)
}

/// 找第一个类名匹配的直接子窗口。
fn child_of_class(parent: HWND, class: &str) -> Option<HWND> {
    // SAFETY: 只读枚举。
    unsafe { children_of(parent) }
        .into_iter()
        .find(|child| is_class(*child, class))
}

/// 两个句柄是否指向同一个窗口。
fn same(a: HWND, b: HWND) -> bool {
    a.0 == b.0
}

/// 枚举所有顶层窗口（顺序即 Z 序）。
unsafe fn top_level() -> Vec<HWND> {
    use windows::Win32::Foundation::LPARAM;
    use windows::Win32::UI::WindowsAndMessaging::EnumWindows;

    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        // SAFETY: lparam 是调用方传入的 Vec 指针，生命周期覆盖整个枚举过程。
        let list = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
        list.push(hwnd);
        windows::core::BOOL(1)
    }

    let mut list: Vec<HWND> = Vec::new();
    let _ = unsafe { EnumWindows(Some(callback), LPARAM(&mut list as *mut _ as isize)) };
    list
}

/// 窗口句柄转成可打印的形式（日志里用）。
#[allow(dead_code)]
fn hwnd_text(hwnd: HWND) -> String {
    format!("0x{:08X}", hwnd.0 as isize as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 催生参数组合按兼容性排序() {
        assert_eq!(SPAWN_ATTEMPTS[0], (0xD, 1), "24H2 上先试社区验证过的组合");
        assert_eq!(
            *SPAWN_ATTEMPTS.last().unwrap(),
            (0, 0),
            "最后才试最经典的写法"
        );
        // 全 0 的组合必须只出现一次，否则会重复催生多个 WorkerW。
        let zeros = SPAWN_ATTEMPTS
            .iter()
            .filter(|(w, l)| *w == 0 && *l == 0)
            .count();
        assert_eq!(zeros, 1);
    }

    #[test]
    fn 采样点应落在两种格子色之一() {
        let cell = 64;
        let a = (0x1B, 0x24, 0x30);
        let b = (0x24, 0x30, 0x40);
        // (0,0) 属于偶格 → A；向右一格 → B；向下一格 → B；右下 → A。
        assert_eq!(expected_cell_color(&(32, 32), cell, a, b), a);
        assert_eq!(expected_cell_color(&(96, 32), cell, a, b), b);
        assert_eq!(expected_cell_color(&(32, 96), cell, a, b), b);
        assert_eq!(expected_cell_color(&(96, 96), cell, a, b), a);
    }

    #[test]
    fn 负坐标也要能算出格子_多显示器在左屏() {
        let cell = 64;
        let a = (1, 2, 3);
        let b = (4, 5, 6);
        // -32 属于格子 -1（floor 除），不能算成 0。
        let left = expected_cell_color(&(-32, 32), cell, a, b);
        assert_eq!(left, b, "(-1,0) 是奇格 → B");
    }

    #[test]
    fn 颜色比较允许合成误差但不允许串色() {
        assert!(rgb_close((0x1B, 0x24, 0x30), (0x1C, 0x25, 0x31), 3));
        assert!(
            !rgb_close((0x1B, 0x24, 0x30), (0x24, 0x30, 0x40), 8),
            "两块格子色必须能区分"
        );
    }

    #[test]
    fn 命中测试只要求不挡住点击() {
        let host = HWND(1 as *mut _);
        let listview = HWND(2 as *mut _);
        assert!(hit_test_verdict(listview, host, "SysListView32"));
        assert!(
            !hit_test_verdict(host, host, "TestWallpaperHost"),
            "命中自己=挡住点击"
        );
        // 取不到命中窗口（无桌面图标等环境）不能误判失败。
        assert!(hit_test_verdict(HWND::default(), host, ""));
    }

    #[test]
    fn 只有桌面层类名参与像素判定() {
        for class in ["SysListView32", "SHELLDLL_DefView", "WorkerW", "Progman"] {
            assert!(is_desktop_layer_class(class), "{class} 属于桌面层");
        }
        for class in ["Chrome_WidgetWin_1", "CabinetWClass", ""] {
            assert!(!is_desktop_layer_class(class), "{class} 不是桌面层");
        }
    }

    #[test]
    fn 兜底策略可被识别() {
        assert!(MountStrategy::ProgmanBelowDefView.is_fallback());
        assert!(!MountStrategy::WorkerWUnderProgman.is_fallback());
        assert!(!MountStrategy::ClassicWorkerW.is_fallback());
    }
}
