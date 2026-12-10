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

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::platform::windows::image_view::{Effect, ImageView};
use crate::platform::windows::mount::MountReport;
use crate::platform::windows::window::{self, HostInfo, HostWindow, WindowConfig, WindowContent};
use crate::wallpaper::command::{Fade, PlayerCommand};
use crate::wallpaper::model::{classify, VideoSource, WallpaperFit, WallpaperKind};
use crate::wallpaper::player::{MpvProcessPlayer, Player, PlayerOptions};
use crate::wallpaper::slideshow::Transition;

/// 等待宿主线程报告窗口就绪的上限。
///
/// 创建窗口是本地操作，正常情况下是毫秒级。给 5 秒是留足首次创建
/// （要加载 user32、注册窗口类、等 mpv 起来）的余量；真超时了说明出了问题，
/// 应该报错而不是干等。
const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);

/// 延迟显示时，等"第一个画面真的呈上去"的上限。
///
/// 视频首次起播要等 mpv 建 VO、解出第一帧，实测 200～600ms，机械硬盘或
/// 大分辨率素材会更久。3 秒没等到就不再等：宁可露一帧黑底，也不能让屏保
/// 迟迟不出现——那看起来就像程序卡死了。
const READY_TIMEOUT: Duration = Duration::from_secs(3);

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
        let initial_video = match &config.content {
            Some(WindowContent::Video(video)) => Some(video),
            _ => None,
        };
        let initial_volume = initial_video
            .map(|video| video.volume.min(100))
            .unwrap_or(100);
        let initial_muted = initial_video.map(|video| video.muted).unwrap_or(true);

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

                // 渲染器：图片走我们自己的 Direct2D，视频/动图交给 mpv。
                // 两者只能活一个（都往同一个窗口呈现），见 `Renderers`。
                let mut renderers =
                    match Renderers::start(config.content.as_ref(), host.hwnd_raw(), fit, &options)
                    {
                        Ok(renderers) => renderers,
                        Err(err) => {
                            // 起不来等于这块区域永远是棋盘格，对外表现为
                            // "壁纸没生效"，必须明确报错，不能假装成功。
                            let _ = ready_tx.send(Err(format!("启动壁纸渲染失败：{err:#}")));
                            host.destroy();
                            return Err(err);
                        }
                    };

                // 延迟显示：窗口和渲染器都建好了，但窗口还没露脸。等第一帧
                // 真的呈上去再显示，用户看到的是"桌面直接变成画面"，而不是
                // 先一屏底色再跳成画面。
                if config.show_when_ready {
                    if let Err(err) = renderers.wait_visible(READY_TIMEOUT) {
                        log::warn!(
                            "第一个画面在 {READY_TIMEOUT:?} 内没就绪，仍然显示窗口：{err:#}"
                        );
                    }
                    host.show();
                }

                let info = host.info();
                let _ = ready_tx.send(Ok(HostReady {
                    info,
                    mount,
                    video: renderers.video.clone(),
                }));

                // 装命令处理器：播放器被 move 进这个闭包，从此它的生命周期
                // 等于守卫的生命周期。守卫在函数返回（或提前 return）时自动
                // 析构，把播放器一起释放，不会留下仍在解码的 mpv。
                //
                // WM_CLOSE 里还会显式清一次（见 window::wnd_proc），那是为了
                // 让 mpv 在**窗口销毁之前**就退出，顺序更安全。
                let _guard = window::set_command_handler(move || {
                    apply_commands(&command_rx, &mut renderers);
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
            PlayerCommand::Load { .. } => self.paused = false,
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
    if let Some(WindowContent::Video(video)) = &config.content {
        options.volume = video.volume.min(100);
        options.muted = video.muted;
    }
    options
}

/// 窗口里正在跑的渲染器。
///
/// 同一个窗口同一时刻只能有一个渲染器在输出：mpv 用 `--wid` 直接往这个窗口
/// 呈现，我们的 Direct2D 交换链也是往同一个窗口呈现，两边同时活着会互相打架
/// （表现为花屏或者干脆什么都不显示）。所以换类型时必须先拆掉旧的——
/// `player = None` 会发 `quit` 并等 mpv 真的退出，那之后窗口才算腾出来。
/// 截一张当前帧最多等多久。
///
/// 4K PNG 编码 + 落盘在慢盘上也能在几百毫秒内完成；超过这个值基本意味着
/// mpv 已经不正常了（没有画面、解码卡住），继续等只会让画面停在定格上。
const SNAPSHOT_TIMEOUT: Duration = Duration::from_millis(1500);

/// 删临时截图最多试几次、每次隔多久。
///
/// 刚解码过的 PNG 会被 WIC 短暂持有，通常 1~2 次就能删掉；
/// 试满还不行就放手（临时目录本来就是给这种文件用的）。
const TEMP_DELETE_ATTEMPTS: usize = 5;
const TEMP_DELETE_RETRY: Duration = Duration::from_millis(30);

/// 截新视频首帧最多试几次（每次推一帧再截）。
const SNAPSHOT_ATTEMPTS: usize = 3;

/// 推完一帧之后等它被画面输出线程真正画出来的时间。
///
/// 一帧 30fps 是 33ms，留一倍余量；再长就只是白白拖着定格画面。
const FRAME_STEP_SETTLE: Duration = Duration::from_millis(80);

/// `loadfile replace` 之后等新文件就绪的上限。
///
/// 4K 视频打开 + 解出第一帧通常 0.3~1 秒；超过 3 秒还没就绪，说明文件
/// 有问题（编码不支持 / 路径失效），不如直接切过去让用户看到真实结果。
const LOAD_TIMEOUT: Duration = Duration::from_millis(3000);

struct Renderers {
    /// 视频 / 动图：mpv 子进程。
    player: Option<MpvProcessPlayer>,
    /// 静态图片：我们自己的 Direct2D 渲染器。
    image: Option<ImageView>,
    /// 视频启动结果，只给界面显示 mpv pid 和日志路径。
    video: Option<VideoReport>,
    /// 当前契合度。换渲染器时用它初始化新渲染器，免得新窗口用默认值。
    fit: WallpaperFit,
    /// 本次换图的溶解时长，由命令带进来，`load` 时读取。
    fade: Option<Fade>,
    /// 宿主窗口句柄：重建 mpv 或新建图片渲染器都要它。
    hwnd: isize,
    /// 播放参数（音量的初值等）：mpv 重启时按它下发。
    options: PlayerOptions,
}

impl Renderers {
    /// 按窗口配置起第一个渲染器。
    ///
    /// 图片路径返回时画面**已经在屏幕上**（同步 `Present` 过）；视频路径只保证
    /// mpv 进程起来了，画面还要等 VO 出帧——需要确定"能看了"请调
    /// [`Self::wait_visible`]。
    fn start(
        content: Option<&WindowContent>,
        hwnd: isize,
        fit: WallpaperFit,
        options: &PlayerOptions,
    ) -> Result<Self> {
        let mut renderers = Self {
            player: None,
            image: None,
            video: None,
            fit,
            fade: None,
            hwnd,
            options: options.clone(),
        };

        match content {
            Some(WindowContent::Image(path)) => {
                renderers.image = Some(ImageView::new(hwnd, path, fit)?);
            }
            Some(WindowContent::Video(video)) => {
                let source = VideoSource::from_path(video.path.clone());
                let started =
                    MpvProcessPlayer::spawn(source, options.clone()).context("启动视频播放失败")?;
                renderers.video = Some(VideoReport {
                    file: video.path.clone(),
                    mpv_pid: started.pid(),
                    log_path: started.log_path().to_path_buf(),
                });
                renderers.player = Some(started);
            }
            None => {}
        }

        Ok(renderers)
    }

    /// 等第一个画面真的能看见，最多等 `timeout`。
    ///
    /// 图片是同步画完的，调用时就已经在屏幕上了，直接返回；视频要等 mpv 的
    /// VO 配置完成并解出第一帧。只用于**启动时**决定窗口何时露脸，
    /// 换片路径不用它（那里宁可直切，也不能让旧画面停在那儿等）。
    fn wait_visible(&mut self, timeout: Duration) -> Result<()> {
        match self.player.as_mut() {
            Some(player) => player.wait_first_frame(timeout),
            None => Ok(()),
        }
    }

    /// 换一张壁纸。
    ///
    /// `fade` 有值就走定格溶解（见 [`Self::dissolve`]），没有就直接切。
    /// 溶解中途任何一步失败都退回直切：宁可少一段过渡，也不能停在
    /// "旧画面定格不动"这种卡死状态上。
    fn load(&mut self, path: &Path) -> Result<()> {
        let Some(kind) = classify(path) else {
            bail!("不支持的壁纸格式：{}", path.display());
        };

        match self.fade {
            None => self.cut(path, kind),
            Some(fade) => match self.dissolve(path, kind, fade) {
                Ok(()) => Ok(()),
                Err(err) => {
                    log::warn!("过渡没做成，改为直接切换：{err:#}");
                    // 直切也要先把可能残留的图片层收掉，否则它会一直盖着 mpv。
                    self.image = None;
                    // `dissolve` 里为了让新视频停在首帧，已经把 mpv 暂停了；
                    // 走到这里说明过渡中断，必须把暂停解除，否则画面就定住了。
                    if let Some(player) = self.player.as_mut() {
                        let _ = player.set_paused(false);
                    }
                    self.cut(path, kind)
                }
            },
        }
    }

    fn cut(&mut self, path: &Path, kind: WallpaperKind) -> Result<()> {
        match kind {
            WallpaperKind::Image => self.load_image(path),
            WallpaperKind::Video => self.load_video(path),
        }
    }

    /// 定格交叉溶解：把旧画面定格成一张图，新内容淡化进来。
    ///
    /// # 为什么视频只能这么做
    ///
    /// mpv 的画面在**它自己的进程**里，通过 `--wid` 直接呈现到宿主窗口上，
    /// 我们拿不到那些像素，也就没有第二层可以混合。唯一能拿到旧画面的途径是
    /// 让它自己截一张（[`MpvProcessPlayer::snapshot`]）。新内容同理：视频先以暂停态
    /// 载入并截下首帧，两张图在我们的图片层里溶解，溶完再把 mpv 放出来继续播。
    ///
    /// # 时序
    ///
    /// 1. 旧画面顶到我们的图片层（从这一刻起屏幕是**定格**的，mpv 被盖住）；
    /// 2. 新内容就位（视频：暂停载入 + 截首帧）；
    /// 3. 两张图溶解；
    /// 4. 收尾：图片 → mpv 退场、图片层留下；视频 → 图片层撤走、mpv 解除暂停。
    ///
    /// 第 4 步的衔接是"同一帧"：图片层最后画的是 mpv 的首帧截图，撤走图片层
    /// 露出来的正是那一帧，所以看不到跳变。
    fn dissolve(&mut self, path: &Path, kind: WallpaperKind, fade: Fade) -> Result<()> {
        // ① 定格旧画面。`still` 是我们临时截出来的旧视频帧，用完要删。
        let still = self.freeze()?;

        // ② 目标画面。视频要先起来（暂停态）再截首帧。
        let target = match kind {
            WallpaperKind::Image => path.to_path_buf(),
            WallpaperKind::Video => match self.prepare_video(path, still.as_deref()) {
                Ok(target) => target,
                Err(err) => {
                    // 失败要顺手把旧画面的截图删掉：调用方随后会退回直切，
                    // 图片层也会被撤掉，这份临时文件再没人用得到。
                    remove_temp(still.as_deref());
                    return Err(err);
                }
            },
        };

        // ③ 溶解。图片层此刻一定在（`freeze` 保证），直接画。
        let result = match self.image.as_mut() {
            Some(view) => view.show(&target, Some((effect_of(fade.effect), fade.duration))),
            None => Err(anyhow::anyhow!("图片层还没就绪，跳过过渡")),
        };

        if let Err(err) = result {
            remove_temp(still.as_deref());
            remove_temp(Some(&target));
            return Err(err);
        }

        // ④ 收尾。
        match kind {
            WallpaperKind::Image => {
                // mpv 已经没有画面价值了（被我们的层完全盖住），让它体面退出：
                // 它的 Drop 会等进程真的结束，放在溶解**之后**就不会被看见。
                if self.player.take().is_some() {
                    log::info!("溶解完成：mpv 已退出，图片层留在屏幕上");
                }
                self.video = None;
            }
            WallpaperKind::Video => {
                // 先撤图片层（露出 mpv 定格的首帧），再解除暂停——
                // 顺序反了会有一帧"两个画面"的闪烁。
                self.image = None;
                if let Some(player) = self.player.as_mut() {
                    player.set_paused(false)?;
                }
            }
        }

        // 截图文件只是给解码器读一次，读进显存之后就没用了。删在收尾之后：
        // 这里的重试（见 [`remove_temp`]）可能要等文件句柄释放，
        // 不能让它挡住"解除暂停"那一帧。
        remove_temp(still.as_deref());
        remove_temp(Some(&target));
        Ok(())
    }

    /// 让当前画面变成我们图片层上的一张静态图，返回需要清理的截图文件。
    ///
    /// - 当前是图片：它本来就在我们的层上，重画一帧即可，无需截图。
    /// - 当前是视频：截当前帧，用它建图片层（层一出现就把 mpv 盖住了）。
    fn freeze(&mut self) -> Result<Option<std::path::PathBuf>> {
        if let Some(view) = self.image.as_mut() {
            view.present_current()?;
            return Ok(None);
        }

        let Some(player) = self.player.as_mut() else {
            // 还没有任何画面（刚启动就切）：没有旧内容可定格，
            // 新内容自己淡入没有意义，交给调用方降级成直切。
            bail!("当前没有可定格的画面");
        };

        let still = player
            .snapshot(&std::env::temp_dir(), SNAPSHOT_TIMEOUT)?
            .context("截不到旧视频的当前帧")?;
        self.image = Some(ImageView::new(self.hwnd, &still, self.fit)?);
        Ok(Some(still))
    }

    /// 让视频以**暂停态**停在新文件的首帧上，返回那一帧的截图路径。
    ///
    /// `still_old` 是旧画面的截图，用来判断"这次截到的到底是不是新画面"：
    /// 暂停态下 mpv 不会主动推进画面，`loadfile replace` 之后它常常还停在
    /// 上一个文件的最后一帧上，直接截图会拿到旧内容（表现为溶解两帧一模一样，
    /// 溶完突然跳到新视频）。所以这里推一帧、截图、和旧截图比字节，不像就重来。
    fn prepare_video(
        &mut self,
        path: &Path,
        still_old: Option<&Path>,
    ) -> Result<std::path::PathBuf> {
        let source = VideoSource::from_path(path.to_path_buf());

        match self.player.as_mut() {
            Some(player) => {
                // 先暂停再换文件：不暂停的话新文件会立刻开始播，
                // 而我们这边还在截首帧，音频会先响起来。
                player.set_paused(true)?;
                player.load(&source)?;
                player.wait_loaded(path, LOAD_TIMEOUT)?;
                if let Some(report) = self.video.as_mut() {
                    report.file = path.to_path_buf();
                }
            }
            None => {
                // 图片 → 视频：这一路要新起 mpv，且必须一开始就暂停，
                // 否则会有一小段声音抢在溶解前面。
                let mut options = self.options.clone();
                options.wid = self.hwnd;
                options.paused = true;
                let started =
                    MpvProcessPlayer::spawn(source, options).context("切换视频时启动播放器失败")?;
                self.video = Some(VideoReport {
                    file: path.to_path_buf(),
                    mpv_pid: started.pid(),
                    log_path: started.log_path().to_path_buf(),
                });
                self.player = Some(started);
                self.player
                    .as_mut()
                    .expect("刚放进去的播放器")
                    .wait_loaded(path, LOAD_TIMEOUT)?;
            }
        }

        let dir = std::env::temp_dir();
        let player = self.player.as_mut().context("播放器没起来")?;
        for attempt in 1..=SNAPSHOT_ATTEMPTS {
            let _ = player.frame_step();
            std::thread::sleep(FRAME_STEP_SETTLE);
            let still = player
                .snapshot(&dir, SNAPSHOT_TIMEOUT)?
                .context("截不到新视频的首帧")?;
            if !same_bytes(still_old, Some(still.as_path())) {
                return Ok(still);
            }
            // 和旧画面一模一样 = 截到的还是旧文件那一帧。
            if attempt == SNAPSHOT_ATTEMPTS {
                // 最后一轮：素材可能就是两段完全一样的内容，这张就是答案。
                return Ok(still);
            }
            // 中间那些是废图，删掉再推一帧重试，否则每换一次片都会在
            // 临时目录里留下几张没用的 PNG。
            remove_temp(Some(still.as_path()));
        }
        unreachable!("循环里每一轮要么返回要么继续，最后一轮一定返回")
    }

    fn load_image(&mut self, path: &Path) -> Result<()> {
        // mpv 还在的话先让它退出：这个窗口要交给 D2D 交换链。
        if self.player.take().is_some() {
            log::info!("从视频切到图片：mpv 已退出，窗口交给图片渲染器");
            self.video = None;
        }

        match self.image.as_mut() {
            Some(view) => view.show(path, self.fade.map(into_view)),
            // 第一次换成图片：建渲染器。这一张不淡——没有"上一张"可以溶解。
            None => {
                self.image = Some(ImageView::new(self.hwnd, path, self.fit)?);
                Ok(())
            }
        }
    }

    fn load_video(&mut self, path: &Path) -> Result<()> {
        // 图片渲染器必须先放开窗口：两边都往同一个 HWND 呈现会打架。
        if self.image.take().is_some() {
            log::info!("从图片切到视频：图片渲染器已释放，窗口交给 mpv");
        }

        let source = VideoSource::from_path(path.to_path_buf());

        // 先试 `loadfile replace`：复用同一个 mpv 进程和已经建好的呈现上下文，
        // 切换几乎没有黑屏，也不用重新挂载。
        if let Some(current) = self.player.as_mut() {
            match current.load(&source) {
                Ok(()) => {
                    log::info!("已切换到 {}", source.display_name);
                    if let Some(report) = self.video.as_mut() {
                        report.file = path.to_path_buf();
                    }
                    return Ok(());
                }
                Err(err) => log::warn!("loadfile 切换失败，改为重启播放器：{err:#}"),
            }
        }

        // 重建之前先把旧的丢掉：它会发 quit 并关掉 Job Object，
        // 保证同一时刻只有一个 mpv 在渲染这个窗口。
        self.player = None;

        let mut rebuilt = self.options.clone();
        rebuilt.wid = self.hwnd;
        let started =
            MpvProcessPlayer::spawn(source, rebuilt).context("切换视频时启动播放器失败")?;
        log::info!("播放器已重启（pid {}）", started.pid());
        self.video = Some(VideoReport {
            file: path.to_path_buf(),
            mpv_pid: started.pid(),
            log_path: started.log_path().to_path_buf(),
        });
        self.player = Some(started);
        Ok(())
    }

    fn set_fit(&mut self, fit: WallpaperFit) -> Result<()> {
        self.fit = fit;
        match (self.image.as_mut(), self.player.as_mut()) {
            (Some(view), _) => view.set_fit(fit),
            (None, Some(player)) => player.set_fit(fit),
            (None, None) => Ok(()),
        }
    }
}

/// 删掉一张临时截图（只在它确实位于临时目录时才动手）。
///
/// 目标画面如果是**磁盘上的图片**，路径当然不在临时目录里，这个判断就是
/// 防手滑的保险：任何时候都不该因为"过渡结束"去删用户的壁纸文件。
fn remove_temp(file: Option<&Path>) {
    if let Some(file) = file {
        if file.starts_with(std::env::temp_dir()) {
            // 刚被 WIC 解码过的 PNG，文件句柄可能还没释放（D2D 的位图会
            // 短暂持有 WIC 源），这时删会报"另一个程序正在使用此文件"。
            // 多试几次即可——都是在临时目录里，删不掉也不影响用户。
            for attempt in 0..TEMP_DELETE_ATTEMPTS {
                if std::fs::remove_file(file).is_ok() {
                    return;
                }
                if attempt + 1 < TEMP_DELETE_ATTEMPTS {
                    std::thread::sleep(TEMP_DELETE_RETRY);
                }
            }
            log::debug!("临时截图暂时删不掉，留给系统清理：{}", file.display());
        }
    }
}

/// 配置里的过渡效果 → 渲染器认得的画法。
///
/// 两边刻意用两套类型：`Transition` 要能被序列化进配置文件、要能在界面上显示
/// 中文名；`Effect` 只描述"怎么画"。中间这一层映射是唯一的耦合点，
/// 以后加效果漏了这里，编译会直接报"match 不完整"。
fn effect_of(transition: Transition) -> Effect {
    match transition {
        // `None` 不该走到这里（调用方用 `Option<Fade>` 表达"不演"），
        // 真来了就按最保守的"只画新图"处理。
        Transition::None | Transition::Fade => Effect::Fade,
        Transition::Slide => Effect::Slide,
        Transition::Up => Effect::Up,
        Transition::Center => Effect::Reveal,
        Transition::Curtain => Effect::Curtain,
    }
}

/// `Fade` → 渲染器要的 `(效果, 时长)`。
fn into_view(fade: Fade) -> (Effect, Duration) {
    (effect_of(fade.effect), fade.duration)
}

/// 两个文件内容是否逐字节相同（任一缺失就当作不同）。
///
/// 用途只有一处：判断"新截的这一帧"是不是还在重复旧画面。图片解码后做比较
/// 要绕一大圈，直接比文件最省事——同一帧的 PNG 编码结果也是确定的。
fn same_bytes(left: Option<&Path>, right: Option<&Path>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => match (std::fs::read(left), std::fs::read(right)) {
            (Ok(left), Ok(right)) => left == right,
            _ => false,
        },
        _ => false,
    }
}

/// 把队列里的命令全部应用到当前渲染器上。
///
/// 在宿主线程执行（由 `WM_APP_COMMAND` 触发），所以可以直接碰渲染器。
/// 单条命令失败只记日志、不中断后续命令——用户连着点几下音量，
/// 不该因为中间一条失败就全部丢掉。
fn apply_commands(rx: &mpsc::Receiver<PlayerCommand>, renderers: &mut Renderers) {
    while let Ok(command) = rx.try_recv() {
        log::info!("收到播放命令：{}", command.label());
        match command {
            PlayerCommand::SetPaused(paused) => match renderers.player.as_mut() {
                Some(player) => {
                    if let Err(err) = player.set_paused(paused) {
                        log::warn!("暂停命令未生效：{err:#}");
                    }
                }
                // 图片是静止画面，没有"暂停"这回事。静默忽略，
                // 界面上那个按钮对图片壁纸本来就不该出现。
                None => log::debug!("当前是静态图片，忽略暂停命令"),
            },
            PlayerCommand::SetVolume(volume) => match renderers.player.as_mut() {
                Some(player) => {
                    if let Err(err) = player.set_volume(volume) {
                        log::warn!("音量命令未生效：{err:#}");
                    }
                }
                None => log::debug!("当前是静态图片，忽略音量命令"),
            },
            PlayerCommand::SetMuted(muted) => match renderers.player.as_mut() {
                Some(player) => {
                    if let Err(err) = player.set_muted(muted) {
                        log::warn!("静音命令未生效：{err:#}");
                    }
                }
                None => log::debug!("当前是静态图片，忽略静音命令"),
            },
            PlayerCommand::SetFit(fit) => {
                if let Err(err) = renderers.set_fit(fit) {
                    log::warn!("契合度未生效：{err:#}");
                }
            }
            PlayerCommand::Load { path, fade } => {
                renderers.fade = fade;
                if let Err(err) = renderers.load(&path) {
                    log::warn!("切换壁纸失败，画面保持原样：{err:#}");
                }
            }
        }
    }
}
