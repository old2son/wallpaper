//! 屏保模式：用户离开后，把壁纸素材铺满整个屏幕播放。
//!
//! # 它和桌面壁纸是什么关系
//!
//! 同一个渲染栈，两个出口：
//! - 桌面壁纸：窗口挂进 `WorkerW`，待在图标**下面**；
//! - 屏保：不挂载，全屏 + 置顶，压住任务栏和一切窗口。
//!
//! 素材、过渡、播放器完全复用，差别只在窗口怎么摆、以及"什么时候结束"。
//!
//! # 结束时谁说了算
//!
//! 屏保的退出条件只有"用户有输入"（见 [`crate::platform::windows::screensaver`]）。
//! 系统检测到输入后确实会结束屏保进程，但它走的是强制终止——mpv 子进程靠
//! `Job Object` 兜底回收（[`crate::platform::windows::job`]）。我们主动检测
//! 输入并走正常退出路径，是为了让画面干净收尾，而不是留下一帧定格。
//!
//! # 为什么**不**用常驻的 `Service`
//!
//! 服务层带着界面唤醒器、托盘、轮播线程，是给"长期驻留"设计的。屏保是一个
//! 短命进程：进来、放、退出。这里只读一次配置、起一个宿主、自己按间隔换片，
//! 几千行服务代码一行都不牵扯，退出时也没有线程要收。

use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};

use crate::platform::windows::screensaver::{self, InputWatch, DEFAULT_TOLERANCE};
use crate::platform::windows::single_instance::{self, Acquired};
use crate::platform::windows::window::{
    Backdrop, VideoConfig, WindowConfig, WindowContent, WindowMode,
};
use crate::storage::config::config_path;
use crate::storage::Config;
use crate::wallpaper::command::PlayerCommand;
use crate::wallpaper::host::WallpaperHost;
use crate::wallpaper::model::{classify, WallpaperKind};

/// 屏保进程的互斥量名字。
///
/// 必须和常驻壁纸用的那个（`Local\test-wallpaper-single-instance`）区分开：
/// 用户离开时壁纸通常还开着，共用名字会让屏保一启动就判定"已有实例"然后
/// 静默退出——屏幕上什么都不会发生，也没有任何提示。
const MUTEX_NAME: &str = r"Local\test-wallpaper-screensaver";

/// 主循环检查输入的间隔。
///
/// 100ms 比人眼能察觉的延迟还短，同时把 256 次按键查询的开销摊到几乎为零。
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// 进入屏保并一直播放，直到有输入（或到达调试时长上限）。
///
/// `tolerance`：鼠标位移超过多少像素算"用户回来了"。
/// `limit`：调试用的自动退出时长；真实屏保传 `None`。
pub fn run(tolerance: i32, limit: Option<Duration>) -> Result<()> {
    // 互斥量活到函数结束：`_instance` 一放，下次进入屏保立刻能拿到。
    let _instance = match single_instance::acquire_named(MUTEX_NAME)? {
        Acquired::Owner(guard) => guard,
        Acquired::AlreadyRunning => {
            log::info!("屏保已经在运行，本次启动直接退出");
            return Ok(());
        }
    };

    let config = load_config();
    let playlist = playlist(&config);
    if playlist.is_empty() {
        bail!("没有可播放的素材：请先在壁纸界面里设置壁纸，或给轮播加上素材");
    }

    // 监视器要在**建窗之前**就位。等首帧最多要 3 秒（mpv 冷启动实测 0.5～2.3 秒），
    // 这段时间窗口还没露脸、屏幕上还是桌面；如果监视器晚于建窗才创建，用户在这
    // 期间动鼠标就会被当成"进入屏保时的初始位置"，之后怎么动都不退出——表现为
    // 光标已经藏了、画面出来了、却怎么碰都不走。
    let mut watch = InputWatch::new(tolerance.max(DEFAULT_TOLERANCE));

    // 这一段是"切进屏保"的观感来源：起窗口、解码第一帧、mpv 起播。
    // 图片是同步呈现的，视频要等 mpv 起播，这段时间屏幕上还是桌面。
    let started = Instant::now();
    let mut host = WallpaperHost::start(window_config(&playlist[0]), config.image_fit)?;
    log::info!("屏保首帧已就绪，用时 {} ms", started.elapsed().as_millis());

    // 光标放到画面**真的出现之后**才藏。等首帧这段时间屏幕上还是桌面，
    // 提前把指针藏掉会让人以为系统卡住了——用户看到的应该是"桌面 → 画面"，
    // 而不是"桌面 + 鼠标消失 → 画面"。
    //
    // 仍然是 RAII：从这里到函数结束的所有退出路径（含 `?` 和 panic）都会恢复。
    let _cursor = CursorGuard::hide();

    let interval = Duration::from_secs(config.slideshow.interval_secs as u64);
    let fade = config.slideshow.fade();
    let deadline = limit.map(|span| Instant::now() + span);
    let mut index = 0usize;
    let mut next = Instant::now() + interval;

    loop {
        if watch.poll() {
            log::info!("检测到用户输入，屏保退出");
            break;
        }
        if deadline.is_some_and(|at| Instant::now() >= at) {
            log::info!("到达调试时长上限，屏保退出");
            break;
        }
        if playlist.len() > 1 && Instant::now() >= next {
            index = (index + 1) % playlist.len();
            // 换片失败不该让屏保退出：一张坏图不值得把整个画面黑掉，
            // 记一条日志继续放当前这张。
            if let Err(err) = host.send_command(PlayerCommand::Load {
                path: playlist[index].clone(),
                fade,
            }) {
                log::error!("屏保换片失败（{}）：{err:#}", playlist[index].display());
            }
            next = Instant::now() + interval;
        }
        thread::sleep(POLL_INTERVAL);
    }

    // 正常退出：关窗口、等宿主线程收尾。mpv 由宿主的 Drop 发 `quit` 再兜底 kill。
    host.close()?;
    log::info!("屏保已退出");
    Ok(())
}

/// 读配置。读失败时退回默认值并继续——屏保是"用户不在场"的场景，
/// 弹错误框没人看得见，留在日志里比什么都强。
fn load_config() -> Config {
    match config_path().and_then(|path| Config::load(&path)) {
        Ok(config) => config,
        Err(err) => {
            log::error!("读取壁纸配置失败，屏保按默认设置运行：{err:#}");
            Config::default()
        }
    }
}

/// 屏保要放的素材清单。
///
/// 优先级：轮播清单（用户亲手排过序的那一份）→ 当前视频 → 当前图片。
/// 清单优先而不是"总放当前壁纸"，是因为用户既然排了轮播，屏保里就该看到
/// 那一串；清单为空时退回当前壁纸，至少不会在用户离开后给一块黑屏。
fn playlist(config: &Config) -> Vec<PathBuf> {
    let items: Vec<PathBuf> = config
        .slideshow
        .items
        .iter()
        .filter(|path| usable(path))
        .cloned()
        .collect();
    if !items.is_empty() {
        return items;
    }

    for path in [config.video_path.as_ref(), config.image_path.as_ref()]
        .into_iter()
        .flatten()
    {
        if usable(path) {
            return vec![path.clone()];
        }
    }
    Vec::new()
}

/// 这个文件现在还能播吗。
///
/// 每次进入屏保都重新检查，不缓存：用户可能删掉、改名或拔掉移动硬盘，
/// 屏保启动时拿一个不存在的路径去解码，结果就是一块黑屏加一条没人看的日志。
fn usable(path: &Path) -> bool {
    path.is_file() && classify(path).is_some()
}

/// 由素材路径决定用哪条渲染路径。
fn content_of(path: &Path) -> WindowContent {
    match classify(path) {
        Some(WallpaperKind::Image) => WindowContent::Image(path.to_path_buf()),
        _ => WindowContent::Video(VideoConfig {
            path: path.to_path_buf(),
            // 屏保不出声：用户已经离开，突然响起来只会吓人一跳。
            volume: 0,
            muted: true,
        }),
    }
}

/// 屏保窗口的配置。
fn window_config(path: &Path) -> WindowConfig {
    WindowConfig {
        mode: WindowMode::Fullscreen,
        // 屏保不给自己设上限：它该由输入或系统来结束，自己到点关掉就不是屏保了。
        auto_close: None,
        // 关键：**不挂载**。屏保是压在最前面的顶层窗口，不是桌面图层。
        mount: None,
        content: Some(content_of(path)),
        // 点击由输入监视统一处理。窗口层自己关掉会绕过 `host.close()`，
        // 留下没有主人的 mpv 和一份没来得及恢复的光标状态。
        close_on_click: false,
        // 盖住任务栏和一切置顶窗口；屏保的定义就是"屏幕上只剩画面"。
        topmost: true,
        // 屏保最怕"先一屏棋盘格、再跳成画面"：用户从桌面切过来，第一眼就是
        // 这块格子。所以铺纯黑，并且等第一帧真的出来了才显示窗口。
        backdrop: Backdrop::Black,
        show_when_ready: true,
    }
}

/// 隐藏光标，离开作用域时恢复。
struct CursorGuard;

impl CursorGuard {
    fn hide() -> Self {
        screensaver::hide_cursor();
        Self
    }
}

impl Drop for CursorGuard {
    fn drop(&mut self) {
        screensaver::restore_cursor();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    use crate::wallpaper::slideshow::Slideshow;

    /// 造一个临时目录，返回 (目录, 里面一个 png 路径, 一个 mp4 路径)。
    fn fixture(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("test-wallpaper-scr-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("创建临时目录");
        let png = dir.join("a.png");
        let mp4 = dir.join("b.mp4");
        fs::write(&png, b"png").expect("写图片占位");
        fs::write(&mp4, b"mp4").expect("写视频占位");
        (dir, png, mp4)
    }

    /// 组一份只关心路径字段的配置。
    fn config_of(items: Vec<PathBuf>, image: Option<PathBuf>, video: Option<PathBuf>) -> Config {
        Config {
            image_path: image,
            video_path: video,
            slideshow: Slideshow {
                items,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn 有轮播清单时只放清单里的() {
        let (dir, png, mp4) = fixture("list");
        let config = config_of(vec![mp4.clone(), png.clone()], Some(png), Some(mp4.clone()));

        assert_eq!(playlist(&config), vec![mp4, dir.join("a.png")]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn 清单为空时退回当前素材且视频优先() {
        let (dir, png, mp4) = fixture("single");
        let with_video = config_of(Vec::new(), Some(png.clone()), Some(mp4.clone()));
        assert_eq!(playlist(&with_video), vec![mp4]);

        // 没有视频时退回图片。
        let only_image = config_of(Vec::new(), Some(png.clone()), None);
        assert_eq!(playlist(&only_image), vec![png]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn 失效素材会被跳过() {
        let (dir, png, _mp4) = fixture("missing");
        // 清单里两项都不存在：应当退回现存的那张图片，而不是给出空清单。
        let config = config_of(
            vec![dir.join("gone.mp4"), dir.join("gone.png")],
            Some(png.clone()),
            None,
        );

        assert_eq!(playlist(&config), vec![png]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn 完全没有素材时清单为空() {
        let (dir, _png, _mp4) = fixture("empty");
        assert!(playlist(&config_of(Vec::new(), None, None)).is_empty());
        let _ = fs::remove_dir_all(dir);
    }
}
