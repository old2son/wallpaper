//! 托盘图标：界面关掉之后，程序靠它继续活着并接受操作。
//!
//! # 为什么托盘必须跑在自己的线程上
//!
//! 托盘图标的回调是**窗口消息**，必须有人在消息循环里取它。主线程被 eframe
//! 的事件循环占着，而且那是 winit 私有的循环，我们不能往里插东西；宿主线程
//! 也在跑自己的消息循环，且随时可能因为壁纸窗口被销毁而退出。所以托盘单独
//! 开一条线程，自建窗口、自跑循环，生命周期与界面、壁纸都解耦。
//!
//! ```text
//! tray-icon 线程                         主线程（eframe 界面）
//!   注册窗口类 + 建隐藏窗口
//!   Shell_NotifyIconW(NIM_ADD)  ← 图标进托盘
//!   GetMessageW 循环（阻塞）
//!        │ 右键菜单 → 回调 on_command(TrayCommand)
//!        ├──────────────────────────────► service.request_show() / request_quit()
//!        │ 菜单文案 ← 回调 state()         （service 内部再唤醒界面重绘）
//!   WM_CLOSE → NIM_DELETE → 退出循环
//! ```
//!
//! # 为什么用隐藏的顶层窗口，而不是 message-only 窗口
//!
//! message-only 窗口（`HWND_MESSAGE`）不出现在 `FindWindow` 的结果里，而
//! 第二个实例正是靠 `FindWindow` 找到这个窗口来"唤醒已有界面"的（单实例
//! 唤醒 IPC）。所以这里建一个**不带 `WS_VISIBLE` 的普通顶层弹出窗口**：
//! 用户看不见，但系统层面它是一级窗口，能被找到、能收托盘回调。
//!
//! # 图标从哪来
//!
//! 默认用调用方传入的程序封面（[`IconImage`]，见 [`super::app_icon`]）；
//! 传 `None` 时退回 [`icon_rgba`] 算出来的手绘图标。那条路是纯函数、可单测、
//! 不依赖任何外部文件，所以"封面读不出来"永远不会变成空白托盘格。
//! 系统需要的大小是 16/24/32 不等，统一按 32 生成再让外壳缩放。

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    GetLastError, ERROR_CLASS_ALREADY_EXISTS, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, GetDC, ReleaseDC, BITMAPINFO, BITMAPV5HEADER,
    BI_BITFIELDS, DIB_RGB_COLORS, HGDIOBJ,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
    DestroyWindow, DispatchMessageW, FindWindowW, GetCursorPos, GetMessageW, LoadIconW,
    PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow,
    ShowWindow, TrackPopupMenu, TranslateMessage, HICON, ICONINFO, IDI_APPLICATION, MF_GRAYED,
    MF_SEPARATOR, MF_STRING, MSG, SW_SHOW, TPM_LEFTBUTTON, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, WINDOW_EX_STYLE, WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONDBLCLK,
    WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW, WS_POPUP,
};

use super::app_icon::IconImage;

/// 托盘窗口的类名。跨进程唤醒时靠它找窗口，改名要同步改 `single_instance`。
const CLASS_NAME: &str = "TestWallpaperTrayWindow";

/// 托盘窗口的标题。`FindWindow` 同时用类名和标题匹配，降低撞车概率。
///
/// **必须和管理界面的标题区分开**：`FindWindowW(None, "动态视频壁纸")` 是按
/// 标题找窗口的（`test-wallpaper ui-close` 用它模拟点 ×），如果两个窗口同名，
/// 可能一关就关到了托盘窗口上，整个程序直接失去入口。
const WINDOW_TITLE: &str = "动态视频壁纸托盘";

/// 托盘图标回调消息。`WM_APP` 之后留给应用自用。
const WM_APP_TRAY: u32 = 0x8000 + 10;

/// 外部（第二个实例）请求"把界面显示出来"。
const WM_APP_TRAY_SHOW: u32 = 0x8000 + 11;

/// 外部请求"退出程序"。
///
/// 和菜单里的「退出程序」走同一个分支（[`TrayCommand::Quit`]），只是入口不同。
/// 存在的理由是**可验证性**：菜单要靠人点，脚本没法点；有了这条消息，
/// `test-wallpaper ui-quit` 就能把整条退出链路跑一遍。
const WM_APP_TRAY_QUIT: u32 = 0x8000 + 12;

/// 托盘菜单项的 ID。
const MENU_SHOW: usize = 1;
const MENU_PAUSE: usize = 2;
const MENU_STOP: usize = 3;
const MENU_QUIT: usize = 4;

/// 图标边长。按 32 画，让系统缩放到 16 / 24。
const ICON_SIZE: usize = 32;

/// 抗锯齿的超采样倍数：每个像素再切 4×4 个采样点。
const SUPERSAMPLE: usize = 4;

/// 等托盘线程报告"图标已添加"的上限。
const STARTUP_TIMEOUT: Duration = Duration::from_secs(3);

/// 托盘菜单里能触发的动作。
///
/// 只描述"用户想干什么"，不描述"怎么干"——具体操作由调用方（`main`）
/// 转成对壁纸服务的调用，平台层因此不需要认识任何业务类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    /// 显示（或唤到最前）管理界面。
    ShowUi,
    /// 暂停 / 继续播放。
    TogglePause,
    /// 停掉壁纸（图片或视频），桌面回到系统壁纸。
    StopVideo,
    /// 退出整个程序。
    Quit,
}

/// 打开菜单那一刻的状态快照，决定菜单文案与可用性。
///
/// 每次打开菜单都重新取一次，而不是缓存：壁纸可能刚被界面改过，
/// 缓存会显示过期文案（"暂停播放"点了却是恢复）。
#[derive(Debug, Clone, Default)]
pub struct TrayState {
    /// 是否有**视频**在播（没有时"暂停"置灰；图片壁纸也让它为 false）。
    pub has_video: bool,
    /// 是否已暂停。
    pub paused: bool,
    /// 菜单顶部那行灰色状态摘要。
    pub summary: String,
}

/// 读状态的回调。
type StateFn = Box<dyn Fn() -> TrayState + Send>;
/// 执行命令的回调。
type CommandFn = Box<dyn Fn(TrayCommand) + Send>;

thread_local! {
    /// 状态读取器。放在线程局部而不是 `GWLP_USERDATA`：窗口过程在托盘线程上跑，
    /// 线程局部的语义正好等于"这个窗口的东西"，也不用把闭包塞进 `isize` 槽位
    /// 再手工回收（漏一次就是悬垂指针）。
    static STATE_FN: RefCell<Option<StateFn>> = const { RefCell::new(None) };
    /// 命令执行器。
    static COMMAND_FN: RefCell<Option<CommandFn>> = const { RefCell::new(None) };
    /// 当前图标句柄（`TaskbarCreated` 重新添加时要复用同一个）。
    static ICON: Cell<isize> = const { Cell::new(0) };
    /// `TaskbarCreated` 这条广播消息的编号（由 `RegisterWindowMessageW` 返回）。
    static TASKBAR_CREATED: Cell<u32> = const { Cell::new(0) };
}

/// 托盘图标句柄，`Tray` 活着就代表图标在托盘里。
pub struct Tray {
    hwnd: isize,
    thread: Option<JoinHandle<()>>,
}

impl Tray {
    /// 启动托盘线程并等图标真的加上去。
    ///
    /// 返回 `Ok` 时图标已经在托盘里，`hwnd()` 可以直接拿去跨进程唤醒。
    ///
    /// `face` 是程序封面；传 `None` 会退回内置的手绘图标。图标像素由调用方
    /// 在启动时解码一次后传进来——托盘线程因此不需要碰 COM。
    pub fn start(state: StateFn, on_command: CommandFn, face: Option<IconImage>) -> Result<Self> {
        let (ready_tx, ready_rx) = mpsc::channel::<Result<isize>>();

        let thread = thread::Builder::new()
            .name("tray-icon".to_string())
            .spawn(move || {
                STATE_FN.with(|slot| *slot.borrow_mut() = Some(state));
                COMMAND_FN.with(|slot| *slot.borrow_mut() = Some(on_command));

                match create_tray_window(face.as_ref()) {
                    Ok(hwnd) => {
                        let _ = ready_tx.send(Ok(hwnd));
                        run_message_loop();
                        // 循环退出 = 窗口已销毁，图标已摘掉。
                        log::info!("托盘线程结束");
                    }
                    Err(err) => {
                        // 失败必须回报，否则主线程会一直等到超时，报出
                        // "创建托盘超时"这种掩盖真实原因的错。
                        let _ = ready_tx.send(Err(err));
                    }
                }

                // 线程退出前把闭包放掉：它们可能握着 Arc，留着会让服务不析构。
                STATE_FN.with(|slot| *slot.borrow_mut() = None);
                COMMAND_FN.with(|slot| *slot.borrow_mut() = None);
            })
            .context("创建托盘线程失败")?;

        let hwnd = match ready_rx.recv_timeout(STARTUP_TIMEOUT) {
            Ok(Ok(hwnd)) => hwnd,
            Ok(Err(err)) => return Err(err),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                bail!("托盘图标在 {} 秒内没有就绪", STARTUP_TIMEOUT.as_secs())
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                bail!("托盘线程在报告结果之前就退出了")
            }
        };

        log::info!("托盘图标已就绪（hwnd 0x{:08X}）", hwnd as u32);
        Ok(Self {
            hwnd,
            thread: Some(thread),
        })
    }

    /// 托盘窗口句柄。
    pub fn hwnd(&self) -> isize {
        self.hwnd
    }

    /// 托盘线程是否还在跑。
    pub fn is_running(&self) -> bool {
        self.thread
            .as_ref()
            .is_some_and(|handle| !handle.is_finished())
    }

    /// 摘掉图标并结束托盘线程，等它退干净。
    ///
    /// 可以在任意线程调用。传 `WM_CLOSE` 而不是直接 `DestroyWindow`，
    /// 是为了让"删图标 → 销毁窗口 → 退出循环"照固定顺序发生。
    pub fn shutdown(&mut self) {
        let Some(handle) = self.thread.take() else {
            return;
        };
        request_close(self.hwnd);
        if handle.join().is_err() {
            log::error!("托盘线程 panic 了");
        }
        log::info!("托盘已关闭");
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        // 忘了 shutdown 就丢弃时也要收干净：否则托盘里会留一个点了没反应的
        // 死图标，用户只能重启资源管理器。
        self.shutdown();
    }
}

/// 按类名找本机的托盘窗口（可跨进程）。
pub fn find() -> Option<isize> {
    let class = to_wide(CLASS_NAME);
    let title = to_wide(WINDOW_TITLE);
    // SAFETY: 两个宽字符串都活到调用结束；FindWindowW 只读，不投递消息。
    let hwnd = unsafe { FindWindowW(PCWSTR(class.as_ptr()), PCWSTR(title.as_ptr())) }.ok()?;
    (!hwnd.is_invalid()).then_some(hwnd.0 as isize)
}

/// 请求某个进程的托盘窗口把界面显示出来。
///
/// 这是"第二个实例启动时唤回已有界面"的实现基础，也是脚本化验证
/// 托盘唤回路径的入口（见 `test-wallpaper ui-show`）。
pub fn request_show(hwnd: isize) -> bool {
    post(hwnd, WM_APP_TRAY_SHOW)
}

/// 请求某个进程的托盘窗口退出整个程序。
///
/// 只用于验证与外部控制：正常使用时用户点菜单的「退出程序」。
pub fn request_quit(hwnd: isize) -> bool {
    post(hwnd, WM_APP_TRAY_QUIT)
}

/// 往托盘窗口投一条自定义消息。
fn post(hwnd: isize, message: u32) -> bool {
    let hwnd = HWND(hwnd as *mut c_void);
    if hwnd.is_invalid() {
        return false;
    }
    // SAFETY: PostMessageW 只往目标线程的队列里塞一条记录就返回，
    // 不进入目标线程，跨线程/跨进程调用都安全。
    unsafe { PostMessageW(Some(hwnd), message, WPARAM(0), LPARAM(0)).is_ok() }
}

// ---- 线程内实现 -------------------------------------------------------- //

/// 注册窗口类、建隐藏窗口、加托盘图标。
fn create_tray_window(face: Option<&IconImage>) -> Result<isize> {
    // SAFETY: 取本模块的 HINSTANCE，仅用于注册窗口类。
    let instance: HINSTANCE = unsafe { GetModuleHandleW(None) }
        .context("取模块句柄失败")?
        .into();

    let class_name = to_wide(CLASS_NAME);
    let title = to_wide(WINDOW_TITLE);

    let wnd_class = WNDCLASSW {
        lpfnWndProc: Some(tray_wnd_proc),
        hInstance: instance,
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };

    // SAFETY: wnd_class 里的指针指向本函数内活着的宽字符串；注册只是把
    // 类信息登记到系统，不保留对我们的引用。
    let atom = unsafe { RegisterClassW(&wnd_class) };
    if atom == 0 {
        // SAFETY: 紧跟失败的注册调用读取错误码。
        let err = unsafe { GetLastError() };
        // 已经注册过不算错误（例如测试里连开两个托盘），继续建窗口。
        if err != ERROR_CLASS_ALREADY_EXISTS {
            bail!("注册托盘窗口类失败（错误码 {err:?}）");
        }
        log::debug!("托盘窗口类已注册过，直接复用");
    }

    // 关键：**不带 WS_VISIBLE**。窗口存在但不可见，既不占屏幕也出现在
    // FindWindow 的结果里（message-only 窗口做不到后者）。
    // SAFETY: 类名已注册，参数要么是常量要么是有效句柄。
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )
    }
    .context("创建托盘窗口失败")?;

    // SAFETY: 从系统内置资源里取一个图标，永远存在；只作为"我们自己画图标
    // 失败"时的兜底，所以不销毁它（系统资源不需要也不允许 DestroyIcon）。
    let fallback = unsafe { LoadIconW(None, IDI_APPLICATION) }.ok();
    let icon = match create_icon(face) {
        Ok(icon) => icon,
        Err(err) => {
            log::warn!("生成托盘图标失败，改用系统默认图标：{err:#}");
            match fallback {
                Some(icon) => icon,
                None => {
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                    bail!("既画不出图标，也取不到系统默认图标");
                }
            }
        }
    };

    ICON.with(|slot| slot.set(icon.0 as isize));

    if let Err(err) = add_icon(hwnd, icon) {
        // 图标加不上等于这块功能完全不可用，不能"凑合继续跑"——那样用户关掉
        // 界面后会面对一个没有托盘、也找不到进程的壁纸。
        // SAFETY: 窗口刚创建，还没进消息循环，直接销毁是合法的。
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        return Err(err);
    }

    // SAFETY: 注册系统广播消息，返回一个 >= 0xC000 的编号。
    let taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    TASKBAR_CREATED.with(|slot| slot.set(taskbar_created));

    Ok(hwnd.0 as isize)
}

/// 把图标放进托盘。
fn add_icon(hwnd: HWND, icon: HICON) -> Result<()> {
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        // 鼠标悬停/点击时系统把消息发到 `uCallbackMessage`（lParam 是鼠标消息）。
        uCallbackMessage: WM_APP_TRAY,
        hIcon: icon,
        ..Default::default()
    };
    fill_tip(&mut data, "动态视频壁纸\n双击打开界面");

    // SAFETY: data 是完整的 NOTIFYICONDATAW，cbSize 与结构体大小一致。
    if !unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.as_bool() {
        bail!("向托盘添加图标失败（Shell_NotifyIconW 返回 FALSE）");
    }
    Ok(())
}

/// 从托盘摘掉图标。
fn remove_icon(hwnd: HWND) {
    let data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        ..Default::default()
    };
    // SAFETY: 只按 hWnd + uID 定位条目，其余字段不参与。
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &data);
    }
}

/// 填 `szTip`（定长宽字符数组，必须自己截断补 0）。
fn fill_tip(data: &mut NOTIFYICONDATAW, text: &str) {
    let wide: Vec<u16> = text.encode_utf16().take(data.szTip.len() - 1).collect();
    data.szTip[..wide.len()].copy_from_slice(&wide);
    data.szTip[wide.len()] = 0;
}

/// 托盘线程的消息循环。
fn run_message_loop() {
    let mut msg = MSG::default();
    loop {
        // SAFETY: msg 是本函数的局部变量，GetMessageW 写入它。检索全部消息
        // （hwnd 传 None），因为这个线程只有托盘窗口一个来源，但也可能收到
        // 线程消息（如 WM_QUIT）。
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        match ret.0 {
            // -1 = 出错。
            -1 => {
                log::error!("托盘消息循环出错，线程退出");
                break;
            }
            // 0 = WM_QUIT。
            0 => break,
            _ => {
                // SAFETY: msg 由 GetMessageW 填好，转交窗口过程处理。
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
    }
}

/// 托盘窗口的窗口过程。
///
/// # Safety
/// 由系统在托盘线程上调用；参数按 Win32 约定解释。
unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // TaskbarCreated：资源管理器重启后托盘会被清空，图标必须重新加回去。
    // 这条消息的编号是运行时注册出来的，只能动态比较。
    let taskbar_created = TASKBAR_CREATED.with(Cell::get);
    if taskbar_created != 0 && msg == taskbar_created {
        log::info!("资源管理器已重启，重新添加托盘图标");
        let icon = HICON(ICON.with(Cell::get) as *mut c_void);
        if add_icon(hwnd, icon).is_err() {
            log::error!("资源管理器重启后恢复托盘图标失败，托盘功能不可用");
        }
        return LRESULT(0);
    }

    match msg {
        WM_APP_TRAY => {
            // 老式回调：lParam 低字是鼠标消息。双击与单击都打开界面——
            // 单击立即响应比"必须双击"更符合预期。
            match lparam.0 as u32 {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => dispatch(TrayCommand::ShowUi),
                WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(hwnd),
                _ => {}
            }
            LRESULT(0)
        }
        WM_APP_TRAY_SHOW => {
            // 另一个进程（第二个实例）请求把界面显示出来。
            log::info!("收到外部请求：显示界面");
            dispatch(TrayCommand::ShowUi);
            LRESULT(0)
        }
        WM_APP_TRAY_QUIT => {
            log::info!("收到外部请求：退出程序");
            dispatch(TrayCommand::Quit);
            LRESULT(0)
        }
        WM_CLOSE => {
            // 我们自己（Tray::shutdown）发的。删图标 → 销毁窗口 → 消息循环收尾。
            remove_icon(hwnd);
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 弹出右键菜单并执行所选动作。
unsafe fn show_menu(hwnd: HWND) {
    let state = current_state();

    let Ok(menu) = CreatePopupMenu() else {
        log::error!("创建托盘菜单失败");
        return;
    };

    // 第一项是灰色状态摘要，只用来显示信息（MF_GRAYED = 置灰且不可点）。
    let summary = to_wide(&state.summary);
    let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(summary.as_ptr()));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

    let _ = AppendMenuW(menu, MF_STRING, MENU_SHOW, w!("打开界面"));

    // 没有视频时这两项置灰而不是隐藏：让用户看见"有这个动作，但现在用不上"，
    // 比菜单里突然少两项更好理解。
    let pause_flags = if state.has_video {
        MF_STRING
    } else {
        MF_STRING | MF_GRAYED
    };
    let pause_label = if state.paused {
        "继续播放"
    } else {
        "暂停播放"
    };
    let pause = to_wide(pause_label);
    let _ = AppendMenuW(menu, pause_flags, MENU_PAUSE, PCWSTR(pause.as_ptr()));
    let _ = AppendMenuW(menu, pause_flags, MENU_STOP, w!("停止壁纸"));

    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(menu, MF_STRING, MENU_QUIT, w!("退出程序"));

    let mut point = POINT::default();
    let _ = GetCursorPos(&mut point);

    // 不先抢前台的话，点菜单外面时菜单不会消失（TrackPopupMenu 的老规矩）。
    let _ = SetForegroundWindow(hwnd);

    // TPM_RETURNCMD：直接返回选中项的 ID，而不是发 WM_COMMAND。
    // 这样菜单逻辑全在本函数里闭环，不用在窗口过程里再分一套命令处理。
    let chosen = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_LEFTBUTTON | TPM_RIGHTBUTTON | TPM_NONOTIFY,
        point.x,
        point.y,
        Some(0),
        hwnd,
        None,
    )
    .0 as usize;

    let _ = DestroyMenu(menu);
    // 菜单关掉后补一条空消息，否则菜单可能"粘"在屏幕上。
    let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));

    match chosen {
        MENU_SHOW => dispatch(TrayCommand::ShowUi),
        MENU_PAUSE => dispatch(TrayCommand::TogglePause),
        MENU_STOP => dispatch(TrayCommand::StopVideo),
        MENU_QUIT => dispatch(TrayCommand::Quit),
        // 0 = 用户点了别处取消。
        _ => {}
    }
}

/// 读一次状态；读不到就给一个保守的默认值（菜单照样能用）。
fn current_state() -> TrayState {
    STATE_FN
        .with(|slot| slot.borrow().as_ref().map(|state| state()))
        .unwrap_or_default()
}

/// 把命令交给调用方。
fn dispatch(command: TrayCommand) {
    log::info!("托盘命令：{command:?}");
    COMMAND_FN.with(|slot| {
        if let Some(handler) = slot.borrow().as_ref() {
            handler(command);
        }
    });
}

/// 请托盘窗口关闭自己（任意线程可用）。
fn request_close(hwnd: isize) {
    let hwnd = HWND(hwnd as *mut c_void);
    if hwnd.is_invalid() {
        return;
    }
    // SAFETY: 与 request_show 同理，PostMessageW 不进入目标线程。
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
}

/// 强制把隐藏的窗口显示出来（兜底通道，正常走 `ViewportCommand::Visible`）。
///
/// 之所以留着它：如果将来 eframe 换了行为、隐藏窗口不再处理视口命令，
/// 这条纯 Win32 通道仍然能把窗口弄回屏幕上。
pub fn force_show_window(hwnd: isize) -> bool {
    let hwnd = HWND(hwnd as *mut c_void);
    if hwnd.is_invalid() {
        return false;
    }
    // SAFETY: ShowWindow 只改窗口的显示状态。
    unsafe { ShowWindow(hwnd, SW_SHOW).as_bool() }
}

// ---- 图标绘制 ---------------------------------------------------------- //

/// 生成图标像素（RGBA，逐行自上而下）。
///
/// 画法：深蓝圆角方块 + 白色播放三角。每个像素按 [`SUPERSAMPLE`]² 个子采样点
/// 算覆盖率，得到带抗锯齿的 alpha——直接用 1bit 掩码的话，32px 下的圆角会是
/// 明显的锯齿块。
pub fn icon_rgba() -> Vec<u8> {
    let mut pixels = vec![0u8; ICON_SIZE * ICON_SIZE * 4];
    let step = 1.0 / SUPERSAMPLE as f32;

    for y in 0..ICON_SIZE {
        for x in 0..ICON_SIZE {
            let mut inside = 0u32;
            let mut in_triangle = 0u32;

            for sy in 0..SUPERSAMPLE {
                for sx in 0..SUPERSAMPLE {
                    let px = x as f32 + (sx as f32 + 0.5) * step;
                    let py = y as f32 + (sy as f32 + 0.5) * step;
                    if !inside_rounded_square(px, py) {
                        continue;
                    }
                    inside += 1;
                    if inside_triangle(px, py) {
                        in_triangle += 1;
                    }
                }
            }

            let offset = (y * ICON_SIZE + x) * 4;
            if inside == 0 {
                continue; // 完全在外面：全 0（全透明）
            }

            let samples = (SUPERSAMPLE * SUPERSAMPLE) as f32;
            let coverage = inside as f32 / samples;
            let white = in_triangle as f32 / samples;

            // 背景做一点由上到下的渐变，纯色在深色任务栏上会显得很平。
            let t = y as f32 / ICON_SIZE as f32;
            let (mut r, mut g, mut b) = lerp_color((0x3B, 0x82, 0xF6), (0x1C, 0x4F, 0xC4), t);
            // 三角区域按覆盖率混成白色（边缘同样是渐变的，避免锯齿）。
            let w = white / coverage;
            r = blend(r, 0xFF, w);
            g = blend(g, 0xFF, w);
            b = blend(b, 0xFF, w);

            pixels[offset] = r;
            pixels[offset + 1] = g;
            pixels[offset + 2] = b;
            pixels[offset + 3] = (coverage * 255.0).round() as u8;
        }
    }

    pixels
}

/// 点到圆角方块内部？（方块铺满 32×32，圆角半径 7）
fn inside_rounded_square(x: f32, y: f32) -> bool {
    const RADIUS: f32 = 7.0;
    let size = ICON_SIZE as f32;
    // 把点夹到"内部矩形"上，再看它到夹取点的距离是否还在半径内：
    // 内部点距离为 0，四角变成圆心在 (r,r) 之类的圆弧判定。
    let cx = x.clamp(RADIUS, size - RADIUS);
    let cy = y.clamp(RADIUS, size - RADIUS);
    let (dx, dy) = (x - cx, y - cy);
    dx * dx + dy * dy <= RADIUS * RADIUS
}

/// 点在播放三角内部？（重心坐标同号判定）
fn inside_triangle(x: f32, y: f32) -> bool {
    const A: (f32, f32) = (12.0, 8.5);
    const B: (f32, f32) = (23.0, 16.0);
    const C: (f32, f32) = (12.0, 23.5);

    let side = |p: (f32, f32), q: (f32, f32)| (q.0 - p.0) * (y - p.1) - (q.1 - p.1) * (x - p.0);
    let d1 = side(A, B);
    let d2 = side(B, C);
    let d3 = side(C, A);
    let has_neg = d1 < 0.0 || d2 < 0.0 || d3 < 0.0;
    let has_pos = d1 > 0.0 || d2 > 0.0 || d3 > 0.0;
    !(has_neg && has_pos)
}

/// 两色线性插值。
fn lerp_color(from: (u8, u8, u8), to: (u8, u8, u8), t: f32) -> (u8, u8, u8) {
    let t = t.clamp(0.0, 1.0);
    (
        blend(from.0, to.0, t),
        blend(from.1, to.1, t),
        blend(from.2, to.2, t),
    )
}

/// 单通道插值。
fn blend(from: u8, to: u8, t: f32) -> u8 {
    (from as f32 + (to as f32 - from as f32) * t.clamp(0.0, 1.0)).round() as u8
}

/// 把 RGBA 像素做成 HICON。
///
/// `face` 是程序封面（见 [`super::app_icon`]）。给 `None` 时用内置的
/// 手绘图标——那条路是纯函数，任何情况下都能出图，所以永远有兜底。
fn create_icon(face: Option<&IconImage>) -> Result<HICON> {
    // 封面按 32 重新采样：托盘只认小尺寸，直接把 128 塞进去系统也会缩，
    // 但自己缩能顺带把圆角重新磨一遍，边缘更干净。
    let rgba = match face {
        Some(face) => face.resample(ICON_SIZE as u32).pixels,
        None => icon_rgba(),
    };
    let size = ICON_SIZE as i32;

    // 转成 BGRA（DIB 的字节序），alpha 原样保留。
    let mut bgra = Vec::with_capacity(rgba.len());
    for pixel in rgba.chunks_exact(4) {
        bgra.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
    }

    // 用 V5 头声明 alpha 通道。只用 BITMAPINFOHEADER 的话 GDI 会忽略第 4 个
    // 字节，圆角会变成黑块——这正是"图标边缘脏"的常见原因。
    let header = BITMAPV5HEADER {
        bV5Size: size_of::<BITMAPV5HEADER>() as u32,
        bV5Width: size,
        // 负高度 = 自上而下存储，和我们生成的顺序一致，省一次翻转。
        bV5Height: -size,
        bV5Planes: 1,
        bV5BitCount: 32,
        bV5Compression: BI_BITFIELDS,
        bV5RedMask: 0x00FF_0000,
        bV5GreenMask: 0x0000_FF00,
        bV5BlueMask: 0x0000_00FF,
        bV5AlphaMask: 0xFF00_0000,
        ..Default::default()
    };

    let mut bits: *mut c_void = std::ptr::null_mut();
    // SAFETY: 传 None 让 GDI 自己挑一个兼容 DC；header 是合法且已初始化的
    // 结构体，bits 用来接收像素缓冲地址。
    let screen_dc = unsafe { GetDC(None) };
    let color = unsafe {
        CreateDIBSection(
            Some(screen_dc),
            &header as *const BITMAPV5HEADER as *const BITMAPINFO,
            DIB_RGB_COLORS,
            &mut bits,
            None,
            0,
        )
    }
    .context("创建图标位图失败")?;
    // SAFETY: screen_dc 由 GetDC 取得，必须配对释放。
    unsafe {
        let _ = ReleaseDC(None, screen_dc);
    }

    if bits.is_null() {
        // SAFETY: color 刚创建成功，必须释放。
        unsafe {
            let _ = DeleteObject(HGDIOBJ(color.0));
        }
        bail!("图标位图没有可写缓冲区");
    }
    // SAFETY: CreateDIBSection 保证 bits 指向 size*size*4 字节的可写内存。
    unsafe {
        std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits as *mut u8, bgra.len());
    }

    // 32bpp + alpha 的图标不需要掩码做透明，但 ICONINFO 必须有掩码位图。
    // 全 0 = "不遮住任何像素"。
    let mask_stride = ICON_SIZE.div_ceil(32) * 4;
    let mask_bits = vec![0u8; mask_stride * ICON_SIZE];
    // SAFETY: 掩码位图的数据缓冲活到 CreateBitmap 返回。
    let mask = unsafe { CreateBitmap(size, size, 1, 1, Some(mask_bits.as_ptr() as *const c_void)) };

    let info = ICONINFO {
        fIcon: true.into(),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask,
        hbmColor: color,
    };

    // SAFETY: info 引用的两张位图都有效；CreateIconIndirect 会复制像素，
    // 返回后我们才能释放它们。
    let icon = unsafe { CreateIconIndirect(&info) }.context("合成图标失败");

    // SAFETY: 两张位图已不再被引用（图标持有的是副本），成对释放。
    unsafe {
        let _ = DeleteObject(HGDIOBJ(color.0));
        let _ = DeleteObject(HGDIOBJ(mask.0));
    }

    let icon = icon?;
    if icon.is_invalid() {
        bail!("合成出来的图标句柄无效");
    }
    Ok(icon)
}

/// 转成带结尾 NUL 的 UTF-16。
fn to_wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 取某个像素的 RGBA。
    fn pixel(pixels: &[u8], x: usize, y: usize) -> (u8, u8, u8, u8) {
        let offset = (y * ICON_SIZE + x) * 4;
        (
            pixels[offset],
            pixels[offset + 1],
            pixels[offset + 2],
            pixels[offset + 3],
        )
    }

    #[test]
    fn 图标尺寸与通道数正确() {
        assert_eq!(icon_rgba().len(), ICON_SIZE * ICON_SIZE * 4);
    }

    #[test]
    fn 四角透明中间不透明() {
        let pixels = icon_rgba();
        // 圆角方块的角必须完全透明，否则托盘上会看到一个方块而不是圆角。
        for (x, y) in [(0, 0), (ICON_SIZE - 1, 0), (0, ICON_SIZE - 1)] {
            assert_eq!(pixel(&pixels, x, y).3, 0, "角 ({x},{y}) 应该全透明");
        }
        // 圆角半径 7，圆心在 (7,7)：(1,1) 到圆心约 8.49 > 7，在圆角之外。
        // 注意别拿 (3,3) 当"外沿"——它到圆心只有 5.66，本来就在圆角内。
        assert_eq!(pixel(&pixels, 1, 1).3, 0, "圆角外沿应该全透明");
        assert_eq!(pixel(&pixels, 3, 3).3, 255, "圆角内侧应该不透明");
        // 正中间落在白色三角里。
        let center = pixel(&pixels, ICON_SIZE / 2, ICON_SIZE / 2);
        assert_eq!(center.3, 255, "中心必须不透明");
        assert!(
            center.0 > 240 && center.1 > 240 && center.2 > 240,
            "中心应是白色三角：{center:?}"
        );
    }

    #[test]
    fn 左上角内侧是蓝色而不是白色() {
        // 三角从 x=12 开始，所以 (6, 16) 一定在蓝色背景上。
        let pixels = icon_rgba();
        let bg = pixel(&pixels, 6, 16);
        assert_eq!(bg.3, 255);
        assert!(bg.2 > bg.0, "背景应偏蓝（B > R）：{bg:?}");
        assert!(bg.2 > 120, "背景不能是黑的：{bg:?}");
    }

    #[test]
    fn 顶点附近有抗锯齿过渡() {
        let pixels = icon_rgba();
        // 顶边中央一定不透明；顶行角上透明。中间存在半透明像素说明
        // 覆盖率起了作用（否则只有 0 和 255 两种值）。
        let mut partial = 0;
        for y in 0..ICON_SIZE {
            for x in 0..ICON_SIZE {
                let alpha = pixel(&pixels, x, y).3;
                if alpha > 0 && alpha < 255 {
                    partial += 1;
                }
            }
        }
        assert!(
            partial > 20,
            "边缘应有明显的一圈半透明像素，实际 {partial} 个"
        );
    }

    #[test]
    fn 渐变让上下两端颜色不同() {
        let pixels = icon_rgba();
        let top = pixel(&pixels, 6, 3);
        let bottom = pixel(&pixels, 6, ICON_SIZE - 4);
        assert!(top.2 > bottom.2, "上端应比下端亮：{top:?} vs {bottom:?}");
    }

    #[test]
    fn 托盘命令互不相等() {
        // 菜单 ID 撞号会让"点暂停"变成"退出"这种灾难，用测试钉死。
        let ids = [MENU_SHOW, MENU_PAUSE, MENU_STOP, MENU_QUIT];
        for (index, left) in ids.iter().enumerate() {
            for right in &ids[index + 1..] {
                assert_ne!(left, right, "菜单 ID 撞号");
            }
        }
    }

    #[test]
    fn 默认状态是没有视频且未暂停() {
        // 状态读不到时菜单要保守：不能显示"暂停播放"却去调一个不存在的播放器。
        let state = TrayState::default();
        assert!(!state.has_video);
        assert!(!state.paused);
    }
}
