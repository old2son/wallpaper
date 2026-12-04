//! 壁纸宿主线程。
//!
//! 把 [`HostWindow`] 包成一个「后台常驻、主线程可控」的对象。
//!
//! # 为什么需要这一层
//!
//! 窗口必须由创建它的线程处理消息，而主线程被 `eframe` 占了。所以只能：
//!
//! ```text
//! 主线程（eframe 界面）
//!    │  start(config)
//!    ├──────────────► 宿主线程
//!    │                  创建窗口 → 挂载 → 起播放器 → 回传句柄 → 跑消息循环（阻塞）
//!    │◄─────────────────┘ 就绪握手
//!    │
//!    │  send_command(SetPaused(true))
//!    ├──────────────► 命令队列 + PostMessage(WM_APP_COMMAND)
//!    │                  → 宿主线程取出处理器 → 逐条应用到 mpv
//!    │
//!    │  request_close()
//!    ├──────────────► PostMessage(WM_CLOSE)
//!    │                  → 停播放器 → 解挂 → DestroyWindow → PostQuitMessage
//!    │                  消息循环返回，线程退出
//!    │
//!    └─ join() 等线程收尾
//! ```
//!
//! # 启动握手为什么必要
//!
//! 线程 `spawn` 只是把闭包排进调度队列，函数返回时窗口**还没建**。
//! 如果这时主线程就去用 `HWND`，拿到的是 0。所以这里用 channel 做一次性握手：
//! 线程建完窗口再回传句柄，主线程阻塞等到它（带超时，防止线程卡死时永久阻塞）。
//!
//! # 控制通道为什么只能是"队列 + 消息提醒"
//!
//! 播放器握着一个 mpv 子进程和一条命名管道，**只能在宿主线程操作**。
//! 但 `PostMessage` 只能带两个整数参数，装不下"切到 D:\视频\a.mp4"这种命令。
//! 所以命令走 `mpsc` 队列，消息只负责把宿主线程从 `GetMessage` 里叫醒。
//! 详见 [`crate::wallpaper::command`]。

use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::platform::windows::mount::MountReport;
use crate::platform::windows::window::{self, HostInfo, HostWindow, WindowConfig};
use crate::wallpaper::command::PlayerCommand;
use crate::wallpaper::model::{VideoSource, WallpaperFit};
use crate::wallpaper::player::{MpvProcessPlayer, Player, PlayerOptions};

/// 等待宿主线程报告窗口就绪的上限。
///
/// 创建窗口是本地操作，正常情况下是毫秒级。给 5 秒是留足首次创建
/// （要加载 user32、注册窗口类、等 mpv 起来）的余量；真超时了说明出了问题，
/// 应该报错而不是干等。
const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);

/// 一次视频壁纸的启动结果。
///
/// 只回传"能拿去展示/排查"的事实，不回传播放器本身——播放器必须在
/// 宿主线程里活着（它握着一个子进程），跨线程移动会让消息循环失去控制权。
#[derive(Debug, Clone)]
pub struct VideoReport {
    /// 正在播放的文件。
    pub file: PathBuf,
    /// mpv 的进程号。出问题时可以在任务管理器里定位到具体那一个。
    pub mpv_pid: u32,
    /// mpv 的日志文件路径。
    pub log_path: PathBuf,
}

/// 宿主线程回传的启动结果。
///
/// 挂载结果、播放器结果和窗口信息一起回传，而不是让主线程再去问一次：
/// 这些都必须发生在**窗口所属线程**，主线程只能拿到结论。
struct HostReady {
    info: HostInfo,
    mount: Option<MountReport>,
    video: Option<VideoReport>,
}

/// 宿主窗口 + 它所在的线程。
///
/// 字段里保存的音量/静音/暂停是**主线程侧的镜像**，唯一用途是让界面
/// 立刻反映用户刚点的按钮。真正的状态在 mpv 那边，两者不会长期不一致
/// 是因为命令只有这一个来源；要读 mpv 的真实值请用
/// [`crate::wallpaper::player::MpvProcessPlayer::query_property`]。
pub struct WallpaperHost {
    info: HostInfo,
    mount: Option<MountReport>,
    video: Option<VideoReport>,
    thread: Option<JoinHandle<Result<i32>>>,
    command_tx: Sender<PlayerCommand>,
    /// 镜像状态，见结构体注释。
    paused: bool,
    volume: u8,
    muted: bool,
    /// 当前契合度（主线程镜像）。
    fit: WallpaperFit,
}

impl WallpaperHost {
    /// 启动宿主线程并等窗口就绪。
    ///
    /// 返回时窗口已经显示在屏幕上，`info()` 里的句柄可以直接用。
    /// `config.mount` 为真时，挂载也已经在宿主线程完成，结论见 [`Self::mount_report`]。
    pub fn start(config: WindowConfig, fit: WallpaperFit) -> Result<Self> {
        let (ready_tx, ready_rx) = mpsc::channel::<Result<HostReady, String>>();
        let (command_tx, command_rx) = mpsc::channel::<PlayerCommand>();

        // 镜像状态的初值：界面一打开就要显示对，所以从这里带出去，
        // 而不是等第一条命令回来才填。
        let initial_volume = config
            .video
            .as_ref()
            .map(|video| video.volume.min(100))
            .unwrap_or(100);
        let initial_muted = config
            .video
            .as_ref()
            .map(|video| video.muted)
            .unwrap_or(true);

        let thread = thread::Builder::new()
            .name("wallpaper-host".to_string())
            .spawn(move || -> Result<i32> {
                // 窗口对象的生命周期完全在这个线程内：
                // 创建 → 使用 → 销毁都在同一线程，不跨线程传递（HWND 不是 Send）。
                let mut host = match HostWindow::create(&config) {
                    Ok(host) => host,
                    Err(err) => {
                        // 创建失败也要通知主线程，否则主线程会一直等到超时，
                        // 报出"超时"这种误导性的错误。
                        let _ = ready_tx.send(Err(format!("创建宿主窗口失败：{err:#}")));
                        return Err(err);
                    }
                };

                // 挂载只能在窗口所属线程做：SetParent 会牵动线程输入队列，
                // 从别的线程操作容易得到"改了一半"的状态。
                let mount = if let Some(options) = config.mount {
                    match host.mount_to_desktop(options) {
                        Ok(report) => Some(report),
                        Err(err) => {
                            // 挂载失败必须上报，不能"反正窗口还在，先凑合跑"。
                            // 静默降级会让用户以为动态壁纸生效了，实际盖不住也看不出来。
                            let _ = ready_tx.send(Err(format!("桌面挂载失败：{err:#}")));
                            // 窗口已经存在（可能已被改了样式），必须销毁，
                            // 否则会留在屏幕上，而线程要 return 了没人能再关它。
                            host.destroy();
                            return Err(err);
                        }
                    }
                } else {
                    None
                };

                // 播放器放在挂载**之后**启动：这样 mpv 拿到的父窗口已经是
                // 最终形态（尺寸、样式、Z 序都定了），不会出现"先按顶层窗口
                // 尺寸初始化、再被 SetParent 改成子窗口"导致的画面尺寸错乱。
                let options = build_player_options(&config, host.hwnd_raw(), fit);

                let (mut player, video_report) = match &config.video {
                    Some(video) => {
                        let source = VideoSource::from_path(video.path.clone());
                        match MpvProcessPlayer::spawn(source, options.clone()) {
                            Ok(started) => {
                                let report = VideoReport {
                                    file: video.path.clone(),
                                    mpv_pid: started.pid(),
                                    log_path: started.log_path().to_path_buf(),
                                };
                                (Some(started), Some(report))
                            }
                            Err(err) => {
                                // 播放器起不来等于这块区域永远是棋盘格，
                                // 对外表现为"壁纸没生效"，必须明确报错。
                                let _ = ready_tx.send(Err(format!("启动视频播放失败：{err:#}")));
                                host.destroy();
                                return Err(err);
                            }
                        }
                    }
                    None => (None, None),
                };

                let info = host.info();
                let _ = ready_tx.send(Ok(HostReady {
                    info,
                    mount,
                    video: video_report,
                }));

                // 装命令处理器：播放器被 move 进这个闭包，从此它的生命周期
                // 等于守卫的生命周期。守卫在函数返回（或提前 return）时自动
                // 析构，把播放器一起释放，不会留下仍在解码的 mpv。
                //
                // WM_CLOSE 里还会显式清一次（见 window::wnd_proc），那是为了
                // 让 mpv 在**窗口销毁之前**就退出，顺序更安全。
                let _guard = window::set_command_handler({
                    let hwnd = info.hwnd;
                    let mut player = player.take();
                    move || {
                        apply_commands(&command_rx, &mut player, &options, hwnd);
                    }
                });

                // 阻塞在这里，直到窗口被销毁（WM_QUIT）。
                host.run_message_loop()
            })
            .context("创建壁纸宿主线程失败")?;

        let ready = match ready_rx.recv_timeout(STARTUP_TIMEOUT) {
            Ok(Ok(ready)) => ready,
            Ok(Err(message)) => bail!("{message}"),
            Err(RecvTimeoutError::Timeout) => bail!(
                "宿主窗口在 {} 秒内没有就绪，宿主线程可能卡在建窗口这一步",
                STARTUP_TIMEOUT.as_secs()
            ),
            // 通道断开 = 线程在报告结果之前就结束了（panic 或提前 return）。
            Err(RecvTimeoutError::Disconnected) => {
                bail!("宿主线程在报告窗口句柄之前就退出了")
            }
        };

        Ok(Self {
            info: ready.info,
            mount: ready.mount,
            video: ready.video,
            thread: Some(thread),
            command_tx,
            paused: false,
            volume: initial_volume,
            muted: initial_muted,
            fit,
        })
    }

    /// 窗口的静态信息（句柄、位置、尺寸、DPI、样式）。
    pub fn info(&self) -> HostInfo {
        self.info
    }

    /// 挂载自检结果；未启用挂载时为 `None`。
    pub fn mount_report(&self) -> Option<&MountReport> {
        self.mount.as_ref()
    }

    /// 视频播放的启动结果；这个窗口没播视频时为 `None`。
    pub fn video_report(&self) -> Option<&VideoReport> {
        self.video.as_ref()
    }

    /// 壁纸是否还在正常运行。
    ///
    /// 两个判据缺一不可：线程退出说明消息循环结束了（窗口被关或被销毁），
    /// 而窗口句柄失效可能发生在 Explorer 重启时——父窗口 `WorkerW` 被销毁，
    /// 挂在它下面的子窗口会跟着一起没，这时线程也会退出。用界面轮询它，
    /// 就能发现"壁纸自己消失了"并提示用户重新应用。
    pub fn is_running(&self) -> bool {
        let Some(handle) = &self.thread else {
            return false;
        };
        !handle.is_finished() && window::is_alive(self.info.hwnd)
    }

    /// 把一条命令发给宿主线程。不等待执行结果。
    ///
    /// 同步更新主线程侧的镜像状态，让界面下一帧就显示对——否则会出现
    /// "点了暂停，按钮还是'暂停'"的粘滞感。失败时镜像也要回滚，不然
    /// 界面会显示一个从未生效的状态。
    pub fn send_command(&mut self, command: PlayerCommand) -> Result<()> {
        let (paused, volume, muted, fit) = (self.paused, self.volume, self.muted, self.fit);

        match &command {
            PlayerCommand::SetPaused(value) => self.paused = *value,
            PlayerCommand::SetVolume(value) => self.volume = (*value).min(100),
            PlayerCommand::SetMuted(value) => self.muted = *value,
            PlayerCommand::SetFit(value) => self.fit = *value,
            // 换片后是新的一段播放，暂停状态回到播放中。
            PlayerCommand::Load(_) => self.paused = false,
        }

        let sent = self
            .command_tx
            .send(command)
            .context("向宿主线程发送命令失败（壁纸线程可能已退出）");

        if let Err(err) = sent {
            // 回滚：命令没送到，界面就不能显示成已生效。
            self.paused = paused;
            self.volume = volume;
            self.muted = muted;
            self.fit = fit;
            return Err(err);
        }

        window::notify_command(self.info.hwnd);
        Ok(())
    }

    /// 界面显示的暂停状态（主线程镜像）。
    pub fn paused(&self) -> bool {
        self.paused
    }

    /// 界面显示的音量（主线程镜像）。
    pub fn volume(&self) -> u8 {
        self.volume
    }

    /// 界面显示的静音状态（主线程镜像）。
    pub fn muted(&self) -> bool {
        self.muted
    }

    /// 界面显示的契合度（主线程镜像）。
    pub fn fit(&self) -> WallpaperFit {
        self.fit
    }

    /// 请求关闭窗口，但不等待线程退出。
    ///
    /// 可以在任意线程调用。真正的销毁发生在宿主线程的消息循环里。
    pub fn request_close(&self) {
        window::request_close(self.info.hwnd);
    }

    /// 等宿主线程**自然**结束（用户点击关闭、按 ESC、或自动关闭定时器触发），
    /// 返回消息循环的退出码。
    ///
    /// 注意这不会主动关窗口——如果窗口设了不限时且没人去关，这里会一直阻塞。
    pub fn join(mut self) -> Result<i32> {
        self.join_thread()
    }

    /// 主动关掉窗口，再等线程退出。
    pub fn close(mut self) -> Result<i32> {
        self.request_close();
        self.join_thread()
    }

    /// 取出线程句柄并 join，内部用。
    fn join_thread(&mut self) -> Result<i32> {
        let Some(handle) = self.thread.take() else {
            return Ok(0);
        };
        match handle.join() {
            Ok(result) => result,
            Err(_) => bail!("宿主线程 panic 了"),
        }
    }
}

impl Drop for WallpaperHost {
    fn drop(&mut self) {
        // 如果调用方没有显式 wait() 就丢弃了这个对象，必须确保线程被收掉：
        // 否则会留下一个没有窗口的孤儿线程，或者更糟——一个还盖在桌面上的窗口。
        if self.thread.is_some() {
            self.request_close();
            let _ = self.join_thread();
        }
    }
}

/// 由 [`WindowConfig`] 推导播放器参数。
fn build_player_options(config: &WindowConfig, hwnd: isize, fit: WallpaperFit) -> PlayerOptions {
    let mut options = PlayerOptions::new(hwnd);
    options.fit = fit;
    if let Some(video) = &config.video {
        options.volume = video.volume.min(100);
        options.muted = video.muted;
    }
    options
}

/// 把队列里的命令全部应用到播放器上。
///
/// 在宿主线程执行（由 `WM_APP_COMMAND` 触发），所以可以直接碰播放器。
/// 单条命令失败只记日志、不中断后续命令——用户连着点几下音量，
/// 不该因为中间一条失败就全部丢掉。
fn apply_commands(
    rx: &mpsc::Receiver<PlayerCommand>,
    player: &mut Option<MpvProcessPlayer>,
    options: &PlayerOptions,
    hwnd: isize,
) {
    while let Ok(command) = rx.try_recv() {
        log::info!("收到播放命令：{}", command.label());
        match command {
            PlayerCommand::SetPaused(paused) => match player.as_mut() {
                Some(player) => {
                    if let Err(err) = player.set_paused(paused) {
                        log::warn!("暂停命令未生效：{err:#}");
                    }
                }
                None => log::warn!("当前没有播放器，忽略暂停命令"),
            },
            PlayerCommand::SetVolume(volume) => match player.as_mut() {
                Some(player) => {
                    if let Err(err) = player.set_volume(volume) {
                        log::warn!("音量命令未生效：{err:#}");
                    }
                }
                None => log::warn!("当前没有播放器，忽略音量命令"),
            },
            PlayerCommand::SetMuted(muted) => match player.as_mut() {
                Some(player) => {
                    if let Err(err) = player.set_muted(muted) {
                        log::warn!("静音命令未生效：{err:#}");
                    }
                }
                None => log::warn!("当前没有播放器，忽略静音命令"),
            },
            PlayerCommand::SetFit(fit) => match player.as_mut() {
                Some(player) => {
                    if let Err(err) = player.set_fit(fit) {
                        log::warn!("契合度未生效：{err:#}");
                    }
                }
                // 没有播放器时不用记：下次 `start`/重建会按最新配置下发。
                None => log::warn!("当前没有播放器，忽略契合度命令"),
            },
            PlayerCommand::Load(path) => {
                let source = VideoSource::from_path(path);

                // 先试 `loadfile replace`：复用同一个 mpv 进程和已经建好的
                // d3d11 呈现上下文，切换几乎没有黑屏，也不用重新挂载。
                if let Some(current) = player.as_mut() {
                    match current.load(&source) {
                        Ok(()) => {
                            log::info!("已切换到 {}", source.display_name);
                            continue;
                        }
                        Err(err) => {
                            // 少数情况下（上一个文件把解码器搞崩了）loadfile 会失败，
                            // 这时退回"杀掉重建"，慢但可靠。
                            log::warn!("loadfile 切换失败，改为重启播放器：{err:#}");
                        }
                    }
                }

                // 重建之前先把旧的丢掉：它会发 quit 并关掉 Job Object，
                // 保证同一时刻只有一个 mpv 在渲染这个窗口。
                *player = None;

                let mut rebuilt = options.clone();
                rebuilt.wid = hwnd;
                match MpvProcessPlayer::spawn(source.clone(), rebuilt) {
                    Ok(started) => {
                        log::info!("播放器已重启（pid {}）", started.pid());
                        *player = Some(started);
                    }
                    Err(err) => {
                        log::error!("切换视频失败，壁纸将暂时显示为空白：{err:#}");
                    }
                }
            }
        }
    }
}
