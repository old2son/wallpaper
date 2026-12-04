//! 轮播过渡层：黑场淡出 → 换图 → 淡入。
//!
//! # 为什么是顶层窗口，而不是挂进桌面层
//!
//! 桌面层（`WorkerW` 里的子窗口）**只合成 DXGI swapchain 的内容**：分层窗口、
//! `UpdateLayeredWindow`、普通 GDI 全都"窗口 DC 采样正确、屏幕上什么都没有"
//! （见 [`super::mount`] 的实测结论）。所以过渡层不能挂进去。
//!
//! 退一步用**顶层分层窗口**：`WS_EX_LAYERED` + `SetLayeredWindowAttributes`
//! 的整窗 alpha 由 DWM 合成，这是最经典、最稳的一条路。位置用 `SetWindowPos`
//! 插到 `Progman` **正上方**——于是它盖住的恰好是桌面（壁纸 + 图标），
//! 任务栏和所有普通窗口都在它之上，不会被打扰。
//!
//! 代价说清楚：过渡的那不到一秒里，桌面图标会跟着一起暗下去再亮回来。
//! 系统自己的幻灯片过渡是在壁纸层内部做的，图标不受影响；我们做不到那一层，
//! 只能整块遮。
//!
//! # 为什么整窗 alpha 而不是逐像素
//!
//! 逐像素 alpha（`UpdateLayeredWindow`）每帧要重新上传一整张 1920×1080×4 的
//! 位图，60fps 下就是 500MB/s 的无谓拷贝。黑场只需要"整块变暗多少"，
//! 一个 `SetLayeredWindowAttributes` 就够，改一次属性即可，零拷贝。
//!
//! # 生命周期
//!
//! 窗口必须在创建它的线程处理消息，所以这里起一个短命线程，跑完就退：
//!
//! ```text
//! 轮播线程                         过渡线程
//!   │ cover(200ms) ───────────────► 建窗口 → 插到 Progman 之上
//!   │ ◄───────────── 已全黑 ───────  淡出到 255
//!   │ 换壁纸（可能 0.3~2 秒）
//!   │ reveal() ───────────────────► 淡入到 0 → 销毁窗口 → 退出
//!   │ ◄───────────── 已收尾 ───────
//! ```
//!
//! `FadeCover` 的 `Drop` 一定会发淡出信号：调用方 panic 或提前 return 时，
//! 桌面绝不能停在"全黑"这个状态上。

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, UpdateWindow, HBRUSH, HGDIOBJ,
    PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW, GetClientRect,
    PeekMessageW, RegisterClassW, SetLayeredWindowAttributes, SetWindowPos, TranslateMessage,
    LWA_ALPHA, MSG, PM_REMOVE, SWP_NOACTIVATE, SWP_SHOWWINDOW, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_ERASEBKGND, WM_PAINT, WNDCLASSW,
};

use super::window::primary_monitor_rect;

/// 一帧的间隔。60fps 对一次不到一秒的渐变足够，也不至于把 CPU 拉起来。
const FRAME: Duration = Duration::from_millis(16);

/// 等"已全黑"的上限。
///
/// 建窗口 + 一帧淡出，正常是毫秒级。超时说明线程卡住了，这时**必须**放弃
/// 过渡直接换图，不能让用户盯着一个黑屏等。
const COVER_TIMEOUT_PAD: Duration = Duration::from_millis(800);

/// 等"换图完成"的上限。
///
/// 换图最坏也就几秒（视频还要停旧播放器）。真超过 30 秒说明调用方出了别的问题，
/// 这时宁可提前淡入——桌面黑着比"过渡不完整"糟糕得多。
const REVEAL_TIMEOUT: Duration = Duration::from_secs(30);

/// 窗口类名。和宿主窗口分开注册：两者的窗口过程、背景处理完全不同。
const CLASS_NAME: &str = "TestWallpaperFade";

/// 过渡期间的遮罩。
///
/// 拿到这个对象时桌面**已经全黑**，此时换壁纸不会被人看到；
/// 丢弃它（或调用 [`Self::reveal`]）就淡入回去并销毁窗口。
pub struct FadeCover {
    reveal: Option<Sender<()>>,
    done: Receiver<()>,
    thread: Option<JoinHandle<()>>,
}

impl FadeCover {
    /// 让遮罩淡出（回到透明）并等窗口销毁。
    ///
    /// 拿不到返回值：淡入失败的最坏结果是遮罩多留一会儿，而它有自己的
    /// 30 秒兜底，不该把"换图成功"这件事变成一个错误。
    pub fn reveal(mut self) {
        self.finish();
    }

    /// 淡入 + 等线程收尾。`reveal` 和 `Drop` 共用一份实现。
    fn finish(&mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };

        // 先通知，再等。顺序反了会白等一个超时。
        if let Some(reveal) = self.reveal.take() {
            let _ = reveal.send(());
        }

        // 等到窗口真的销毁了再 join：join 一个刚刚 set 完 done 就 return 的
        // 线程是立刻返回的，所以这里不会多花时间。
        match self.done.recv_timeout(Duration::from_secs(5)) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                let _ = thread.join();
            }
            Err(RecvTimeoutError::Timeout) => {
                // 线程卡在消息循环里了。不能 join（会把轮播线程一起拖死），
                // 只能放手：它自己的超时兜底会收尾，窗口也会随进程退出而消失。
                log::warn!("过渡层没有在 5 秒内收尾，交给它自己淡出");
            }
        }
    }
}

impl Drop for FadeCover {
    fn drop(&mut self) {
        // 最后一道保险：无论如何都不能把桌面留在全黑状态。
        self.finish();
    }
}

/// 开始一次过渡：起遮罩、淡出到全黑，然后返回。
///
/// 返回 `Ok` 时桌面是全黑的，调用方**必须**在换完图之后丢弃这个对象
/// （`Drop` 会自动淡入），否则要等 30 秒的兜底。
///
/// `half` 是单侧时长。遮罩总是盖在**主显示器**上（多显示器是已知待办）。
pub fn cover(half: Duration) -> Result<FadeCover> {
    let (reveal_tx, reveal_rx) = mpsc::channel::<()>();
    let (covered_tx, covered_rx) = mpsc::channel::<Result<(), String>>();
    let (done_tx, done_rx) = mpsc::channel::<()>();

    let thread = thread::Builder::new()
        .name("wallpaper-fade".to_string())
        .spawn(move || run(half, covered_tx, reveal_rx, done_tx))
        .context("创建过渡线程失败")?;

    match covered_rx.recv_timeout(half + COVER_TIMEOUT_PAD) {
        Ok(Ok(())) => Ok(FadeCover {
            reveal: Some(reveal_tx),
            done: done_rx,
            thread: Some(thread),
        }),
        // 建窗口失败：线程已经退出，这里只把原因带出去。
        Ok(Err(message)) => {
            let _ = thread.join();
            bail!("{message}")
        }
        Err(RecvTimeoutError::Timeout) => {
            // 线程还活着（可能卡在建窗口），但已经超出预算。
            // 不能 join，直接放手，让调用方走"不淡入淡出、直接换图"。
            bail!(
                "过渡层在 {} 毫秒内没有准备好",
                (half + COVER_TIMEOUT_PAD).as_millis()
            )
        }
        Err(RecvTimeoutError::Disconnected) => bail!("过渡线程在报告状态之前就退出了"),
    }
}

/// 过渡线程的主流程。
///
/// 所有失败路径都必须把窗口销毁掉再返回，否则桌面会留一块黑。
fn run(
    half: Duration,
    covered: Sender<Result<(), String>>,
    reveal: Receiver<()>,
    done: Sender<()>,
) {
    let hwnd = match create_overlay() {
        Ok(hwnd) => hwnd,
        Err(err) => {
            // 建不起来就明确告诉调用方，让它跳过过渡直接换图。
            let _ = covered.send(Err(format!("{err:#}")));
            return;
        }
    };

    // 从全透明淡到全黑。这段期间桌面看起来"慢慢暗下去"，还没有换图。
    animate(hwnd, 0, 255, half);
    if covered.send(Ok(())).is_err() {
        // 调用方不要这个遮罩了（超时放弃）。立刻还原，别把桌面留在黑着。
        animate(hwnd, 255, 0, half);
        destroy(hwnd);
        let _ = done.send(());
        return;
    }

    // 等换图完成。等待期间必须持续抽消息，否则窗口会被判定为无响应，
    // 遮罩可能被系统直接"幽灵化"（变白）。
    wait_for_reveal(&reveal);

    // 淡回透明，然后销毁。
    animate(hwnd, 255, 0, half);
    destroy(hwnd);
    let _ = done.send(());
}

/// 等淡入信号，期间保持消息循环转动。
fn wait_for_reveal(reveal: &Receiver<()>) {
    let deadline = Instant::now() + REVEAL_TIMEOUT;
    loop {
        pump();
        match reveal.recv_timeout(FRAME) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {
                if Instant::now() >= deadline {
                    log::warn!("等换图等太久（超过 {REVEAL_TIMEOUT:?}），提前淡入");
                    return;
                }
            }
        }
    }
}

/// 把整窗 alpha 从 `from` 线性推到 `to`。
///
/// 用"开始时刻 + 经过时间"算当前值，而不是每帧累加：累加会因为
/// `sleep` 的误差越滚越偏，最后淡入淡出的时长和设置里写的对不上。
fn animate(hwnd: HWND, from: u8, to: u8, duration: Duration) {
    let start = Instant::now();
    let span = duration.as_secs_f32().max(0.001);

    loop {
        pump();
        let progress = (start.elapsed().as_secs_f32() / span).clamp(0.0, 1.0);
        let value = from as f32 + (to as f32 - from as f32) * progress;
        set_alpha(hwnd, value.round() as u8);
        if progress >= 1.0 {
            break;
        }
        thread::sleep(FRAME);
    }
}

/// 设置整窗 alpha。0 全透明，255 全不透明。
///
/// 失败只记日志：一次设置失败下一帧还会再设，不影响最终结果。
fn set_alpha(hwnd: HWND, alpha: u8) {
    // SAFETY: hwnd 是本进程刚创建的窗口，且带 WS_EX_LAYERED。
    if unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, LWA_ALPHA) }.is_err() {
        log::debug!("设置过渡层 alpha 失败（{alpha}）");
    }
}

/// 抽空线程消息队列。
///
/// 必须持续调用：分层窗口如果长时间不处理消息，系统会认为它无响应，
/// 遮罩可能变成一块白板——比不做过渡还难看。
fn pump() {
    let mut msg = MSG::default();
    // SAFETY: 只在本线程调用；PeekMessageW 返回 BOOL，非零表示取到一条消息。
    while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
        // SAFETY: 消息来自本线程队列，Translate/Dispatch 是标准配对。
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// 建窗口、填黑、插到 Progman 正上方。
fn create_overlay() -> Result<HWND> {
    ensure_class_registered()?;

    let (x, y, width, height) = primary_monitor_rect()?;

    // WS_EX_LAYERED：整窗 alpha 的前提。
    // WS_EX_TRANSPARENT：点击穿透——过渡那半秒里点桌面图标仍然有效。
    // WS_EX_NOACTIVATE：绝不抢焦点。
    // WS_EX_TOOLWINDOW：不进 Alt-Tab、不进任务栏。
    const WS_EX_LAYERED_BITS: u32 = 0x0008_0000;
    const WS_EX_TRANSPARENT_BITS: u32 = 0x0000_0020;
    const WS_EX_NOACTIVATE_BITS: u32 = 0x0800_0000;
    const WS_EX_TOOLWINDOW_BITS: u32 = 0x0000_0080;
    const WS_POPUP_BITS: u32 = 0x8000_0000;

    // SAFETY: 取当前模块句柄，不需要释放。
    let instance = unsafe { GetModuleHandleW(None) }.context("拿不到模块句柄")?;

    // SAFETY: 类名已注册；父窗口为 None 表示顶层窗口；尺寸来自主显示器。
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(
                WS_EX_LAYERED_BITS
                    | WS_EX_TRANSPARENT_BITS
                    | WS_EX_NOACTIVATE_BITS
                    | WS_EX_TOOLWINDOW_BITS,
            ),
            w!("TestWallpaperFade"),
            w!("轮播过渡层"),
            WINDOW_STYLE(WS_POPUP_BITS),
            x,
            y,
            width,
            height,
            None,
            None,
            Some(HINSTANCE(instance.0)),
            None,
        )
    }
    .context("创建过渡窗口失败")?;

    // 先设 alpha 0 再显示：否则窗口会先以不透明黑闪一帧。
    set_alpha(hwnd, 0);

    // 插到 Progman 正上方 = 只盖住桌面（壁纸 + 图标），其它窗口都在我们之上。
    //
    // 拿不到 Progman 说明 Explorer 不正常，这时不做过渡：
    // 没有可靠的插入点，随便放会把别人的窗口盖黑。
    // SAFETY: 只按类名查窗口。
    let progman = unsafe { FindWindowW(w!("Progman"), None) }
        .map_err(|err| anyhow::anyhow!("找不到 Progman 窗口（Explorer 是否在运行？）：{err}"))?;

    // SAFETY: hwnd 是本进程刚创建的窗口；坐标和尺寸来自主显示器。
    unsafe {
        SetWindowPos(
            hwnd,
            Some(progman),
            x,
            y,
            width,
            height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        )
    }
    .context("把过渡窗口插到桌面之上失败")?;

    // 这条日志是排查"过渡看不见"的第一手证据：如果屏幕没变暗，
    // 先看这里有没有打出来、尺寸对不对。
    log::info!(
        "过渡层已就位 hwnd=0x{:08X} {}x{}（插入到 Progman 0x{:08X} 之上）",
        hwnd.0 as isize as u32,
        width,
        height,
        progman.0 as isize as u32
    );

    // 强制立刻画一次：分层窗口的内容最初是未定义的，不刷一次可能拿不到
    // 黑色表面，表现为"alpha 拉到 255 了但屏幕没变"。
    //
    // 不需要额外的 InvalidateRect：窗口刚 SHOW 时整个客户区本来就是无效的。
    // SAFETY: hwnd 有效，重绘在本线程同步完成。
    unsafe {
        let _ = UpdateWindow(hwnd);
    }

    Ok(hwnd)
}

/// 销毁窗口。失败只记日志——`Drop` 路径里也没法做更多了。
fn destroy(hwnd: HWND) {
    // SAFETY: hwnd 是本线程创建且仍然有效的窗口。
    if unsafe { DestroyWindow(hwnd) }.is_err() {
        log::warn!("销毁过渡窗口失败：{}", std::io::Error::last_os_error());
    }
}

/// 注册窗口类（进程内只需一次）。
fn ensure_class_registered() -> Result<()> {
    use std::sync::OnceLock;

    static REGISTERED: OnceLock<Result<(), String>> = OnceLock::new();

    match REGISTERED.get_or_init(|| unsafe { register_class() }) {
        Ok(()) => Ok(()),
        Err(message) => bail!("注册过渡窗口类失败：{message}"),
    }
}

/// # Safety
///
/// 只应在进程内第一次创建过渡窗口时调用一次（由 `ensure_class_registered` 保证）。
unsafe fn register_class() -> Result<(), String> {
    // SAFETY: GetModuleHandleW(None) 取当前可执行模块句柄，不需要释放。
    let instance = unsafe { GetModuleHandleW(None) }.map_err(|err| err.message())?;

    let class = WNDCLASSW {
        // 背景刷留空，改由 WM_PAINT 自己刷黑：这样"刷成什么颜色"只有一处定义，
        // 不用同时维护类背景刷和绘制代码两份。
        style: Default::default(),
        lpfnWndProc: Some(wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: HINSTANCE(instance.0),
        hIcon: Default::default(),
        hCursor: Default::default(),
        hbrBackground: HBRUSH::default(),
        lpszMenuName: PCWSTR::null(),
        lpszClassName: w!("TestWallpaperFade"),
    };

    // SAFETY: class 是合法栈结构，类名是静态宽字符串。
    let atom = unsafe { RegisterClassW(&class) };
    if atom == 0 {
        return Err(format!(
            "RegisterClassW 返回 0：{}",
            std::io::Error::last_os_error()
        ));
    }

    log::debug!("过渡窗口类 {CLASS_NAME} 已注册，atom={atom}");
    Ok(())
}

/// 过渡窗口的窗口过程。
///
/// 只做一件事：把客户区刷成纯黑。别的全部交给 `DefWindowProcW`。
unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        // 返回非 0 表示"背景已处理"，阻止系统再刷一遍。
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            // SAFETY: BeginPaint/EndPaint 成对，中间用本函数栈上的 rect 填充。
            unsafe {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                let mut rect = RECT::default();
                let _ = GetClientRect(hwnd, &mut rect);
                let brush = CreateSolidBrush(COLORREF(0));
                FillRect(hdc, &rect, brush);
                let _ = DeleteObject(HGDIOBJ(brush.0));
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        // SAFETY: 其余消息交回系统默认处理。
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
