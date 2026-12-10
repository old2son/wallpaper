//! 播放器：mpv 子进程 + JSON IPC 控制通道。
//!
//! # 为什么是「外部 mpv 进程 + `--wid`」，不是链接 libmpv
//!
//! 三条理由，前两条是工程上的，第三条是本项目特有的：
//!
//! 1. **崩溃隔离**：mpv 遇到损坏文件、坏驱动会直接死。死的是子进程时，
//!    界面和壁纸层都还在，重新拉起即可；链接 libmpv 时一个段错误会把整个
//!    壁纸进程带走，桌面立刻退回白底。
//! 2. **不依赖 C 工具链**：不用配 `.lib`、不用校准 MSVC 版本。
//! 3. **呈现通道天然正确**：步骤 2 的实测结论是「只有 DXGI swapchain 能合成
//!    到桌面层，GDI 一律不可见」。而 mpv 的 `gpu` + `d3d11` 输出走的就是
//!    flip-model swapchain，用 `--wid` 嵌进来正好接上这条唯一可用的通道。
//!
//! 代价是多一个进程、多带一份 mpv 二进制。将来若要单文件分发，
//! 只需新增一个实现 [`Player`] 的 `LibMpvPlayer`，上层完全不用改。
//!
//! # 为什么控制走 IPC 而不是窗口消息/键盘模拟
//!
//! 只有 IPC 能**读到返回值**。「pause 设成功了吗」这种问题，键盘模拟永远
//! 答不出来；而壁纸场景下"界面显示已暂停、实际还在放"是明显的错误状态。
//! 另外 IPC 是 mpv 跨版本稳定的公开接口，比模拟按键可靠得多。

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use super::model::{PlaybackState, VideoSource, WallpaperFit};
use crate::platform::windows::job::JobObject;

/// mpv 从启动到 IPC 管道可用的等待上限。
///
/// 冷启动要加载 d3d11 驱动、解码器，实测数百毫秒。给 5 秒是留足首次
/// 运行（杀软扫描新 exe）的余量；真超时说明有问题，应该报错而不是干等。
const IPC_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// 退出时等待 mpv 正常收尾的时间，超时才硬杀。
const GRACEFUL_QUIT_TIMEOUT: Duration = Duration::from_millis(800);

/// 播放器抽象。
///
/// 存在的唯一理由是"将来可能换实现"：`--wid` 嵌入式 mpv 能满足当前需求，
/// 但如果要做单文件分发或更精细的帧同步，就要换成 libmpv 内嵌渲染。
/// 到那天只需新增一个实现，[`super::manager`] 与 UI 一行不用改。
pub trait Player {
    /// 切换视频，不重启进程。
    fn load(&mut self, source: &VideoSource) -> Result<()>;
    /// 暂停 / 恢复。
    fn set_paused(&mut self, paused: bool) -> Result<()>;
    /// 设置音量，0~100。
    fn set_volume(&mut self, volume: u8) -> Result<()>;
    /// 静音 / 取消静音。
    fn set_muted(&mut self, muted: bool) -> Result<()>;
    /// 设置画面契合度（填充 / 适应 / 拉伸 / 居中）。
    ///
    /// 只是几个运行时属性，不需要重新 load，也不会闪一下。
    fn set_fit(&mut self, fit: WallpaperFit) -> Result<()>;
    /// 当前播放状态。
    fn state(&self) -> PlaybackState;
    /// 进程是否还活着（mpv 可能已崩溃或被外部结束）。
    fn is_running(&mut self) -> bool;
}

/// 播放器的启动参数。
#[derive(Debug, Clone)]
pub struct PlayerOptions {
    /// 宿主窗口句柄。mpv 会把自己的输出窗口设成它的子窗口。
    ///
    /// 用 `isize` 而不是 `HWND`：这个结构体要能跨线程传递，
    /// 而 `HWND` 不实现 `Send`。
    pub wid: isize,
    /// 初始音量，0~100。
    ///
    /// 静音时也保留这个值：用户解除静音时应该回到他设定的音量，而不是从 0 开始。
    pub volume: u8,
    /// 初始是否静音。
    ///
    /// **出厂默认静音**：壁纸是启动即生效的常驻程序，第一次运行就突然出声
    /// 属于惊吓而不是功能。想听声音的用户在界面里手动解除。
    pub muted: bool,
    /// 启动后是否立即暂停。
    pub paused: bool,
    /// 无窗口模式：只用 `--vo=null --ao=null` 跑解码，不建渲染窗口。
    ///
    /// 两个用途：验证「这个文件到底能不能解码」，以及在没有窗口的场合
    /// 单独测试 IPC 控制通道。省掉 GPU 呈现路径，失败点更少。
    pub headless: bool,
    /// 画面怎么铺。对图片和视频一视同仁（两者都由 mpv 渲染）。
    pub fit: WallpaperFit,
}

impl PlayerOptions {
    /// 用默认值构造：音量 100、**默认静音**、立即播放、带窗口。
    pub fn new(wid: isize) -> Self {
        Self {
            wid,
            volume: 100,
            muted: true,
            paused: false,
            headless: false,
            fit: WallpaperFit::Fill,
        }
    }
}

/// 一个正在运行的 mpv 播放进程。
///
/// 生命周期即"这个视频在播"的时长。弃用时自动结束子进程——调用方不需要
/// （也不应该）记得手动清理，否则切换视频会累积多个 mpv 抢音频设备。
pub struct MpvProcessPlayer {
    child: Child,
    ipc: Option<MpvIpc>,
    /// 管道名，出错时用来说清是哪个实例。
    pipe_name: String,
    /// mpv 的日志文件，启动失败时读它的尾部拼进错误信息。
    log_path: PathBuf,
    source: VideoSource,
    state: PlaybackState,
    volume: u8,
    muted: bool,
    /// 当前契合度。换片后要重新下发一次——`loadfile` 之后 mpv 会按新文件的
    /// 尺寸重算视口，少数版本上 `panscan` 会被重置。
    fit: WallpaperFit,
    /// 截图序号：同一进程内每截一张 +1，用来生成互不覆盖的临时文件名。
    snapshots: u32,
    /// 绑着 mpv 的作业对象。
    ///
    /// 只要本进程还活着，这个句柄就活着；本进程无论怎么死（包括被
    /// Task Manager 强杀），内核都会关闭它，作业里的 mpv 随之被杀。
    /// 这是唯一能覆盖 `TerminateProcess` 的清理手段，`Drop` 做不到。
    ///
    /// 绑定失败时为 `None`：作业只是兜底，不该因为它失败就让壁纸不可用。
    _job: Option<JobObject>,
}

/// 判断一个路径其实是 mpv 的**输入源**而不是本地文件。
///
/// 用于测试：`av://lavfi:color=c=0xFF00FF:s=1920x1080` 这类源能让 mpv 输出
/// 确定的纯色，是"画面到底有没有合成到桌面上"最容易判定的验证手段。
/// 正常播放永远走本地文件，所以这个口子只认协议前缀，不放宽普通路径。
fn is_input_uri(path: &Path) -> bool {
    let text = path.to_string_lossy();
    text.starts_with("av://") || text.starts_with("lavfi://")
}

impl MpvProcessPlayer {
    /// 启动一个 mpv 实例，把画面嵌进 `options.wid` 指向的窗口。
    ///
    /// 返回时 IPC 已经连通（暂停/音量可以立即下发），但**视频还没解码完成**；
    /// 第一帧什么时候出现由 mpv 决定，不属于这里的职责。
    pub fn spawn(source: VideoSource, options: PlayerOptions) -> Result<Self> {
        if !source.path.is_file() && !is_input_uri(&source.path) {
            bail!("视频文件不存在：{}", source.path.display());
        }

        let mpv = locate_mpv()?;
        // 管道名带进程号，避免同时开两个实例（或用户手动开了一个 mpv）时串台。
        let pipe_name = format!("wallpaper-mpv-{}", std::process::id());
        let log_path = std::env::temp_dir().join("wallpaper-mpv.log");
        // 上一轮的日志要先删掉，否则失败时读到的是历史记录，会误导排查。
        let _ = std::fs::remove_file(&log_path);

        let args = build_args(&source.path, &options, &pipe_name, &log_path);

        let mut command = Command::new(&mpv);
        command
            .args(&args)
            // mpv 自己写日志文件，三个标准流都不用接管：
            // 接管了反而会因为没人读而把管道写满，mpv 卡住。
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        // 防止子进程弹出控制台窗口（mpv 是 GUI 子系统程序，但部分构建
        // 带调试控制台；加上这个标志后行为一致）。
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }

        let child = command.spawn().with_context(|| {
            format!(
                "启动 mpv 失败：{}\n提示：可以用环境变量 WB_MPV_PATH 指定 mpv.exe 的位置",
                mpv.display()
            )
        })?;

        // 子进程一创建就绑进作业，中间不插任何可能失败的步骤：
        // 否则会短暂存在一个"没有任何机制保护"的 mpv，恰好在这段时间崩溃
        // 就留下了孤儿进程。
        let pid = child.id();
        let job = match JobObject::new() {
            Ok(job) => match job.assign_pid(pid) {
                Ok(()) => Some(job),
                Err(err) => {
                    log::warn!(
                        "mpv（pid {pid}）未能加入 Job Object：主进程被强杀时可能残留该进程。{err:#}"
                    );
                    None
                }
            },
            Err(err) => {
                log::warn!("Job Object 创建失败：主进程被强杀时可能残留 mpv。{err:#}");
                None
            }
        };

        let mut player = Self {
            child,
            ipc: None,
            pipe_name,
            log_path,
            source,
            state: PlaybackState::Playing,
            volume: options.volume.min(100),
            muted: options.muted,
            fit: options.fit,
            snapshots: 0,
            _job: job,
        };

        // IPC 连不上通常意味着 mpv 已经退出了（参数错了、视频格式不支持）。
        // 这时必须把 mpv 的日志读出来，否则用户只看到"连接超时"，无从下手。
        match MpvIpc::connect(&player.pipe_name, IPC_CONNECT_TIMEOUT) {
            Ok(ipc) => {
                player.ipc = Some(ipc);
                log::info!(
                    "mpv 已启动（pid {}），IPC 管道 {} 已连通",
                    player.child.id(),
                    player.pipe_name
                );
            }
            Err(err) => {
                let tail = read_log_tail(&player.log_path, 12);
                let _ = player.child.kill();
                let _ = player.child.wait();
                if tail.is_empty() {
                    bail!("mpv 的 IPC 通道没建立起来：{err:#}");
                }
                bail!("mpv 的 IPC 通道没建立起来：{err:#}\n--- mpv 日志尾部 ---\n{tail}");
            }
        }

        // 初始暂停要在 IPC 连通后再下发一次：命令行里的 `--pause=yes` 对部分版本
        // 在 `--wid` 模式下不生效（窗口已建但 demuxer 还没就绪）。
        if options.paused {
            player.set_paused(true)?;
        }

        Ok(player)
    }

    /// 当前播放的视频。
    pub fn source(&self) -> &VideoSource {
        &self.source
    }

    /// 当前音量。
    pub fn volume(&self) -> u8 {
        self.volume
    }

    /// 当前是否静音。
    pub fn muted(&self) -> bool {
        self.muted
    }

    /// mpv 的日志文件路径，排查解码问题时可以直接看。
    pub fn log_path(&self) -> &Path {
        &self.log_path
    }

    /// 向 mpv 查询一个属性当前的真实值。
    ///
    /// 故意不用 `self.muted` / `self.volume` 这些镜像字段来回答界面：
    /// 镜像只反映"我们发过什么命令"，而 mpv 可能因为别的原因改过它
    /// （文件自带的音轨信息、外挂脚本、甚至用户的快捷键）。界面要显示的
    /// 是 mpv 现在的状态，不是我们的记忆。
    pub fn query_property(&mut self, name: &str) -> Result<Value> {
        self.ipc()?
            .request(vec![json!("get_property"), json!(name)])
            .with_context(|| format!("查询 mpv 属性 `{name}` 失败"))
    }

    /// 把**当前正在显示的那一帧**写成一张 PNG，返回文件路径。
    ///
    /// 视频换片时用它给旧画面留影：mpv 的画面在我们进程之外，我们看不到那些
    /// 像素，唯一能拿到的途径就是让它自己截一张。截出来的是视频原始帧
    /// （`video` 标志，不带字幕/OSD），所以后续缩放由 D2D 按契合度做。
    ///
    /// 截图是**异步**的：mpv 把活儿丢给视频输出线程，命令立刻返回 success，
    /// 文件要等下一帧渲染完才出现，所以这里轮询到文件写完为止（最多 `timeout`）。
    /// 超时不算错误值，只是返回 `None` —— 调用方按"没有旧画面"降级处理。
    pub fn snapshot(&mut self, dir: &Path, timeout: Duration) -> Result<Option<PathBuf>> {
        // 文件名带自增序号：同一次换片里要截两张（旧帧 + 新帧），
        // 用 pid 当唯一名会让第二张覆盖第一张，字节比较之类的判断全失效。
        self.snapshots += 1;
        let dest = dir.join(format!(
            "test-wallpaper-frame-{}-{}.png",
            self.child.id(),
            self.snapshots
        ));
        let _ = std::fs::remove_file(&dest);

        // `video` = 只要视频画面，不含字幕和 OSD。暂停时也照样能取到
        // 视频链路上的最后一帧，不依赖窗口重绘。
        let flags = "video";
        let deadline = Instant::now() + timeout;
        // 刚 `loadfile` 完的瞬间 mpv 可能还没有可用帧，这时它会**拒绝**这条命令
        // （"error running command"）。所以这里重试，而不是一次失败就放弃。
        let mut requested = false;
        loop {
            if !requested {
                match self.ipc()?.send(vec![
                    json!("screenshot-to-file"),
                    json!(dest.to_string_lossy()),
                    json!(flags),
                ]) {
                    Ok(()) => requested = true,
                    Err(err) => {
                        if Instant::now() >= deadline {
                            return Err(err).context("请求 mpv 截取当前帧失败");
                        }
                        std::thread::sleep(Duration::from_millis(30));
                        continue;
                    }
                }
            }

            // 文件出现且大小稳定 = 写完了。PNG 有尾部 IEND，但检查末尾字节
            // 需要一直读文件，这里用"大小连续两次相同"更省事也更通用。
            if let Ok(first) = std::fs::metadata(&dest) {
                let len = first.len();
                if len > 0 {
                    std::thread::sleep(Duration::from_millis(10));
                    if std::fs::metadata(&dest).is_ok_and(|m| m.len() == len) {
                        return Ok(Some(dest));
                    }
                }
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// 前进一帧（保持暂停）。
    ///
    /// 暂停态下 mpv 不会主动推进画面：`loadfile replace` 之后它很可能还留着
    /// **上一个文件**的最后一帧。想拿到新文件的首帧，就得显式推一帧出去。
    pub fn frame_step(&mut self) -> Result<()> {
        self.ipc()?
            .send(vec![json!("frame-step")])
            .context("让 mpv 前进一帧失败")
    }

    /// 等到 `path` 真的成为"当前文件"。
    ///
    /// `loadfile replace` 是异步的：命令返回成功只说明收到了，切换文件、解复用、
    /// 解出第一帧都要再等一会儿。这段时间里 `screenshot` 拿到的还是**上一个**
    /// 文件的画面——如果不等，定格溶解的第二张就会莫名其妙是旧视频。
    pub fn wait_loaded(&mut self, path: &Path, timeout: Duration) -> Result<()> {
        // mpv 的 `path` 返回的是它自己解析过的路径：我们发过去的是相对路径
        // （`.verify/vb.mp4`），它回的是绝对路径，字符串直接比对永远不相等。
        // 所以两边都先规范化再比，规范化失败的退化成"原样比"。
        let target = std::fs::canonicalize(path).ok();
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(Value::String(current)) = self.query_property("path") {
                let current = PathBuf::from(current);
                let same = match (&target, std::fs::canonicalize(&current).ok()) {
                    (Some(left), Some(right)) => *left == right,
                    _ => current == path,
                };
                if same {
                    return Ok(());
                }
            }
            if Instant::now() >= deadline {
                bail!("mpv 在 {timeout:?} 内没有切到 {}", path.display());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// 等到 mpv 真的能出画：视频输出就绪、且已经解出第一帧。
    ///
    /// 只用于**启动时**决定宿主窗口何时露脸。判据是两个属性而不是"进程活着"：
    /// `--wid` 模式下 mpv 可能已经起来几百毫秒而窗口里还什么都没有，这时让窗口
    /// 显示出来就是一片黑。
    ///
    /// - `vo-configured`：视频输出是否已就绪（能把画面画进那个子窗口）；
    /// - `video-params/w`：当前帧的宽度，为 0 说明还没有解出帧。
    ///
    /// 超时返回错误，调用方按"照常显示"降级——卡着不显示比黑一帧糟得多。
    pub fn wait_first_frame(&mut self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let vo_ready = matches!(self.query_property("vo-configured"), Ok(Value::Bool(true)));
            let sized = matches!(
                self.query_property("video-params/w"),
                Ok(Value::Number(width)) if width.as_i64().unwrap_or(0) > 0
            );
            if vo_ready && sized {
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!(
                    "mpv 在 {timeout:?} 内没有吐出第一帧\
                     （视频输出就绪={vo_ready}，已解出帧={sized}）"
                );
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    /// mpv 的进程号，用于在任务管理器里定位这个实例。
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    fn ipc(&mut self) -> Result<&mut MpvIpc> {
        match &mut self.ipc {
            Some(ipc) => Ok(ipc),
            None => bail!("IPC 通道尚未建立"),
        }
    }
}

impl Player for MpvProcessPlayer {
    fn load(&mut self, source: &VideoSource) -> Result<()> {
        if !source.path.is_file() && !is_input_uri(&source.path) {
            bail!("视频文件不存在：{}", source.path.display());
        }
        // 第三个参数 `replace` 表示"替换播放列表并立即播放"，
        // 不加的话会追加到列表末尾（表现为画面不变）。
        let path = source.path.to_string_lossy().into_owned();
        self.ipc()?
            .send(vec![json!("loadfile"), json!(path), json!("replace")])
            .with_context(|| format!("切换视频失败：{}", source.display_name))?;
        self.source = source.clone();
        self.state = PlaybackState::Playing;
        // 换片后重新下发一次：新素材的宽高比可能完全不同，`panscan` 的裁剪量
        // 由 mpv 按新尺寸重算，但个别版本会把属性重置回默认。
        self.set_fit(self.fit)?;
        Ok(())
    }

    fn set_paused(&mut self, paused: bool) -> Result<()> {
        self.ipc()?
            .send(vec![json!("set_property"), json!("pause"), json!(paused)])
            .context("设置暂停状态失败")?;
        self.state = if paused {
            PlaybackState::Paused
        } else {
            PlaybackState::Playing
        };
        Ok(())
    }

    fn set_volume(&mut self, volume: u8) -> Result<()> {
        let volume = volume.min(100);
        self.ipc()?
            .send(vec![json!("set_property"), json!("volume"), json!(volume)])
            .context("设置音量失败")?;
        self.volume = volume;
        Ok(())
    }

    fn set_muted(&mut self, muted: bool) -> Result<()> {
        self.ipc()?
            .send(vec![json!("set_property"), json!("mute"), json!(muted)])
            .context("设置静音失败")?;
        self.muted = muted;
        Ok(())
    }

    fn set_fit(&mut self, fit: WallpaperFit) -> Result<()> {
        // 三个属性一次发完。它们都是"下次重绘就生效"的运行时属性：
        // 不重新 load、不重建窗口，所以切换是瞬时的。
        for (name, value) in fit.mpv_props() {
            self.ipc()?
                .send(vec![json!("set_property"), json!(name), json!(value)])
                .with_context(|| format!("设置画面适配 `{name}={value}` 失败"))?;
        }
        self.fit = fit;
        Ok(())
    }

    fn state(&self) -> PlaybackState {
        self.state
    }

    fn is_running(&mut self) -> bool {
        // try_wait 返回 Ok(None) 表示还在跑；Ok(Some) 表示已退出；
        // Err 说明句柄坏了，也不该再当成在跑。
        matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for MpvProcessPlayer {
    fn drop(&mut self) {
        // 先温和退出：`quit` 会让 mpv 正常释放 D3D 设备和音频设备。
        // 直接 kill 偶尔会留下音频设备占用（表现为切歌后没声音），
        // 这对壁纸软件是"下次启动才发现的怪问题"，不值得省这几百毫秒。
        if let Some(ipc) = &mut self.ipc {
            let _ = ipc.send(vec![json!("quit")]);
        }

        let deadline = Instant::now() + GRACEFUL_QUIT_TIMEOUT;
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                _ => break,
            }
        }

        // 正常退不掉才硬杀。注意 kill 之后必须 wait，否则会留下僵尸进程；
        // Windows 上僵尸 mpv 依然占着音频设备。
        let _ = self.child.kill();
        let _ = self.child.wait();
        log::warn!("mpv（{}）未在超时内退出，已强制结束", self.pipe_name);
    }
}

/// mpv 的 JSON IPC 客户端。
///
/// 同一条管道既是命令入口也是事件出口，所以必须按 `request_id` 匹配响应；
/// 直接把读到的第一行当结果，会在 mpv 恰好推送事件时拿到错误答案。
struct MpvIpc {
    writer: File,
    reader: BufReader<File>,
    next_id: u64,
}

impl MpvIpc {
    /// 连上 mpv 的命名管道，带重试。
    ///
    /// 管道是 mpv 启动后才创建的，所以"打不开"在这个阶段是正常现象，
    /// 只有**超时**才是真的失败。
    fn connect(pipe_name: &str, timeout: Duration) -> Result<Self> {
        let path = format!(r"\\.\pipe\{pipe_name}");
        let deadline = Instant::now() + timeout;

        loop {
            match OpenOptions::new().read(true).write(true).open(&path) {
                Ok(file) => {
                    let reader = BufReader::new(file.try_clone().context("复制 IPC 管道句柄失败")?);
                    return Ok(Self {
                        writer: file,
                        reader,
                        next_id: 0,
                    });
                }
                Err(err) => {
                    if Instant::now() >= deadline {
                        bail!("连接 {path} 超时（{timeout:?}）：{err}");
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }

    /// 发一条命令并等到它被确认执行。
    ///
    /// 返回 `Err` 表示 mpv **明确拒绝**了这条命令（例如属性名拼错），
    /// 不是"没收到回复"——没回复会一直等到管道断开。
    fn send(&mut self, command: Vec<Value>) -> Result<()> {
        self.request(command).map(|_| ())
    }

    /// 发一条命令，返回 mpv 响应里的 `data`。
    ///
    /// 和 [`Self::send`] 分开的原因：控制类命令只关心"成不成"，
    /// 但查询类命令（`get_property`）的答案在 `data` 里，
    /// 丢掉它就只能靠我们自己记的镜像值猜 mpv 现在到底什么状态。
    fn request(&mut self, command: Vec<Value>) -> Result<Value> {
        self.next_id += 1;
        let request_id = self.next_id;

        let mut line = serde_json::to_string(&json!({
            "command": command,
            "request_id": request_id,
        }))
        .context("序列化 IPC 命令失败")?;
        line.push('\n');

        self.writer
            .write_all(line.as_bytes())
            .context("写入 IPC 命令失败")?;
        self.writer.flush().context("刷新 IPC 管道失败")?;

        loop {
            let mut buf = String::new();
            let read = self
                .reader
                .read_line(&mut buf)
                .context("读取 IPC 响应失败")?;
            if read == 0 {
                bail!("mpv 的 IPC 管道已关闭（进程可能已退出）");
            }
            // mpv 会往同一条管道推送事件行（`{"event":...}`），跳过它们。
            let Ok(value) = serde_json::from_str::<Value>(&buf) else {
                continue;
            };
            if value.get("request_id").and_then(Value::as_u64) != Some(request_id) {
                continue;
            }
            return match value.get("error").and_then(Value::as_str) {
                Some("success") => Ok(value.get("data").cloned().unwrap_or(Value::Null)),
                Some(other) => bail!("mpv 拒绝执行命令（{other}）"),
                None => bail!("mpv 的响应缺少 error 字段"),
            };
        }
    }
}

/// 定位 mpv.exe。
///
/// 顺序刻意从"最明确"到"最模糊"：显式环境变量 → 可执行文件旁边 →
/// 项目的 `vendor/mpv` → PATH。这样开发时用项目自带的版本，
/// 装到别处也能跑，而环境变量始终能一票覆盖。
pub fn locate_mpv() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("WB_MPV_PATH") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Ok(path);
        }
        // 显式指定了却不存在，不能悄悄退到别的版本——用户会以为是自己那份在跑。
        bail!("WB_MPV_PATH 指向的文件不存在：{}", path.display());
    }

    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf));

    if let Some(dir) = &exe_dir {
        for candidate in [
            dir.join("mpv.exe"),
            dir.join("vendor").join("mpv").join("mpv.exe"),
        ] {
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
        // 开发时 exe 在 target/debug 下，项目根在上面几层。
        let mut current = dir.as_path();
        for _ in 0..4 {
            let Some(parent) = current.parent() else {
                break;
            };
            let candidate = parent.join("vendor").join("mpv").join("mpv.exe");
            if candidate.is_file() {
                return Ok(candidate);
            }
            current = parent;
        }
    }

    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join("mpv.exe");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }

    bail!(
        "没找到 mpv.exe。\n\
         办法一：把 mpv 解压到项目的 vendor/mpv/ 目录（最终路径 .../vendor/mpv/mpv.exe）\n\
         办法二：设置环境变量 WB_MPV_PATH 指向任意位置的 mpv.exe\n\
         办法三：把 mpv.exe 放进系统 PATH"
    )
}

/// 组装 mpv 命令行。
///
/// 每一条参数都是必需的，删任何一条都会引出一个具体问题，注释里写明了原因。
fn build_args(
    file: &Path,
    options: &PlayerOptions,
    pipe_name: &str,
    log_path: &Path,
) -> Vec<String> {
    // 共用部分：配置隔离、日志、循环、无控制栏、IPC。
    let mut args = vec![
        // ── 隔离用户配置 ──
        // 完全忽略用户的 mpv.conf：壁纸需要可复现的固定行为。用户的配置
        // 可能改过 `vo`，那会直接让挂载失效，而症状是"画面看不见"，
        // 极难联想到是配置文件引起的。
        "--no-config".to_string(),
        // 不向控制台输出（日志走 --log-file），也不读键盘输入。
        "--no-terminal".to_string(),
        "--msg-level=all=warn".to_string(),
        format!("--log-file={}", log_path.display()),
        // ── 播放行为 ──
        // 单文件无限循环，这是动态壁纸的基本要求。
        "--loop-file=inf".to_string(),
        // 静态图在 mpv 眼里是"只有 1 帧的流"，默认显示 1 秒就结束（画面变黑）。
        // `inf` 让它一直停在那一帧；配合 `--loop-file=inf` 也不会反复重解码。
        "--image-display-duration=inf".to_string(),
        // ── 无控制栏 ──
        // 壁纸层里没有任何鼠标交互，OSC/OSD/边框全部关掉。
        "--no-osc".to_string(),
        "--no-osd-bar".to_string(),
        "--osd-level=0".to_string(),
        "--no-border".to_string(),
        "--no-window-dragging".to_string(),
        // 不接管键盘：桌面层的按键应该留给别的程序，接管了会吞掉输入。
        "--no-input-default-bindings".to_string(),
        // ── 别阻止系统空闲 ──
        // mpv **默认 `stop-screensaver=yes`**：播放期间它持续持有
        // `SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED)`，
        // 系统因此永远不认为"屏幕闲着"——**屏保永远不会触发，显示器也不会休眠**。
        // 对一次性播放器这是合理默认（看电影时别黑屏），但动态壁纸是**永远在播**
        // 的，等于把这个副作用无限放大。这样写死成 no，空闲判定重新交还系统。
        "--stop-screensaver=no".to_string(),
        format!("--input-ipc-server=\\\\.\\pipe\\{pipe_name}"),
        // 不要自动加载同名字幕。
        "--no-sub-auto".to_string(),
        // ── 音频初始状态 ──
        format!("--volume={}", options.volume.min(100)),
        format!("--mute={}", if options.muted { "yes" } else { "no" }),
        // 命令行这里先设一次，IPC 连通后还会再设一次（原因见 spawn）。
        format!("--pause={}", if options.paused { "yes" } else { "no" }),
    ];

    if options.headless {
        // 无窗口模式：丢掉整条 GPU 呈现路径，只保留解码 + 音频 + IPC。
        args.push("--vo=null".to_string());
        args.push("--ao=null".to_string());
    } else {
        args.push(format!("--wid={}", options.wid));
        // 即使还没解出第一帧也先把子窗口建出来，避免"黑一下再出画面"。
        args.push("--force-window=yes".to_string());
        // ── 呈现通道（最关键的一段） ──
        // 步骤 2 实测结论：只有 DXGI flip-model swapchain 的画面能合成到
        // 桌面层，GDI 一律不可见。所以这里必须钉死 d3d11 上下文，
        // 不能让 mpv 自己 `auto` 选到 OpenGL（嵌入模式下它会退到 GDI 呈现）。
        args.push("--vo=gpu".to_string());
        args.push("--gpu-api=d3d11".to_string());
        args.push("--gpu-context=d3d11".to_string());
        // 硬解失败时回退软解，而不是直接报错退出。
        args.push("--hwdec=auto-safe".to_string());
        // 按系统 ICC 配置做色彩管理。图片现在也走这条渲染路径，不加的话
        // 广色域屏上会和原本用系统接口画的那张图偏色。
        args.push("--icc-profile-auto".to_string());
        // ── 画面适配 ──
        // 映射表只有一份（[`WallpaperFit::mpv_props`]），命令行和 IPC 共用，
        // 免得"启动时一种铺法、之后改了又一种"。
        //
        // 默认的「填充」= 等比放大到铺满 + 裁掉溢出。这是壁纸的合理取舍：
        // 竖屏素材在 16:9 屏幕上留两条黑边，比裁掉一点画面更像"程序出错"。
        for (name, value) in options.fit.mpv_props() {
            args.push(format!("--{name}={value}"));
        }
    }

    args.push(file.to_string_lossy().into_owned());
    args
}

/// 读日志文件的尾部若干行，用于把 mpv 的失败原因拼进错误信息。
fn read_log_tail(path: &Path, lines: usize) -> String {
    let Ok(content) = std::fs::read_to_string(path) else {
        return String::new();
    };
    let all: Vec<&str> = content.lines().collect();
    let start = all.len().saturating_sub(lines);
    all[start..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_options() -> PlayerOptions {
        PlayerOptions {
            wid: 0x1234,
            volume: 65,
            muted: true,
            paused: true,
            headless: false,
            fit: WallpaperFit::Fill,
        }
    }

    #[test]
    fn 命令行必须固定_d3d11_呈现通道() {
        let args = build_args(
            Path::new(r"D:\v\a.mp4"),
            &sample_options(),
            "pipe-x",
            Path::new(r"C:\temp\a.log"),
        );
        // 这三条是"画面能不能出现在桌面上"的分水岭，任何一条被改成 auto
        // 都会让 mpv 可能退到 GDI/OpenGL 输出，症状是窗口属性全对但看不见。
        assert!(args.iter().any(|a| a == "--vo=gpu"));
        assert!(args.iter().any(|a| a == "--gpu-api=d3d11"));
        assert!(args.iter().any(|a| a == "--gpu-context=d3d11"));
    }

    #[test]
    fn 默认静音但保留音量() {
        // 产品决策：壁纸是常驻程序，第一次运行就出声属于惊吓。
        // 但音量值要保留 100，不是为了马上出声，而是用户解除静音时
        // 应该回到正常音量，而不是从一个听不见的 0 开始。
        let options = PlayerOptions::new(0);
        assert!(options.muted, "默认必须静音");
        assert_eq!(options.volume, 100, "静音不等于把音量调成 0");
        assert!(!options.paused, "静音不该顺带停住画面");
    }

    #[test]
    fn 静态图默认一直显示而不是一秒就黑() {
        // 少了这条，静态图在 mpv 里只显示 1 秒就结束，桌面变成黑底。
        let args = build_args(
            Path::new("a.jpg"),
            &sample_options(),
            "p",
            Path::new("l.log"),
        );
        assert!(
            args.iter().any(|a| a == "--image-display-duration=inf"),
            "静态图必须常驻"
        );
    }

    #[test]
    fn 契合度真的被写进命令行() {
        for (fit, expected) in [
            (WallpaperFit::Fill, "--panscan=1.0"),
            (WallpaperFit::Fit, "--panscan=0"),
            (WallpaperFit::Stretch, "--keepaspect=no"),
            (WallpaperFit::Center, "--video-unscaled=yes"),
        ] {
            let mut options = sample_options();
            options.fit = fit;
            let args = build_args(Path::new("a.jpg"), &options, "p", Path::new("l.log"));
            assert!(
                args.iter().any(|a| a == expected),
                "{} 应带上 {expected}",
                fit.label()
            );
        }
    }

    #[test]
    fn 画面填满屏幕并裁掉溢出部分() {
        let args = build_args(
            Path::new("a.mp4"),
            &sample_options(),
            "p",
            Path::new("l.log"),
        );
        assert!(
            args.iter().any(|a| a == "--panscan=1.0"),
            "必须是填满裁剪（panscan=1.0），0 会在竖屏素材两侧留黑边"
        );
        assert!(
            args.iter().any(|a| a == "--keepaspect=yes"),
            "裁剪的前提是等比放大，关掉比例约束会把画面拉变形"
        );
    }

    #[test]
    fn 命令行忽略用户配置且无控制栏() {
        let args = build_args(
            Path::new("a.mp4"),
            &sample_options(),
            "p",
            Path::new("l.log"),
        );
        for required in [
            "--no-config",
            "--no-osc",
            "--no-border",
            "--no-input-default-bindings",
            // 少了这条，播放期间系统永远判定"屏幕在用"，屏保根本不会触发。
            "--stop-screensaver=no",
        ] {
            assert!(args.iter().any(|a| a == required), "缺少参数 {required}");
        }
    }

    #[test]
    fn 命令行末尾才是文件路径() {
        let args = build_args(
            Path::new(r"D:\带 空格\视频.mp4"),
            &sample_options(),
            "p",
            Path::new("l.log"),
        );
        // mpv 的选项解析要求选项在前、文件在后；顺序错了会把路径当成选项。
        assert_eq!(args.last().unwrap(), r"D:\带 空格\视频.mp4");
        assert!(args[..args.len() - 1].iter().all(|a| a.starts_with('-')));
    }

    #[test]
    fn 嵌入句柄与初始音量静音都进了命令行() {
        let args = build_args(
            Path::new("a.mp4"),
            &sample_options(),
            "pipe-abc",
            Path::new("l.log"),
        );
        assert!(args.iter().any(|a| a == "--wid=4660"), "0x1234 = 4660");
        assert!(args.iter().any(|a| a == "--volume=65"));
        assert!(args.iter().any(|a| a == "--mute=yes"));
        assert!(args
            .iter()
            .any(|a| a == r"--input-ipc-server=\\.\pipe\pipe-abc"));
    }

    #[test]
    fn 音量超过一百会被压到一百() {
        let mut options = sample_options();
        options.volume = 250;
        let args = build_args(Path::new("a.mp4"), &options, "p", Path::new("l.log"));
        assert!(args.iter().any(|a| a == "--volume=100"));
    }

    #[test]
    fn 日志尾部只取最后几行() {
        let dir = std::env::temp_dir().join(format!("wp-player-log-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("建目录");
        let path = dir.join("a.log");
        std::fs::write(&path, "1\n2\n3\n4\n5\n").expect("写日志");

        let tail = read_log_tail(&path, 2);
        assert_eq!(tail, "4\n5");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 日志文件不存在时返回空串而不是报错() {
        // 这个函数是在"已经出错了"的路径上调用，它自己不能再炸。
        assert_eq!(read_log_tail(Path::new(r"Z:\never\exists.log"), 5), "");
    }

    #[test]
    fn 无窗口模式不建窗口也不走_gpu_路径() {
        let mut options = sample_options();
        options.headless = true;
        let args = build_args(Path::new("a.mp4"), &options, "p", Path::new("l.log"));
        assert!(args.iter().any(|a| a == "--vo=null"));
        assert!(args.iter().any(|a| a == "--ao=null"));
        // headless 下这几个必须消失：留着 wid 会让 mpv 去建一个不存在的窗口。
        assert!(!args.iter().any(|a| a.starts_with("--wid=")));
        assert!(!args.iter().any(|a| a == "--vo=gpu"));
    }
}
