//! 进程级壁纸服务：界面只是它的一个客户端。
//!
//! # 为什么要把管理器从界面里搬出来
//!
//! 之前 `WallpaperManager` 是 `WallpaperApp` 的字段，界面一关就跟着 `Drop`，
//! `Drop` 里会关掉宿主窗口——于是"关界面壁纸继续播"根本不可能实现。
//!
//! 现在管理器归这个 `Service` 所有，`Service` 用 `Arc` 在「界面」「托盘线程」
//! 「主线程」之间共享。三方的生命周期互不包含：
//!
//! ```text
//!                 ┌──────────────┐
//!     主线程 ─────┤              │
//!     界面   ─────┤ Arc<Service> ├── Mutex<WallpaperManager> ── 宿主线程（壁纸窗口 + mpv）
//!     托盘线程 ───┤              │
//!                 └──────────────┘
//! ```
//!
//! # 为什么这里不放 `egui::Context`
//!
//! 分层约定是 `ui -> wallpaper -> platform`，业务层不认识界面框架。托盘要
//! "把界面叫醒"这件事，用回调表达就够了：[`Service::set_waker`] 收一个普通
//! 闭包，界面自己把 `ctx.request_repaint()` 塞进去。
//!
//! # 两个标志位为什么用原子量
//!
//! 「请显示界面」「请退出」是跨线程的**一次性请求**，不需要携带数据，
//! 谁先写谁生效，读方取走即消费。用 `Mutex` 也能做，但值不值得为两个 bool
//! 去抢一把锁——托盘线程可能正在等管理器那把锁，再套一层只会增加死锁面。
//!
//! # 为什么要多一份 [`ViewState`] 快照
//!
//! 设置一次壁纸不是瞬间的事：发 `0x052C` 催生壁纸层要轮询、起 mpv 要等 IPC
//! 管道、关宿主线程要等播放器优雅退出并重绘桌面，实测 0.3~2 秒。这些动作
//! 全在 [`Service::manager`] 的锁里跑，界面如果每帧还去要那把锁，就会**整整
//! 卡住两秒**——正是用户最需要看到"有反应"的时候。
//!
//! 所以把"界面每帧要读的东西"抽成一份极小的快照，用单独的锁保护：
//!
//! - 空闲时界面每帧 [`Service::refresh_view`] 一次，顺手把快照刷新；
//! - 慢动作跑在后台线程里，结束时顺手把快照刷新；
//! - 界面渲染期间只读快照，**永远不等管理器那把锁**。

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::bail;

use crate::storage::{config, Config};

use super::manager::WallpaperManager;
use super::model::{display_name, PlaybackState, WallpaperFit, WallpaperKind, WallpaperStatus};
use super::slideshow::{Slideshow, SlideshowRunner};

/// 启动时恢复上次壁纸的结论，转述给界面显示。
///
/// 恢复动作发生在界面创建之前（界面可能一直不出现——用户直接关到托盘），
/// 所以结论要单独带出来，等界面第一帧再显示。
#[derive(Debug, Default)]
pub struct StartupReport {
    /// 状态卡片的初始状态。
    pub status: WallpaperStatus,
    /// 成功提示（例如"已恢复上次的视频壁纸"）。
    pub message: Option<String>,
    /// 失败提示（例如"上次的壁纸文件已不存在"）。
    pub error: Option<String>,
}

/// 唤醒界面用的回调。由界面安装，托盘线程/主线程调用。
type Waker = Box<dyn Fn() + Send + Sync>;

/// 界面每帧要读的状态快照。
///
/// 字段只放"渲染要用"的东西，不放任何句柄：快照要能被随意克隆、随意丢弃，
/// 不能因为它多活了一帧就把锁或者窗口的生命周期拖长。
#[derive(Debug, Clone, Default)]
pub struct ViewState {
    /// 当前生效的壁纸类型（`None` = 没有壁纸）。
    pub active_kind: Option<WallpaperKind>,
    /// 视频的播放状态。
    pub playback: PlaybackState,
    /// 是否有视频壁纸的宿主窗口在跑。
    pub has_host: bool,
    /// 视频是否处于暂停。
    pub paused: bool,
    /// 生效中的静态图。
    pub image: Option<PathBuf>,
    /// 生效中的视频。
    pub video: Option<PathBuf>,
    /// 静态图的契合度。
    pub image_fit: WallpaperFit,
    /// 音量（0–100）。
    pub volume: u8,
    /// 是否静音。
    pub muted: bool,
    /// 壁纸库目录。
    pub library_folders: Vec<PathBuf>,
    /// 扫描是否包含子文件夹。
    pub scan_recursive: bool,
    /// 收藏列表。
    pub favorites: Vec<PathBuf>,
    /// 轮播设置。
    ///
    /// 故意放进快照而不是让轮播线程去读配置：轮播每 300ms 看一次设置，
    /// 走管理器锁会在慢动作期间被卡住，而这条路径本来可以完全不碰那把锁。
    pub slideshow: Slideshow,
}

impl ViewState {
    /// 从管理器拍一张快照。调用方必须已经持有管理器锁。
    fn capture(manager: &WallpaperManager) -> Self {
        let config = manager.config();
        Self {
            active_kind: manager.active_kind(),
            playback: manager.playback(),
            has_host: manager.has_host(),
            paused: manager.is_paused(),
            image: manager.image().map(Path::to_path_buf),
            video: manager.video().map(Path::to_path_buf),
            image_fit: config.image_fit,
            volume: config.volume,
            muted: config.muted,
            library_folders: manager.library_folders(),
            scan_recursive: manager.scan_recursive(),
            favorites: manager.favorites(),
            slideshow: config.slideshow.clone(),
        }
    }
}

/// 正在后台做的一件慢事，界面拿它来画 loading。
#[derive(Debug, Clone)]
pub struct Busy {
    /// 动作名，例如"正在设置壁纸"。
    pub label: String,
    /// 细节，通常是被操作的文件名。
    pub detail: Option<String>,
}

/// 后台慢动作的结论，由界面取走后翻译成提示条。
#[derive(Debug)]
pub enum TaskResult {
    /// 设置壁纸的结果：成功时带回按哪一类处理的（图片 / 视频）。
    Applied(Result<WallpaperKind, String>),
    /// 停止视频壁纸的结果。
    Stopped(Result<(), String>),
}

/// 进程级壁纸服务。
pub struct Service {
    manager: Mutex<WallpaperManager>,
    /// 界面用的状态快照。加锁时间只在"拷贝几十个字段"，不会撞上慢动作。
    view: Mutex<ViewState>,
    /// 当前后台慢动作。`Some` 期间界面必须只读快照。
    busy: Mutex<Option<Busy>>,
    /// 后台慢动作的结论，等界面取走。
    task_result: Mutex<Option<TaskResult>>,
    /// 配置文件路径，仅用于在界面上展示。
    config_path: Option<PathBuf>,
    /// 请求显示界面（托盘"打开界面"、第二个实例启动）。
    show_requested: AtomicBool,
    /// 请求退出整个程序。
    quit_requested: AtomicBool,
    /// 唤醒界面的回调。界面还没建好时是 `None`。
    waker: Mutex<Option<Waker>>,
    /// 轮播线程的把手。线程由 [`Service::bootstrap`] 启动。
    slideshow: Arc<SlideshowRunner>,
}

thread_local! {
    /// 本线程是否已经持着管理器锁。
    ///
    /// `std::sync::Mutex` 不可重入：同一线程锁两次会**永久死锁**，而且不留
    /// 任何痕迹——界面只是"未响应"，日志里一个字都没有。有这个标记，
    /// 那种沉默就变成一条能直接读出原因的错误。
    static MANAGER_HELD: Cell<bool> = const { Cell::new(false) };
}

/// 管理器锁的守卫。
///
/// 比裸 `MutexGuard` 多做一件事：进锁时置上线程本地标记、出锁时清掉，
/// 让"同一线程二次加锁"立刻报错而不是卡死。
///
/// 这不是防呆，是防一种真实发生过的写法：
///
/// ```ignore
/// match service.manager().set_fit(fit) {      // 守卫活到整个 match 结束
///     Ok(()) => service.refresh_view(),       // refresh_view 里又锁一次 → 死锁
///     Err(_) => {}
/// }
/// ```
///
/// 那个 `match` 让界面在任何一次"位置填充"点击后直接无响应。
pub struct ManagerGuard<'a> {
    guard: MutexGuard<'a, WallpaperManager>,
}

impl std::ops::Deref for ManagerGuard<'_> {
    type Target = WallpaperManager;

    fn deref(&self) -> &WallpaperManager {
        &self.guard
    }
}

impl std::ops::DerefMut for ManagerGuard<'_> {
    fn deref_mut(&mut self) -> &mut WallpaperManager {
        &mut self.guard
    }
}

impl Drop for ManagerGuard<'_> {
    fn drop(&mut self) {
        // 先清标记、后释放锁（字段在本函数返回后才析构），
        // 反过来会开一个"锁已放、标记还亮"的窗口，那时再取锁会误报。
        MANAGER_HELD.with(|held| held.set(false));
    }
}

impl Service {
    /// 读配置、恢复上次的壁纸，返回服务和启动结论。
    ///
    /// 恢复动作放在这里而不是界面构造函数里：界面可能被反复创建/隐藏，
    /// 每次重建都去"恢复壁纸"会把正在播放的视频从头放一遍。
    pub fn bootstrap() -> (Arc<Self>, StartupReport) {
        let mut report = StartupReport::default();

        // 第一次运行（配置文件还不存在）时给壁纸库塞几个默认目录。
        // 只在此时补：用户如果主动把文件夹删光，那是有意的，不能再给他加回来。
        let first_run = config::config_path()
            .map(|path| !path.exists())
            .unwrap_or(false);

        let (config, config_path) = match config::config_path() {
            Ok(path) => match Config::load(&path) {
                Ok(config) => (config, Some(path)),
                Err(err) => {
                    // 解析失败也要能用：退回默认配置，但必须显式告知用户，
                    // 而不是悄悄用默认值把问题盖掉。
                    report.error = Some(format!("配置加载失败：{err:#}"));
                    (Config::default(), Some(path))
                }
            },
            Err(err) => {
                report.error = Some(format!("无法定位配置目录：{err:#}"));
                (Config::default(), None)
            }
        };

        let mut manager = WallpaperManager::new(config, config_path.clone());

        if first_run {
            let defaults = super::library::default_folders();
            for folder in &defaults {
                if let Err(err) = manager.add_library_folder(folder.clone()) {
                    log::warn!("写入默认壁纸目录失败：{err:#}");
                }
            }
            if !defaults.is_empty() {
                log::info!("首次运行，壁纸库默认目录 {} 个", defaults.len());
            }
        }

        report.status = if manager.image().is_some() || manager.video().is_some() {
            WallpaperStatus::Active
        } else {
            WallpaperStatus::Empty
        };

        match manager.restore_on_startup() {
            Ok(Some(kind)) => {
                report.status = WallpaperStatus::Active;
                let restored = match kind {
                    WallpaperKind::Image => manager.image(),
                    WallpaperKind::Video => manager.video(),
                };
                if let Some(path) = restored {
                    report.message = Some(format!(
                        "已恢复上次的{}：{}",
                        kind.label(),
                        display_name(path)
                    ));
                }
            }
            // 什么都没恢复：首次运行，或上次的记录已被清掉。
            Ok(None) => {}
            Err(err) => {
                report.status = WallpaperStatus::Empty;
                report.error = Some(format!("{err:#}"));
            }
        }

        // 先把首帧快照拍好：界面第一帧就会读它，此时再刷新已经来不及
        // （而且第一帧刷新也没必要，恢复动作刚在上面做完）。
        let view = ViewState::capture(&manager);

        let service = Arc::new(Self {
            manager: Mutex::new(manager),
            view: Mutex::new(view),
            busy: Mutex::new(None),
            task_result: Mutex::new(None),
            config_path,
            show_requested: AtomicBool::new(false),
            quit_requested: AtomicBool::new(false),
            waker: Mutex::new(None),
            slideshow: SlideshowRunner::new(),
        });

        // 轮播线程最后起：它只拿 `Weak`，必须等服务对象构造完。
        // 放在这里而不是界面里，是因为界面可以关到托盘——那时如果靠界面计时，
        // 轮播会悄悄停住。
        service.slideshow.spawn(Arc::downgrade(&service));

        (service, report)
    }

    /// 借用管理器。
    ///
    /// 所有壁纸操作都从这里进去。**调用方要尽快把返回值用完**：一次
    /// `apply_video` 可能要一两秒（起窗口、起 mpv），这段时间里托盘线程
    /// 也会被挡住——可以接受，但不能在持锁时再去等别的东西，否则会成环。
    ///
    /// 界面渲染路径**不要**用它：慢动作在跑时这里会阻塞到动作结束，
    /// 界面要读状态请走 [`Self::view`]。
    ///
    /// 返回的是 [`ManagerGuard`]，同一线程重复调用会直接 panic（见其文档）。
    pub fn manager(&self) -> ManagerGuard<'_> {
        // 重入 = 必死锁。宁可在这里报错，也不要界面静悄悄地"未响应"。
        assert!(
            !MANAGER_HELD.with(Cell::get),
            "管理器锁不可重入：本线程已经持着它，再锁一次会永久死锁（表现为界面未响应）"
        );
        // 中毒恢复：界面某一帧 panic 不该让整个程序的操作永久不可用。
        let guard = self.manager.lock().unwrap_or_else(|err| err.into_inner());
        MANAGER_HELD.with(|held| held.set(true));
        ManagerGuard { guard }
    }

    // ---- 界面读状态 ---------------------------------------------------- //

    /// 取当前状态快照。
    ///
    /// 只锁快照那一把锁，**不会**被后台的设置壁纸挡住。慢动作期间返回的是
    /// 动作开始前的状态，这正是我们想要的：界面要能画出"上一帧的样子"，
    /// 而不是冻在最后一次重绘上。
    pub fn view(&self) -> ViewState {
        self.view
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    /// 空闲时刷新快照。界面每帧调一次；有慢动作在跑时直接返回。
    pub fn refresh_view(&self) {
        // 顺序很关键：先看 busy 再要管理器锁。
        // 反过来写会先阻塞在锁上，等到了再判断——等于没判断。
        if self.busy().is_some() {
            return;
        }
        let view = {
            let manager = self.manager();
            ViewState::capture(&manager)
        };
        *self.view.lock().unwrap_or_else(|err| err.into_inner()) = view;
    }

    /// 改契合度，并让快照立刻反映新值。
    ///
    /// 为什么包成 Service 的方法，而不是让界面自己组合
    /// `manager().set_fit(..)` + `refresh_view()`：**`MutexGuard` 会活过整个
    /// `match` 块**。界面若写成
    ///
    /// ```ignore
    /// match self.state.manager().set_fit(fit) {
    ///     Ok(()) => self.state.service.refresh_view(),  // ← 这里再次加同一把锁
    ///     ...
    /// }
    /// ```
    ///
    /// `refresh_view` 里的 `manager()` 就会在同一线程二次加锁，
    /// `std::sync::Mutex` 不可重入 → 界面线程永久挂起（表现为"未响应"）。
    /// 锁的作用域只在这里定义一次，界面就没法写错。
    pub fn set_fit(&self, fit: crate::wallpaper::WallpaperFit) -> anyhow::Result<()> {
        // 显式作用域：守卫在这里释放，之后才去拿同一把锁。
        let result = {
            let mut manager = self.manager();
            manager.set_fit(fit)
        };
        if result.is_ok() {
            self.refresh_view();
        }
        result
    }

    // ---- 后台慢动作 ---------------------------------------------------- //

    /// 当前有没有慢动作在跑。
    pub fn busy(&self) -> Option<Busy> {
        self.busy
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    /// 把一件慢事丢到后台线程，立刻返回。
    ///
    /// 同一时刻只允许一件：两件同时改管理器会让"先铺图还是先起播放器"
    /// 这种顺序完全取决于调度，结果不可预测。
    pub fn spawn_task<F>(self: &Arc<Self>, what: Busy, job: F) -> anyhow::Result<()>
    where
        F: FnOnce(&mut WallpaperManager) -> TaskResult + Send + 'static,
    {
        {
            let mut slot = self.busy.lock().unwrap_or_else(|err| err.into_inner());
            if let Some(running) = slot.as_ref() {
                bail!("{}还没结束，请稍候", running.label);
            }
            // 标记必须在 spawn 之前落下：界面线程随后就会读到它，
            // 一旦读晚了，那一帧就会去抢管理器锁，白卡一次。
            *slot = Some(what);
        }

        let service = Arc::clone(self);
        let started = std::time::Instant::now();
        let spawned = thread::Builder::new()
            .name("wallpaper-task".to_string())
            .spawn(move || {
                // 慢动作全程持有管理器锁；这期间界面只读快照，互不干扰。
                let (result, view) = {
                    let mut manager = service.manager();
                    let result = job(&mut manager);
                    // 同一个锁作用域里顺手把快照拍了，省一次加锁，
                    // 也保证"快照 = 动作刚结束时的真实状态"。
                    let view = ViewState::capture(&manager);
                    (result, view)
                };

                // 把耗时记下来：以后判断"卡多久算正常"不用再猜。
                log::info!(
                    "后台壁纸动作结束，用时 {} ms",
                    started.elapsed().as_millis()
                );

                // 先落快照和结论，最后才清 busy：界面看到"不忙了"的时候，
                // 一定已经能读到这次的结论（顺序靠这里的程序顺序 + 互斥量的
                // 释放语义保证）。
                *service.view.lock().unwrap_or_else(|err| err.into_inner()) = view;
                *service
                    .task_result
                    .lock()
                    .unwrap_or_else(|err| err.into_inner()) = Some(result);
                *service.busy.lock().unwrap_or_else(|err| err.into_inner()) = None;
                // 界面此刻可能没有用户输入在触发重绘，必须主动叫醒它。
                service.wake();
            });

        if let Err(err) = spawned {
            // 线程都没起来：把标记撤回，否则界面会永远显示 loading。
            *self.busy.lock().unwrap_or_else(|err| err.into_inner()) = None;
            bail!("创建后台线程失败：{err}");
        }
        Ok(())
    }

    /// 后台设置壁纸（图片 / 视频 / 动图，按扩展名自动分派）。
    pub fn apply_async(self: &Arc<Self>, path: PathBuf) -> anyhow::Result<()> {
        let what = Busy {
            label: "正在设置壁纸".to_string(),
            detail: Some(display_name(&path)),
        };
        self.spawn_task(what, move |manager| {
            TaskResult::Applied(
                manager
                    .apply_wallpaper(&path, None)
                    .map_err(|err| format!("{err:#}")),
            )
        })
    }

    /// 后台停止壁纸（要等播放器退出并重绘桌面，不能放在界面线程里）。
    pub fn stop_wallpaper_async(self: &Arc<Self>) -> anyhow::Result<()> {
        let what = Busy {
            label: "正在停止壁纸".to_string(),
            detail: None,
        };
        self.spawn_task(what, |manager| {
            TaskResult::Stopped(manager.stop_wallpaper().map_err(|err| format!("{err:#}")))
        })
    }

    /// 取走后台慢动作的结论。没有结论时返回 `None`。
    pub fn take_task_result(&self) -> Option<TaskResult> {
        self.task_result
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take()
    }

    /// 配置文件路径（展示用）。
    pub fn config_path(&self) -> Option<&Path> {
        self.config_path.as_deref()
    }

    // ---- 轮播 ---------------------------------------------------------- //

    /// 保存轮播设置，并让轮播线程重新计时。
    ///
    /// 只写配置、**不在这里立刻换一张**：用户点「启用」时正看着某个壁纸，
    /// 一秒之内被换掉会以为程序失控了。真正切换交给线程按间隔来。
    pub fn set_slideshow(&self, settings: Slideshow) -> anyhow::Result<()> {
        {
            let mut manager = self.manager();
            manager.set_slideshow(settings)?;
        }
        // 先刷快照：轮播线程读的是快照，不刷就会拿旧间隔再算一轮。
        self.refresh_view();
        self.slideshow.request_reset();
        self.wake();
        Ok(())
    }

    /// 请轮播线程立刻切一张。
    pub fn slideshow_next(&self) {
        self.slideshow.request_step();
    }

    /// 距离下一次轮播还有多久。没开启（或线程还没起）时为 `None`。
    pub fn slideshow_remaining(&self) -> Option<Duration> {
        let at = self.slideshow.next_at()?;
        Some(at.saturating_duration_since(Instant::now()))
    }

    /// 安装唤醒回调。界面创建时调用一次。
    pub fn set_waker(&self, waker: Waker) {
        let mut slot = self.waker.lock().unwrap_or_else(|err| err.into_inner());
        *slot = Some(waker);
    }

    /// 请界面显示出来。
    pub fn request_show(&self) {
        self.show_requested.store(true, Ordering::Release);
        self.wake();
    }

    /// 取走"请显示界面"的请求（取走后标志复位）。
    pub fn take_show_request(&self) -> bool {
        self.show_requested.swap(false, Ordering::AcqRel)
    }

    /// 请整个程序退出。
    pub fn request_quit(&self) {
        self.quit_requested.store(true, Ordering::Release);
        self.wake();
    }

    /// 是否已经被要求退出。
    pub fn quit_requested(&self) -> bool {
        self.quit_requested.load(Ordering::Acquire)
    }

    /// 叫醒界面去处理上面两个标志。
    ///
    /// 界面隐藏之后 winit 不会主动送重绘事件，只能由外部触发一次
    /// `request_repaint`，eframe 才会跑下一帧（`ui()` 里读标志）。
    ///
    /// 轮播线程也用它：换完壁纸要让界面把"生效中"的绿点挪到新文件上。
    pub(crate) fn wake(&self) {
        let slot = self.waker.lock().unwrap_or_else(|err| err.into_inner());
        match slot.as_ref() {
            Some(wake) => wake(),
            // 界面还没建好：请求已经置位，等界面第一帧自然会读到。
            None => log::debug!("界面尚未就绪，请求先挂起"),
        }
    }

    /// 停掉壁纸并等宿主线程退出。
    ///
    /// 在退出流程里显式调用，而不是靠 `Drop`：`Arc` 的最后一个持有者
    /// 未必落在我们期望的位置，退出顺序必须由调用方掌握。
    pub fn shutdown(&self) {
        let mut manager = self.manager();
        if let Err(err) = manager.stop_wallpaper() {
            log::error!("退出时关闭壁纸失败：{err:#}");
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        // 兜底：谁都没显式 shutdown 时也不能留一个挂在桌面上的窗口。
        // 此时已无 Arc 共享，`get_mut` 一定成功。
        if let Ok(manager) = self.manager.get_mut() {
            manager.stop_wallpaper().ok();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一个不碰桌面的最小服务：管理器用默认配置、没有配置文件路径。
    fn test_service() -> Service {
        Service {
            manager: Mutex::new(WallpaperManager::new(Config::default(), None)),
            view: Mutex::new(ViewState::default()),
            busy: Mutex::new(None),
            task_result: Mutex::new(None),
            config_path: None,
            show_requested: AtomicBool::new(false),
            quit_requested: AtomicBool::new(false),
            waker: Mutex::new(None),
            // 测试里不起线程：这里只是把手，`next_at` 永远为空。
            slideshow: SlideshowRunner::new(),
        }
    }

    #[test]
    fn 改契合度后会刷新快照且不卡死() {
        // 这一幕是真实 bug 的回归测试：界面曾经写成
        // `match manager().set_fit(..) { Ok(_) => refresh_view() }`，
        // 守卫活到整个 match，refresh_view 在同一线程二次加锁 → 界面永久未响应。
        // 现在锁的作用域收在 `Service::set_fit` 里，这里连调两次都不该有事。
        let service = test_service();
        service
            .set_fit(WallpaperFit::Center)
            .expect("没有宿主时改契合度也应成功");
        assert_eq!(
            service.view().image_fit,
            WallpaperFit::Center,
            "快照要立刻反映新值，否则按钮高亮会慢一帧"
        );

        service
            .set_fit(WallpaperFit::Fit)
            .expect("第二次也要能拿到锁");
        assert_eq!(service.view().image_fit, WallpaperFit::Fit);
    }

    #[test]
    #[should_panic(expected = "不可重入")]
    fn 管理器锁重入会立刻报错而不是死锁() {
        // 死锁没有任何日志，只能表现为界面"未响应"；宁可报错。
        let service = test_service();
        let _held = service.manager();
        let _again = service.manager();
    }

    #[test]
    fn 标志位取走即复位() {
        // 这是"请求"语义的核心：同一次请求不能被处理两遍，
        // 否则界面会莫名其妙地反复弹出。
        let service = test_service();

        assert!(!service.take_show_request());
        service.request_show();
        assert!(service.take_show_request(), "第一次要读到请求");
        assert!(!service.take_show_request(), "取过之后必须复位");

        assert!(!service.quit_requested());
        service.request_quit();
        assert!(service.quit_requested(), "退出标记是读写而不是消费");
        assert!(service.quit_requested(), "重复读仍然为真");
    }

    #[test]
    fn 没有界面时请求不报错() {
        // 启动早期（界面还没建）托盘就可能被点击，waker 为空必须安全。
        let service = test_service();
        service.request_show();
        service.request_quit();
        assert!(service.take_show_request());
    }

    #[test]
    fn 唤醒回调会被调用() {
        use std::sync::atomic::AtomicUsize;

        let service = test_service();

        let counter = Arc::new(AtomicUsize::new(0));
        let cloned = counter.clone();
        service.set_waker(Box::new(move || {
            cloned.fetch_add(1, Ordering::Relaxed);
        }));

        service.request_show();
        service.request_quit();
        assert_eq!(counter.load(Ordering::Relaxed), 2, "每个请求都应唤醒一次");
    }

    #[test]
    fn 同一时刻只允许一件慢动作() {
        // 两件慢动作同时改管理器，谁先谁后完全看调度，结果不可预测。
        // 这里验证第二件会被明确拒绝，而不是排进队列。
        let service = Arc::new(test_service());
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

        service
            .spawn_task(
                Busy {
                    label: "测试动作".to_string(),
                    detail: None,
                },
                move |_| {
                    let _ = release_rx.recv();
                    TaskResult::Stopped(Ok(()))
                },
            )
            .expect("第一件应当被接受");

        let second = service.spawn_task(
            Busy {
                label: "第二件".to_string(),
                detail: None,
            },
            |_| TaskResult::Stopped(Ok(())),
        );
        assert!(second.is_err(), "第二件必须被拒绝");

        // 放开后台线程，确认 busy 会被清掉、结论会被投递。
        release_tx.send(()).expect("放行");
        for _ in 0..200 {
            if service.busy().is_none() {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(service.busy().is_none(), "结束后必须清掉 busy 标记");
        assert!(
            matches!(
                service.take_task_result(),
                Some(TaskResult::Stopped(Ok(())))
            ),
            "结论要能被界面取走"
        );
        assert!(service.take_task_result().is_none(), "取过之后不能重复读");
    }

    #[test]
    fn 慢动作期间读快照不会被挡住() {
        // 这条是"界面不卡"的根：后台握着管理器锁时，`view()` 必须立刻返回。
        let service = Arc::new(test_service());
        let (hold_tx, hold_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

        service
            .spawn_task(
                Busy {
                    label: "占着锁".to_string(),
                    detail: None,
                },
                move |_| {
                    hold_tx.send(()).expect("通知已持锁");
                    let _ = release_rx.recv();
                    TaskResult::Stopped(Ok(()))
                },
            )
            .expect("应当被接受");

        hold_rx.recv().expect("等后台持锁");
        // 后台此刻在锁里躺着；下面两件事都必须立刻返回。
        let _ = service.view();
        service.refresh_view();
        release_tx.send(()).expect("放行");
    }

    #[test]
    fn 轮播设置会立刻出现在快照里() {
        // 轮播线程读的是快照：保存完不刷快照，它会拿旧间隔再算一整轮，
        // 表现为"改了间隔却半天不生效"。
        let service = test_service();
        service
            .set_slideshow(Slideshow {
                enabled: true,
                interval_secs: 30,
                ..Slideshow::default()
            })
            .expect("保存应成功");

        let view = service.view();
        assert!(view.slideshow.enabled);
        assert_eq!(view.slideshow.interval_secs, 30);
    }

    #[test]
    fn 没起线程时倒计时为未知() {
        // 界面会无条件读它，不能因为线程没起就返回一个假的 0。
        let service = test_service();
        assert!(service.slideshow_remaining().is_none());
    }
}
