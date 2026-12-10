//! 管理界面（三栏布局）。
//!
//! ```text
//! ┌──────────────────────────────────────────────────────────────┐
//! │ 标题 · 状态                                    v0.1.0        │
//! ├──────────┬──────────────────────────┬────────────────────────┤
//! │ 全部壁纸 │                          │  实时预览              │
//! │ 收藏     │      内容列表（网格）     │  文件名 / 类型         │
//! │ 文件夹   │                          │  应用 · 收藏           │
//! │          │                          │  播放 / 声音 / 填充    │
//! ├──────────┴──────────────────────────┴────────────────────────┤
//! │ 配置路径                              收进托盘 · 退出程序     │
//! └──────────────────────────────────────────────────────────────┘
//! ```
//!
//! 三条设计原则：
//!
//! 1. **界面不碰 Win32**：选文件、设置壁纸、扫描目录全部经由 [`Service`]
//!    与业务层，界面只表达"我要应用这个文件"。
//! 2. **界面是可丢弃的**：壁纸归 [`Service`] 所有，关窗只是隐藏
//!    （壁纸继续播），真正退出要显式请求。
//! 3. **不放假按钮**：没有播放器就不画暂停/音量；选中图片就不画视频参数。
//!    点了没反应的控件比没有控件更糟。
//!
//! 性能上有两处必须小心，否则大目录会拖死界面：
//! - 目录扫描、缩略图解码都在后台线程，UI 线程只取结果；
//! - 列表用 `show_rows` 做行级虚拟化，只有可见行的格子才请求缩略图。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;

use crate::platform::windows::desktop;
use crate::platform::windows::desktop_wallpaper::same_path;
use crate::platform::windows::screensaver_settings::{self as scr};
use crate::platform::windows::thumbnail::{self, Thumbnail};
use crate::wallpaper::library::{
    list_directory, scan_folders, DirListing, LibraryItem, ScanOutcome,
};
use crate::wallpaper::model::{classify, display_name};
use crate::wallpaper::{
    interval_label, Busy, ManagerGuard, PlaybackState, Service, Slideshow, StartupReport,
    TaskResult, Transition, ViewState, WallpaperFit, WallpaperKind, WallpaperStatus,
};

use super::thumbs::{ThumbCache, ThumbState};

/// 应用名，同时作为 eframe 持久化目录标识。
const APP_NAME: &str = "test-wallpaper";

/// 轮询宿主线程是否还活着的间隔。
///
/// 不是每帧都查：`IsWindow` + `JoinHandle::is_finished` 虽然很便宜，
/// 但每秒 60 次完全是浪费。500ms 已经足够让用户察觉不到延迟。
const HEALTH_CHECK_INTERVAL: Duration = Duration::from_millis(500);

/// 右栏大预览的最长边（像素）。
///
/// 右栏宽度约 340pt，200% DPI 下是 680px，取 720 刚好够清晰又不会太占内存。
const PREVIEW_MAX_EDGE: u32 = 720;

/// 界面初始尺寸（逻辑点）。
///
/// 三栏布局需要横向空间：左栏固定 200、右栏 340，中栏至少要能摆下 4 个格子。
const INITIAL_SIZE: [f32; 2] = [1440.0, 900.0];

/// 允许缩到的最小尺寸。再小中栏就只剩一列了。
const MIN_SIZE: [f32; 2] = [1120.0, 700.0];

/// 左栏宽度（pt）。固定宽：导航项就那几个字，跟着窗口变宽没有意义。
const NAV_WIDTH: f32 = 200.0;

/// 右栏默认宽度（pt）。可拖动调整，因为预览和参数区对宽度的需求因人而异。
const INSPECTOR_WIDTH: f32 = 344.0;

/// 中栏格子的最小宽度（pt）。决定一行能放几列。
const TILE_MIN_WIDTH: f32 = 132.0;

/// 轮播间隔的预设档位（秒）。
///
/// 用预设按钮而不是滑条：滑条拖动会连续触发保存，一次拖动就是几十次写盘，
/// 而"间隔"这个值本来也不需要 1 秒的精度。
const SLIDESHOW_PRESETS: [u32; 7] = [10, 30, 60, 300, 900, 1800, 3600];

/// 过渡效果：`(效果, 悬停说明)`。
///
/// 只留"关闭 / 淡化"两档。滑动、窗帘那几种靠逐像素硬边铺开，观感更像 PPT
/// 切换，已经删掉——留一个选项把时间花在打磨上，比留七个都做不精更值。
///
/// 效果和时长仍分两行：`选哪种` 和 `多久` 是两件事，混在一行会让人不知道
/// 自己刚点的是哪一个维度。
const TRANSITION_EFFECTS: [(Transition, &str); 6] = [
    (Transition::None, "直接切换，和系统换壁纸一样是瞬时的"),
    (
        Transition::Fade,
        "新图从全透明渐渐浮现，旧壁纸同时淡出（交叉溶解）",
    ),
    (Transition::Slide, "新图从右侧推进来，旧图被同速挤出左边"),
    (Transition::Up, "新图从下方推进来，旧图向上退出"),
    (Transition::Center, "新图从画面中心一块矩形向四周展开"),
    (Transition::Curtain, "旧图从中缝向两侧分开，露出底下的新图"),
];

/// 过渡时长预设：`(毫秒, 按钮文案)`。
///
/// 文案就是**整段动作的时长**：淡化是"新图从全透明到完全不透明"，几何效果是
/// "从开始推到走完全程"。所有效果共用这一组值，切效果不会把时长重置掉。
const TRANSITION_DURATIONS: [(u32, &str); 3] = [(300, "0.3 秒"), (500, "0.5 秒"), (800, "0.8 秒")];

/// 轮播入口小块的宽度（pt）。放右对齐时要用它算左边留白。
const SLIDESHOW_CHIP_WIDTH: f32 = 120.0;

/// 格子之间的间距（pt）。
const TILE_GAP: f32 = 10.0;

// ---- 配色（浅色主题）-------------------------------------------------- //
/// 页面底色：比纯白柔和，让白色卡片能"浮"起来。
const PAGE_BG: egui::Color32 = egui::Color32::from_rgb(0xF4, 0xF5, 0xF7);
/// 卡片底色。
const CARD_BG: egui::Color32 = egui::Color32::WHITE;
/// 左栏底色：比页面底色再亮一档，和中间的内容区拉开层次。
const NAV_BG: egui::Color32 = egui::Color32::from_rgb(0xFA, 0xFB, 0xFC);
/// 卡片描边 / 分隔线。
const BORDER: egui::Color32 = egui::Color32::from_rgb(0xE4, 0xE7, 0xEC);
/// 主文字：接近纯黑但不刺眼。
const TEXT_MAIN: egui::Color32 = egui::Color32::from_rgb(0x1B, 0x1F, 0x24);
/// 次级文字。
const TEXT_SUB: egui::Color32 = egui::Color32::from_rgb(0x4A, 0x52, 0x5B);
/// 弱化文字（脚注）。取值以"在白卡片和页面底色上都不低于 WCAG AA 4.5"为准，
/// 再淡就会掉到 3:1 以下，小字号直接糊成一片。
const TEXT_WEAK: egui::Color32 = egui::Color32::from_rgb(0x66, 0x6E, 0x78);
/// 强调色。选这个深一档的蓝，是为了让悬停态（浅蓝底上的蓝字）也满足 4.5。
const ACCENT: egui::Color32 = egui::Color32::from_rgb(0x25, 0x63, 0xD8);
/// 状态点颜色：未设置 = 琥珀，生效 = 绿，待应用 = 蓝（强调色），失败 = 红。
const DOT_IDLE: egui::Color32 = egui::Color32::from_rgb(0xE0, 0x9B, 0x2D);
const DOT_ACTIVE: egui::Color32 = egui::Color32::from_rgb(0x18, 0xA0, 0x5B);
const DOT_FAILED: egui::Color32 = egui::Color32::from_rgb(0xD9, 0x3A, 0x3A);
/// 类型标签配色：静态图片用强调蓝，视频用紫，两者一眼能分开。
/// 紫色在白底上的对比度约 7:1，小字号也读得清。
const VIDEO_TAG: egui::Color32 = egui::Color32::from_rgb(0x6B, 0x46, 0xC1);

/// 预览区底板：比白卡片深一档，让图片和占位文字都有明确的边界。
const PREVIEW_BG: egui::Color32 = egui::Color32::from_rgb(0xEF, 0xF1, 0xF4);

/// 列表格子的三种底色：普通 / 悬停 / 选中。
const TILE_BG: egui::Color32 = egui::Color32::WHITE;
const TILE_HOVER: egui::Color32 = egui::Color32::from_rgb(0xF2, 0xF6, 0xFD);
const TILE_SELECTED: egui::Color32 = egui::Color32::from_rgb(0xE8, 0xF0, 0xFE);

/// 提示条配色：错误（浅红）与成功（浅绿）。
const NOTICE_ERR_BG: egui::Color32 = egui::Color32::from_rgb(0xFD, 0xEF, 0xEF);
const NOTICE_ERR_BORDER: egui::Color32 = egui::Color32::from_rgb(0xF3, 0xC7, 0xC7);
const NOTICE_ERR_TEXT: egui::Color32 = egui::Color32::from_rgb(0xB4, 0x26, 0x26);
const NOTICE_OK_BG: egui::Color32 = egui::Color32::from_rgb(0xEC, 0xF8, 0xF1);
const NOTICE_OK_BORDER: egui::Color32 = egui::Color32::from_rgb(0xC3, 0xE9, 0xD3);
const NOTICE_OK_TEXT: egui::Color32 = egui::Color32::from_rgb(0x14, 0x6B, 0x3F);

/// 键位视图（左栏）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    /// 所有已添加文件夹递归扫出来的壁纸。
    All,
    /// 用户标了收藏的文件。
    Favorites,
    /// 单文件夹逐层浏览。
    Folders,
    /// 本地播放管理：正在播放的视频 + 轮播设置。
    Playback,
}

impl Tab {
    fn title(self) -> &'static str {
        match self {
            Self::All => "全部本地壁纸",
            Self::Favorites => "已收藏",
            Self::Folders => "文件夹目录",
            Self::Playback => "本地播放管理",
        }
    }

    /// 滚动区域的 id。每个 tab 各自记住滚动位置，切回来不会跳回顶部。
    fn scroll_id(self) -> &'static str {
        match self {
            Self::All => "scroll_all",
            Self::Favorites => "scroll_favorites",
            Self::Folders => "scroll_folders",
            Self::Playback => "scroll_playback",
        }
    }
}

/// 界面状态。
pub struct WallpaperApp {
    state: UiState,
    /// 左栏 + 中栏的浏览状态（壁纸库）。
    nav: Nav,
    /// 右栏大预览。
    preview: PreviewState,
    /// 列表缩略图缓存。
    thumbs: ThumbCache,
    /// 从工具条的轮播胶囊跳到「本地播放管理」时，要滚到轮播那一段。
    ///
    /// 一次性标志：滚完立刻清掉。留着的话每帧都把视图拽回原位，
    /// 用户想看轮播下面的内容就永远滚不下去。
    scroll_to_slideshow: bool,
    /// 需要让用户看到的提示。成功和错误分开，配色不同。
    notice: Option<Notice>,
    /// 屏幕保护那块面板的状态（读的是系统注册表，不归壁纸管理器管）。
    screensaver: ScreenSaverPanel,
}

/// 「屏幕保护」面板的界面状态。
///
/// 刻意不把这几项存进 `config.json`：它们**本来就是系统设置**，authority 在
/// 注册表里。存一份副本只会多出一条"配置里说 5 分钟、系统里其实是 10 分钟"
/// 的分叉。所以每次进面板读一次，改完再回读一次。
#[derive(Default)]
struct ScreenSaverPanel {
    /// 最近一次读到的系统现状。`None` = 还没读到（或读失败）。
    snapshot: Option<scr::Snapshot>,
    /// 上一次操作失败的原因，直接显示在面板里。
    error: Option<String>,
    /// 是否已经尝试过读取。避免每帧重试同一个失败。
    loaded: bool,
}

/// 屏幕保护面板上的一次操作。
///
/// 和 [`Action`] 分开：那些动作都要写壁纸管理器（可能要拿锁、可能慢），
/// 这些都只碰注册表，立刻就能完成，不需要排队。
#[derive(Clone)]
enum ScrAction {
    /// 把自己装成系统屏保。
    Install,
    /// 从系统里移除。
    Uninstall,
    /// 重新读一遍系统现状。
    Reload,
    /// 打开 Windows 自带的屏保设置对话框（等待时间、恢复登录在那里改）。
    OpenSystemDialog,
}

/// 左栏与中栏的浏览状态。
struct Nav {
    tab: Tab,
    /// 已添加的扫描目录（配置快照）。
    folders: Vec<PathBuf>,
    /// 是否递归扫描子目录（配置快照）。
    recursive: bool,
    /// 「全部」的扫描结果。
    all: Vec<LibraryItem>,
    all_truncated: bool,
    all_scanned: bool,
    /// 「已收藏」的条目（含已失效的）。
    favorites: Vec<LibraryItem>,
    /// 收藏里文件已经不存在的路径。
    favorites_missing: HashSet<PathBuf>,
    /// 收藏路径的原始快照，用来发现配置变化。
    favorite_paths: Vec<PathBuf>,
    /// 收藏路径集合，画格子时判"有没有收藏"用。
    favorite_set: HashSet<PathBuf>,
    /// 目录视图当前选中的根文件夹。
    root: Option<PathBuf>,
    /// 目录视图当前所在层。
    current: Option<PathBuf>,
    listing: DirListing,
    /// 中栏选中项（可能是拖进来的、不在任何列表里的文件）。
    selected: Option<PathBuf>,
    /// 需要重新扫描。
    dirty: bool,
    /// 后台扫描任务。
    scan_all: Option<Receiver<ScanOutcome>>,
    scan_dir: Option<Receiver<DirListing>>,
}

/// 缩略图预览的状态机。
///
/// 为什么不直接在 UI 线程里同步取：`GetImage` 对视频要解码首帧，
/// 冷启动时见过几百毫秒的耗时。同步做就意味着整个界面卡住不动，
/// 而那正是用户刚点完文件名、最需要界面有反应的一刻。
struct PreviewState {
    /// 这张预览对应的文件。**换文件才重新加载**，同一个路径不重复取。
    path: Option<PathBuf>,
    /// 后台线程的回传通道。`None` = 已经结束（成功或失败）。
    rx: Option<Receiver<Result<Thumbnail, String>>>,
    /// 上传到 GPU 后的纹理。
    texture: Option<egui::TextureHandle>,
    /// 失败原因，直接显示在占位框里。
    failure: Option<String>,
}

/// 界面持有的可变状态。
struct UiState {
    /// 进程级壁纸服务。界面只是它的一个客户端——这也是"关掉界面壁纸继续播"
    /// 能成立的根本原因。
    service: Arc<Service>,
    /// 配置文件路径，仅用于展示。
    config_path: Option<PathBuf>,
    status: WallpaperStatus,
    /// 音量滑条的草稿值。
    ///
    /// 拖滑条时每帧都会变，不能每帧都往 mpv 发命令（会产生几十条 IPC）。
    /// 这里先只改草稿，等松手（或点击轨道这种一次性改动）才真正下发。
    volume_draft: u8,
    /// 上次检查宿主存活的时间。
    last_health_check: Instant,
    /// 是否已经发出过"关闭窗口"请求。
    quit_sent: bool,
}

impl UiState {
    /// 借用壁纸管理器。
    ///
    /// 每次操作单独取一次锁，**不要跨语句持有**：持锁期间托盘线程的菜单会
    /// 读不到状态，而一次 `apply_video` 要一两秒。
    ///
    /// **渲染路径别用这个**：设置壁纸的慢动作在后台握着这把锁，这里会一直
    /// 等到动作结束。渲染要读状态走 [`Self::view`]。
    fn manager(&self) -> ManagerGuard<'_> {
        self.service.manager()
    }

    /// 取状态快照（每帧渲染只用它）。
    ///
    /// 拿的是 [`Service`] 里那份独立的小快照，慢动作期间也立刻返回，
    /// 所以界面不会因为"正在设置壁纸"而停帧。
    fn view(&self) -> ViewState {
        self.service.view()
    }

    /// 是否有壁纸正在显示（图片和视频都靠宿主窗口）。
    fn has_host(&self) -> bool {
        self.view().has_host
    }

    /// 这个文件是否已收藏。
    ///
    /// 从快照里比，而不是问管理器：同一条信息快照里已经有了，
    /// 没必要为了一个星标再去抢那把可能被慢动作占着的锁。
    fn is_favorite(&self, path: &Path) -> bool {
        self.view()
            .favorites
            .iter()
            .any(|item| same_path(item, path))
    }
}

/// 提示条内容。
enum Notice {
    Error(String),
    Success(String),
}

/// 右栏里用户点了什么。
///
/// 为什么不在控件回调里直接操作：构建界面的闭包同时借用了 `self` 的多个字段
/// （预览纹理、选中项、配置快照），直接调用 `&mut self` 的方法会把借用撞车。
/// 统一收集成动作、等界面画完再执行，是 egui 里最省心的写法。
enum Action {
    Apply,
    ToggleFavorite,
    TogglePause,
    StopWallpaper,
    SetFit(WallpaperFit),
    SetVolume(u8),
    SetMuted(bool),
    ChooseFile,
    AddFolder,
    RemoveFolder(PathBuf),
    SetRecursive(bool),
    Refresh,
    OpenDir(PathBuf),
    GoUp,
    Select(PathBuf),
    /// 保存轮播设置（开关 / 间隔 / 顺序 / 范围）。
    SetSlideshow(Slideshow),
    /// 让轮播线程立刻切一张。
    SlideshowNext,
    /// 往轮播清单里添加素材：图片或视频（多选对话框）。
    AddSlideshowImages,
    /// 从轮播清单里移除一张。
    RemoveSlideshowImage(PathBuf),
    /// 直接应用某个文件（在播视频的「重新播放」用）。
    ApplyPath(PathBuf),
}

impl Action {
    /// 这个动作是否只改界面自己的状态。
    ///
    /// 只有这类动作能在后台慢动作期间放行：其余动作都要写管理器，
    /// 而那时候锁在后台线程手里，放行等于把界面重新卡住。
    fn is_passive(&self) -> bool {
        matches!(
            self,
            Action::Select(_) | Action::OpenDir(_) | Action::GoUp | Action::Refresh
        )
    }
}

impl WallpaperApp {
    /// 构造界面。
    ///
    /// 壁纸的恢复已经在 [`Service::bootstrap`] 里做完了，这里只接管结论，
    /// 因此界面被反复隐藏/显示都不会把正在播的视频从头放一遍。
    fn new(
        cc: &eframe::CreationContext<'_>,
        service: Arc<Service>,
        startup: StartupReport,
    ) -> Self {
        configure_theme(&cc.egui_ctx);

        // 把"叫醒界面"的能力交给服务：托盘线程点"打开界面"时，
        // 窗口是隐藏的，不会自己重绘，只能靠外部触发一次。
        service.set_waker({
            let ctx = cc.egui_ctx.clone();
            Box::new(move || ctx.request_repaint())
        });

        let config_path = service.config_path().map(Path::to_path_buf);
        let volume_draft = service.view().volume;

        // 成功和错误分开：启动时两件事可能同时发生（配置读失败 + 静态图恢复成功）。
        let notice = match (startup.error, startup.message) {
            (Some(error), _) => Some(Notice::Error(error)),
            (None, Some(message)) => Some(Notice::Success(message)),
            (None, None) => None,
        };

        let mut app = Self {
            state: UiState {
                service,
                config_path,
                status: startup.status,
                volume_draft,
                last_health_check: Instant::now(),
                quit_sent: false,
            },
            nav: Nav {
                tab: Tab::All,
                folders: Vec::new(),
                recursive: true,
                all: Vec::new(),
                all_truncated: false,
                all_scanned: false,
                favorites: Vec::new(),
                favorites_missing: HashSet::new(),
                favorite_paths: Vec::new(),
                favorite_set: HashSet::new(),
                root: None,
                current: None,
                listing: DirListing::default(),
                selected: None,
                dirty: true,
                scan_all: None,
                scan_dir: None,
            },
            preview: PreviewState {
                path: None,
                rx: None,
                texture: None,
                failure: None,
            },
            thumbs: ThumbCache::new(&cc.egui_ctx, 2),
            scroll_to_slideshow: false,
            notice,
            screensaver: ScreenSaverPanel::default(),
        };

        // 启动时可能已经恢复了一张壁纸：先把它的预览取上，界面一打开就有内容，
        // 而不是要等用户重新选一次文件才看得到图。
        if let Some(active) = app.active_wallpaper() {
            app.nav.selected = Some(active);
        }
        app
    }

    // ---- 查询 ---------------------------------------------------------- //

    /// 当前真正生效的那个壁纸文件（视频优先）。
    ///
    /// 配置里两类记录互斥，所以这里挑到的就是唯一生效的那个；
    /// 仍然写"视频优先"是为了兼容手动改过配置文件的情况。
    fn active_wallpaper(&self) -> Option<PathBuf> {
        let view = self.state.view();
        view.video.or(view.image)
    }

    /// 右栏要展示的文件：优先选中的，其次当前生效的。
    fn focused(&self) -> Option<PathBuf> {
        self.nav
            .selected
            .clone()
            .or_else(|| self.active_wallpaper())
    }

    // ---- 动作 ---------------------------------------------------------- //

    /// 选一个文件（对话框、拖放、点列表都走这里）。
    ///
    /// **只判断、不分流**：图片和视频是同一个"壁纸"概念，选中之后
    /// 统一由 [`Self::apply_current`] 按扩展名自动选择设置方式。
    fn select_file(&mut self, path: PathBuf) {
        if classify(&path).is_none() {
            self.notice = Some(Notice::Error(format!(
                "不支持的文件格式：{}\n图片：png / jpg / jpeg / bmp / tif / tiff / webp\n\
                 视频与动图：mp4 / webm / mkv / mov / m4v / gif",
                path.display()
            )));
            return;
        }
        self.nav.selected = Some(path);
        self.notice = None;
    }

    /// 打开系统文件对话框（图片和视频共用这一个按钮）。
    fn choose_wallpaper(&mut self) {
        // 对话框期间不能一直握着管理器的锁：用户对着文件框可能要犹豫十几秒，
        // 而托盘菜单读状态也要拿这把锁。先取结果，再处理。
        let picked = self.state.manager().pick_wallpaper();
        match picked {
            Ok(Some(path)) => self.select_file(path),
            Ok(None) => {}
            Err(err) => {
                self.notice = Some(Notice::Error(format!("打开文件对话框失败：{err:#}")));
            }
        }
    }

    /// 加一个扫描目录。
    fn add_folder(&mut self) {
        let picked = crate::platform::windows::dialog::pick_folder("选择壁纸文件夹");
        match picked {
            Ok(Some(path)) => {
                let added = self.state.manager().add_library_folder(path.clone());
                match added {
                    Ok(true) => {
                        self.nav.dirty = true;
                        self.notice =
                            Some(Notice::Success(format!("已添加文件夹：{}", path.display())));
                    }
                    Ok(false) => {
                        self.notice = Some(Notice::Error("这个文件夹已经在列表里了".to_string()));
                    }
                    Err(err) => {
                        self.notice = Some(Notice::Error(format!("保存文件夹失败：{err:#}")));
                    }
                }
            }
            Ok(None) => {}
            Err(err) => {
                self.notice = Some(Notice::Error(format!("打开文件夹对话框失败：{err:#}")));
            }
        }
    }

    /// 应用当前选中的壁纸（没有选中的，就重新应用当前生效的那个）。
    ///
    /// **界面上唯一的"应用"动作**：走静态图还是走播放器完全由扩展名决定。
    fn apply_current(&mut self) {
        let Some(path) = self.focused() else {
            return;
        };

        // 这一步**不能**同步做。设置壁纸要建窗口、起 mpv、等 Explorer 让出
        // 壁纸层，实测 0.3~2 秒；同步做就是整个界面冻住两秒，连"我点到了吗"
        // 都看不出来。丢给后台线程，界面这帧就把 loading 画上。
        match self.state.service.apply_async(path.clone()) {
            Ok(()) => {
                // 提示条要让位给 loading 遮罩，否则"上次成功"和"正在设置"
                // 会同时出现在屏幕上，自相矛盾。
                self.notice = None;
            }
            Err(err) => {
                self.notice = Some(Notice::Error(format!("{err:#}")));
            }
        }
    }

    /// 收后台慢动作的结论，翻译成提示条。
    ///
    /// 没结论时什么都不做：后台还在跑，或根本没跑过。
    fn poll_task_result(&mut self, ctx: &egui::Context) {
        let Some(result) = self.state.service.take_task_result() else {
            return;
        };
        match result {
            TaskResult::Applied(Ok(kind)) => {
                self.state.status = WallpaperStatus::Active;
                let name = self
                    .active_wallpaper()
                    .map(|path| display_name(&path))
                    .unwrap_or_default();
                let hint = if kind == WallpaperKind::Video {
                    "桌面图标仍可点选和拖动，其它窗口会盖在壁纸上面。"
                } else {
                    "图片由播放器渲染，切换和改铺法都是即时的。"
                };
                self.notice = Some(Notice::Success(format!(
                    "{}已生效：{name}\n{hint}",
                    kind.label()
                )));
            }
            TaskResult::Applied(Err(message)) => {
                self.state.status = WallpaperStatus::Failed;
                self.notice = Some(Notice::Error(format!("设置壁纸失败：{message}")));
            }
            TaskResult::Stopped(Ok(())) => {
                self.state.status = WallpaperStatus::Empty;
                self.notice = Some(Notice::Success(
                    "已停止视频壁纸，桌面已回到系统壁纸。".to_string(),
                ));
            }
            TaskResult::Stopped(Err(message)) => {
                self.notice = Some(Notice::Error(format!("停止视频壁纸失败：{message}")));
            }
        }
        // 结论已经写进快照了，这里再刷一次是为了让"生效中的壁纸"立刻变绿；
        // 后台那次刷新发生在清 busy 之前，理论上够用，但多刷一次不会有副作用。
        self.state.service.refresh_view();
        ctx.request_repaint();
    }

    /// 后台慢动作期间的遮罩：半透明底 + 居中卡片（转圈 + 动作名 + 文件名）。
    ///
    /// 用整窗遮罩而不是只把按钮变灰，是因为慢动作期间管理器锁在后台线程：
    /// 这时任何还会去读它的操作（暂停、停止、填充方式）都会把界面卡回去。
    /// 挡住输入，比"点了没反应"诚实。
    fn draw_busy_overlay(&self, ctx: &egui::Context, busy: &Busy) {
        // 0.37 里 `Context::screen_rect` 已经没了，改成读输入的视口矩形。
        let screen = ctx.input(|input| input.viewport_rect());

        // 第一层：全屏遮罩，负责吃掉这期间的所有点击。
        egui::Area::new(egui::Id::unique("busy_scrim"))
            .order(egui::Order::Foreground)
            .fixed_pos(screen.min)
            .interactable(true)
            .show(ctx, |ui| {
                let (rect, _) =
                    ui.allocate_exact_size(screen.size(), egui::Sense::click_and_drag());
                ui.painter().rect_filled(
                    rect,
                    egui::CornerRadius::same(0),
                    egui::Color32::from_black_alpha(28),
                );
            });

        // 第二层：居中卡片。放在 Tooltip 层，保证盖在遮罩之上。
        egui::Area::new(egui::Id::unique("busy_card"))
            .order(egui::Order::Tooltip)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .interactable(false)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(CARD_BG)
                    .stroke(egui::Stroke::new(1.0, BORDER))
                    .corner_radius(egui::CornerRadius::same(12))
                    .inner_margin(egui::Margin {
                        left: 20,
                        right: 24,
                        top: 16,
                        bottom: 16,
                    })
                    .show(ui, |ui| {
                        ui.set_width(250.0);
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.add_space(10.0);
                            ui.vertical(|ui| {
                                ui.label(
                                    egui::RichText::new(format!("{}…", busy.label))
                                        .size(14.0)
                                        .color(TEXT_MAIN)
                                        .strong(),
                                );
                                if let Some(detail) = &busy.detail {
                                    ui.add_space(2.0);
                                    ui.label(
                                        egui::RichText::new(detail).size(11.0).color(TEXT_SUB),
                                    );
                                }
                                ui.add_space(3.0);
                                ui.label(
                                    egui::RichText::new(
                                        "首次应用要启动渲染窗口，通常 1~2 秒；之后切换是即时的",
                                    )
                                    .size(10.5)
                                    .color(TEXT_WEAK),
                                );
                            });
                        });
                    });
            });
    }

    /// 暂停 / 恢复。
    ///
    /// 暂停不等于停掉播放器：mpv 还活着、画面停在最后一帧，恢复时立刻继续。
    fn toggle_pause(&mut self) {
        let paused = self.state.manager().is_paused();
        if let Err(err) = self.state.manager().set_paused(!paused) {
            self.notice = Some(Notice::Error(format!("切换暂停失败：{err:#}")));
        }
    }

    /// 停止壁纸，桌面回到系统原来的壁纸。
    ///
    /// 图片和视频都挂在宿主窗口上，所以对两者是同一件事。
    /// 同样扔后台：关宿主线程要等 mpv 优雅退出（最长 800ms）再重绘桌面，
    /// 同步做又是一次肉眼可见的卡顿。
    fn stop_wallpaper(&mut self) {
        match self.state.service.stop_wallpaper_async() {
            Ok(()) => self.notice = None,
            Err(err) => {
                self.notice = Some(Notice::Error(format!("{err:#}")));
            }
        }
    }

    /// 提交音量。
    fn apply_volume(&mut self, volume: u8) {
        let applied = self.state.manager().set_volume(volume);
        if let Err(err) = applied {
            self.notice = Some(Notice::Error(format!("设置音量失败：{err:#}")));
            // 回滚草稿：命令没送到，界面就不能显示成已生效。
            // 读快照而不是管理器——命令没生效，快照里的就是旧值，正是要回滚到的值。
            self.state.volume_draft = self.state.view().volume;
        }
    }

    /// 提交静音开关。
    fn apply_muted(&mut self, muted: bool) {
        if let Err(err) = self.state.manager().set_muted(muted) {
            self.notice = Some(Notice::Error(format!("设置静音失败：{err:#}")));
        }
    }

    /// 切换契合度。
    ///
    /// 现在它只是 mpv 的三个运行时属性（`panscan` / `keepaspect` /
    /// `video-unscaled`），改完立刻重绘，不用重新加载、也不用走后台上壁纸
    /// 那条慢路径——以前这里是"再跑一遍完整设置流程"。
    fn change_fit(&mut self, fit: WallpaperFit) {
        if self.state.view().image_fit == fit {
            return;
        }
        // 交给 service 做：它会先放开管理器锁，再刷新快照。
        // 这里千万别写成 `match self.state.manager().set_fit(..) { Ok(_) => refresh_view() }`,
        // 那把锁会活到整个 match 结束，refresh_view 在同一线程二次加锁会直接死锁。
        match self.state.service.set_fit(fit) {
            Ok(()) => self.notice = None,
            Err(err) => self.notice = Some(Notice::Error(format!("应用契合度失败：{err:#}"))),
        }
    }

    /// 切换收藏。
    fn toggle_favorite(&mut self) {
        let Some(path) = self.focused() else {
            return;
        };
        // 先取结果再 match：`MutexGuard` 在 scrutinee 里会活到整个 match 结束，
        // 内部的任何一次再取锁都是死锁（`Service::manager` 有断言守着）。
        let toggled = self.state.manager().toggle_favorite(&path);
        match toggled {
            Ok(true) => {
                self.notice = Some(Notice::Success(format!("已收藏：{}", display_name(&path))))
            }
            Ok(false) => self.notice = Some(Notice::Success("已取消收藏".to_string())),
            Err(err) => self.notice = Some(Notice::Error(format!("保存收藏失败：{err:#}"))),
        }
        // 收藏列表下一帧会从配置里重新同步。
        self.nav.dirty = true;
    }

    /// 处理拖进窗口的文件。
    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|input| {
            input
                .raw
                .dropped_files
                .iter()
                // 0.37 的 DroppedFile 是 trait 对象，路径要用 `path()` 取；
                // 浏览器环境下可能没有本地路径，空路径直接跳过。
                .map(|file| file.path().to_path_buf())
                .filter(|path| !path.as_os_str().is_empty())
                .collect()
        });

        if let Some(path) = dropped.into_iter().next() {
            self.select_file(path);
        }
    }

    /// 定时检查壁纸窗口是否还活着。
    ///
    /// 不做这件事的后果：Explorer 重启后窗口被连带销毁，界面还显示"播放中"，
    /// 而桌面上已经什么都没有——用户只能自己猜发生了什么。
    fn check_host_health(&mut self, ctx: &egui::Context) {
        if self.state.last_health_check.elapsed() < HEALTH_CHECK_INTERVAL {
            return;
        }
        self.state.last_health_check = Instant::now();

        // 慢动作在跑时不要查：检查要写管理器，而锁正在后台那边。
        // 这一步很容易被忽略——漏了它，界面就还是会卡在"设置壁纸"上。
        if self.state.service.busy().is_some() {
            return;
        }

        let reaped = self.state.manager().reap_dead_host();
        if reaped {
            self.state.status = WallpaperStatus::Failed;
            self.notice = Some(Notice::Error(
                "壁纸窗口已经消失（最常见的原因是资源管理器重启）。点「设为桌面壁纸」可以重新挂上。"
                    .to_string(),
            ));
            ctx.request_repaint();
        }
    }

    /// 处理托盘发来的"显示界面"请求。
    ///
    /// 界面被隐藏时 winit 不会自己送重绘事件，但 eframe 对不可见窗口会按
    /// 100ms 的节奏直接跑一帧，所以这里的 `Visible(true)` 一定会被处理到。
    fn handle_tray_requests(&mut self, ctx: &egui::Context) {
        if !self.state.service.take_show_request() {
            return;
        }
        log::info!("从托盘唤回界面");
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    }

    /// 处理关窗请求：**隐藏**而不是退出。
    ///
    /// 为什么不能真的退出：壁纸归服务所有，界面只是它的一个客户端；
    /// 而且 winit 的事件循环一个进程只能建一次（`EVENT_LOOP_CREATED`），
    /// 真退出了就再也开不回来了。
    fn handle_close_request(&mut self, ctx: &egui::Context) {
        // 托盘"退出程序"或页脚按钮已经置位退出标记：这次放行，不取消。
        if self.state.service.quit_requested() {
            if !self.state.quit_sent {
                self.state.quit_sent = true;
                log::info!("收到退出请求，关闭界面并结束进程");
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            return;
        }

        if ctx.input(|input| input.viewport().close_requested()) {
            // 取消关闭 + 隐藏窗口。壁纸宿主跑在自己的线程上，完全不受影响。
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            log::info!("界面已收进托盘，壁纸继续播放");
        }
    }

    // ---- 壁纸库同步 ---------------------------------------------------- //

    /// 每帧同步一次壁纸库：拉配置快照、收扫描结果、按需发起扫描。
    ///
    /// 顺序不能乱：先收上一轮结果再决定要不要发新请求，
    /// 否则同一个文件夹会被连发两次扫描（`dirty` 还没被清掉）。
    fn sync_library(&mut self, ctx: &egui::Context) {
        // ── 配置快照 ──
        // 从服务快照里读，而不是现问管理器：慢动作期间管理器锁在后台线程，
        // 这里一问就会把整帧卡到动作结束。
        let view = self.state.view();
        let folders = view.library_folders;
        let recursive = view.scan_recursive;
        let favorites = view.favorites;

        if folders != self.nav.folders {
            self.nav.folders = folders;
            self.nav.dirty = true;
        }
        if recursive != self.nav.recursive {
            self.nav.recursive = recursive;
            self.nav.dirty = true;
        }
        if favorites != self.nav.favorite_paths {
            self.nav.favorite_paths = favorites;
            self.rebuild_favorites();
        }

        // 目录视图必须有一个根目录才能列出内容。这里统一兜底，而不是只在
        // "点 tab 的那一刻"补：界面可能因为别的原因（托盘唤回、重置状态）
        // 直接落在文件夹视图上，那时也得有内容可看。
        if self.nav.tab == Tab::Folders && self.nav.root.is_none() {
            if let Some(first) = self.nav.folders.first().cloned() {
                self.nav.root = Some(first.clone());
                self.nav.current = Some(first);
                self.nav.dirty = true;
            }
        }

        // ── 收结果 ──
        self.pump_scans();

        // ── 发请求 ──
        let needs_all = self.nav.dirty || (!self.nav.all_scanned && self.nav.tab == Tab::All);
        if needs_all && self.nav.scan_all.is_none() && !self.nav.folders.is_empty() {
            self.start_scan_all(ctx);
        } else if self.nav.folders.is_empty() {
            // 一个文件夹都没有：不用扫，直接标记为"扫过了"，否则每帧都要重试。
            self.nav.all_scanned = true;
        }

        if let Some(current) = self.nav.current.clone() {
            if (self.nav.dirty || !self.nav.scanned_current(&current))
                && self.nav.scan_dir.is_none()
            {
                self.start_scan_dir(ctx, current);
            }
        }
    }

    /// 从收藏路径重建条目列表。
    ///
    /// 这里同步做 `metadata`：收藏是用户一个个点出来的，通常只有几十个，
    /// 几十次 stat 在本地盘上不到 1 毫秒，不值得为它再开一个线程。
    /// 文件已不在的收藏保留在列表里并标灰——直接消失会让用户以为"收藏丢了"。
    fn rebuild_favorites(&mut self) {
        let paths = self.nav.favorite_paths.clone();
        let mut items = Vec::with_capacity(paths.len());
        let mut missing = HashSet::new();
        let mut set = HashSet::new();

        for path in &paths {
            set.insert(path.clone());
            let Ok(meta) = std::fs::metadata(path) else {
                missing.insert(path.clone());
                continue;
            };
            let Some(kind) = classify(path) else {
                missing.insert(path.clone());
                continue;
            };
            items.push(LibraryItem {
                path: path.clone(),
                kind,
                size: meta.len(),
                modified: meta.modified().ok(),
            });
        }

        // 失效项也画出来（排最后），所以要在 items 里补一份占位。
        for path in &missing {
            items.push(LibraryItem {
                path: path.clone(),
                kind: classify(path).unwrap_or(WallpaperKind::Image),
                size: 0,
                modified: None,
            });
        }

        self.nav.favorites = items;
        self.nav.favorites_missing = missing;
        self.nav.favorite_set = set;
    }

    /// 收后台扫描的结果。
    fn pump_scans(&mut self) {
        let mut all_done = None;
        if let Some(rx) = self.nav.scan_all.take() {
            match rx.try_recv() {
                Ok(outcome) => all_done = Some(outcome),
                Err(TryRecvError::Empty) => self.nav.scan_all = Some(rx),
                Err(TryRecvError::Disconnected) => {}
            }
        }
        if let Some(outcome) = all_done {
            self.nav.all = outcome.items;
            self.nav.all_truncated = outcome.truncated;
            self.nav.all_scanned = true;
        }

        let mut dir_done = None;
        if let Some(rx) = self.nav.scan_dir.take() {
            match rx.try_recv() {
                Ok(listing) => dir_done = Some(listing),
                Err(TryRecvError::Empty) => self.nav.scan_dir = Some(rx),
                Err(TryRecvError::Disconnected) => {}
            }
        }
        if let Some(listing) = dir_done {
            self.nav.listing = listing;
            self.nav.dirty = false;
        }
    }

    /// 启动"全部"扫描。
    fn start_scan_all(&mut self, ctx: &egui::Context) {
        let folders = self.nav.folders.clone();
        let recursive = self.nav.recursive;
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let outcome = scan_folders(&folders, recursive);
            let _ = tx.send(outcome);
            // 结果到了要叫醒界面：没有事件时 egui 不会自己重绘，
            // 列表就要等用户碰一下鼠标才出现。
            ctx.request_repaint();
        });
        self.nav.scan_all = Some(rx);
        // 目录还没扫过时，`dirty` 要留给目录扫描，所以这里不清。
        if self.nav.current.is_none() {
            self.nav.dirty = false;
        }
    }

    /// 启动某一层目录的扫描。
    fn start_scan_dir(&mut self, ctx: &egui::Context, dir: PathBuf) {
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let listing = list_directory(&dir, crate::wallpaper::library::MAX_ENTRIES);
            let _ = tx.send(listing);
            ctx.request_repaint();
        });
        self.nav.scan_dir = Some(rx);
        self.nav.dirty = false;
    }

    // ---- 动作分发 ------------------------------------------------------ //

    /// 执行一帧里收集到的动作。
    fn run_actions(&mut self, ctx: &egui::Context, actions: Vec<Action>) {
        // 慢动作期间只放行纯界面动作。界面上的按钮已经禁用了，这里是兜底：
        // 键盘、拖放、托盘唤回之后的残留事件都可能绕过来。
        let busy = self.state.service.busy().is_some();

        for action in actions {
            if busy && !action.is_passive() {
                log::debug!("后台正在跑慢动作，忽略这次界面操作");
                continue;
            }
            match action {
                Action::Apply => self.apply_current(),
                Action::ToggleFavorite => self.toggle_favorite(),
                Action::TogglePause => self.toggle_pause(),
                Action::StopWallpaper => self.stop_wallpaper(),
                Action::SetFit(fit) => self.change_fit(fit),
                Action::SetVolume(volume) => self.apply_volume(volume),
                Action::SetMuted(muted) => self.apply_muted(muted),
                Action::ChooseFile => self.choose_wallpaper(),
                Action::AddFolder => self.add_folder(),
                Action::RemoveFolder(path) => {
                    let removed = self.state.manager().remove_library_folder(&path);
                    match removed {
                        Ok(true) => {
                            self.nav.dirty = true;
                            self.notice =
                                Some(Notice::Success(format!("已移除文件夹：{}", path.display())));
                            // 移除的正是当前浏览的根目录时，退回到"未选择"。
                            if self.nav.root.as_deref() == Some(path.as_path()) {
                                self.nav.root = None;
                                self.nav.current = None;
                                self.nav.listing = DirListing::default();
                            }
                        }
                        Ok(false) => {}
                        Err(err) => {
                            self.notice = Some(Notice::Error(format!("移除文件夹失败：{err:#}")))
                        }
                    }
                }
                Action::SetRecursive(recursive) => {
                    let saved = self.state.manager().set_scan_recursive(recursive);
                    match saved {
                        Ok(()) => self.nav.dirty = true,
                        Err(err) => {
                            self.notice = Some(Notice::Error(format!("保存扫描设置失败：{err:#}")))
                        }
                    }
                }
                Action::Refresh => {
                    self.nav.dirty = true;
                    self.nav.all_scanned = false;
                    ctx.request_repaint();
                }
                Action::OpenDir(path) => {
                    self.nav.current = Some(path);
                    self.nav.listing = DirListing::default();
                    self.nav.dirty = true;
                }
                Action::GoUp => {
                    if let (Some(current), Some(root)) = (&self.nav.current, &self.nav.root) {
                        // 到根了就停在根，不要跑到根目录的父目录去——
                        // 那会让人不知不觉看到整个磁盘。
                        if !same_path(current, root) {
                            if let Some(parent) = current.parent() {
                                let parent = parent.to_path_buf();
                                self.nav.current = Some(parent);
                                self.nav.listing = DirListing::default();
                                self.nav.dirty = true;
                            }
                        }
                    }
                }
                Action::Select(path) => {
                    self.nav.selected = Some(path);
                    self.notice = None;
                }
                Action::SetSlideshow(settings) => {
                    // `set_slideshow` 内部会顺手刷一次快照：下一帧读到的就是新值，
                    // 所以界面不需要再自己留一份草稿。
                    if let Err(err) = self.state.service.set_slideshow(settings) {
                        self.notice = Some(Notice::Error(format!("保存轮播设置失败：{err:#}")));
                    }
                }
                Action::SlideshowNext => {
                    self.state.service.slideshow_next();
                    self.notice = Some(Notice::Success("正在切换到下一张…".to_string()));
                }
                Action::AddSlideshowImages => {
                    // 多选对话框：轮播清单天生是"好几个一起加"，
                    // 一次只让选一张的话，加十个要点十次。
                    //
                    // 过滤器给三行而不是一行：图片和视频混在同一个列表里，
                    // 想只挑视频的时候得翻半天；分开放用户自己能切。
                    // `gif` 归在视频那一行——它是动图，走的是 mpv 那条路。
                    let picked = crate::platform::windows::dialog::pick_files(
                        "添加轮播素材",
                        &[
                            (
                                "图片与视频",
                                concat!(
                                    "*.png;*.jpg;*.jpeg;*.bmp;*.tif;*.tiff;*.webp;*.gif;",
                                    "*.mp4;*.mkv;*.webm;*.mov;*.m4v",
                                ),
                            ),
                            ("图片", "*.png;*.jpg;*.jpeg;*.bmp;*.tif;*.tiff;*.webp"),
                            ("视频", "*.mp4;*.mkv;*.webm;*.mov;*.m4v;*.gif"),
                        ],
                    );
                    match picked {
                        Ok(paths) if paths.is_empty() => {}
                        Ok(paths) => {
                            // 以快照为基准：界面上的既有改动早就提交进配置了。
                            let mut settings = self.state.view().slideshow;
                            let added = settings.add_items(paths.clone());
                            if let Err(err) = self.state.service.set_slideshow(settings) {
                                self.notice =
                                    Some(Notice::Error(format!("保存轮播设置失败：{err:#}")));
                            } else if added == 0 {
                                self.notice =
                                    Some(Notice::Success("这些文件已经在轮播清单里了".to_string()));
                            } else {
                                self.notice =
                                    Some(Notice::Success(format!("已添加 {added} 项到轮播清单")));
                            }
                        }
                        Err(err) => {
                            self.notice =
                                Some(Notice::Error(format!("打开文件对话框失败：{err:#}")));
                        }
                    }
                }
                Action::RemoveSlideshowImage(path) => {
                    let mut settings = self.state.view().slideshow;
                    if settings.remove_item(&path) {
                        if let Err(err) = self.state.service.set_slideshow(settings) {
                            self.notice = Some(Notice::Error(format!("保存轮播设置失败：{err:#}")));
                        }
                    }
                }
                Action::ApplyPath(path) => {
                    // 「重新播放」：选中 + 应用，两步合成一步。
                    self.nav.selected = Some(path);
                    self.apply_current();
                }
            }
        }
    }
}

impl Nav {
    /// 当前浏览的目录是否已经扫过了。
    ///
    /// 判据是"清单非空 or 目录本身就是空的"——只看清单空不空不行，
    /// 一个空文件夹会导致每帧都重新扫一次。
    fn scanned_current(&self, current: &Path) -> bool {
        self.listing
            .scanned_for
            .as_deref()
            .map(|path| same_path(path, current))
            == Some(true)
    }
}

impl PreviewState {
    /// 让预览跟随目标文件。
    fn sync(&mut self, ctx: &egui::Context, target: Option<&Path>) {
        match target {
            None => {
                self.path = None;
                self.rx = None;
                self.texture = None;
                self.failure = None;
            }
            Some(path) => {
                if self.path.as_deref().map(|old| same_path(old, path)) == Some(true) {
                    return;
                }
                let (tx, rx) = mpsc::channel();
                let owned = path.to_path_buf();
                let task_path = owned.clone();
                let ctx = ctx.clone();
                std::thread::spawn(move || {
                    let result = thumbnail::load(&task_path, PREVIEW_MAX_EDGE)
                        .map_err(|err| format!("{err:#}"));
                    let _ = tx.send(result);
                    ctx.request_repaint();
                });
                self.path = Some(owned);
                self.rx = Some(rx);
                self.texture = None;
                self.failure = None;
            }
        }
    }

    /// 收结果，成功就上传成纹理。
    fn poll(&mut self, ctx: &egui::Context) {
        let Some(rx) = self.rx.as_ref() else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(thumb)) => {
                let image = egui::ColorImage::from_rgba_unmultiplied(
                    [thumb.width as usize, thumb.height as usize],
                    &thumb.pixels,
                );
                // 名字带上路径：同一份纹理名重复上传会被 egui 当成同一张。
                let name = format!(
                    "preview:{}",
                    self.path
                        .as_deref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default()
                );
                self.texture = Some(ctx.load_texture(name, image, egui::TextureOptions::LINEAR));
                self.rx = None;
            }
            Ok(Err(message)) => {
                self.failure = Some(message);
                self.rx = None;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.failure = Some("预览线程意外结束".to_string());
                self.rx = None;
            }
        }
    }

    fn loading(&self) -> bool {
        self.rx.is_some()
    }
}

impl eframe::App for WallpaperApp {
    /// egui 每帧调用一次。0.37 起必需方法是 `ui`（旧版是 `update`）。
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // Context 是 Arc 包装，clone 一次很便宜；这样后面既要用 ctx
        // 又要可变借用 self，不会撞上借用检查。
        let ctx = ui.ctx().clone();

        // 先把状态快照刷新一遍（有后台慢动作时它自己会跳过）。
        // 之后整帧的渲染都只读这份快照，不会再碰管理器那把可能被占着的锁。
        self.state.service.refresh_view();
        // 后台慢动作的结论：成功/失败都要翻译成提示条。
        self.poll_task_result(&ctx);

        // 支持把文件直接拖进窗口——比"点按钮找路径"快得多，且零依赖。
        self.handle_dropped_files(&ctx);
        // 壁纸库：拉配置、收扫描结果、按需发起扫描。
        self.sync_library(&ctx);
        // 大预览跟随"右栏要展示的文件"。
        let focused = self.focused();
        self.preview.sync(&ctx, focused.as_deref());
        self.preview.poll(&ctx);
        // 列表缩略图的加载结果。
        self.thumbs.pump(&ctx);
        // 定时确认壁纸窗口还在。Explorer 重启会让它消失，界面必须能发现。
        self.check_host_health(&ctx);
        // 托盘/第二个实例可能要求"把界面拿出来"，关窗也可能要求"收进托盘"。
        self.handle_tray_requests(&ctx);
        self.handle_close_request(&ctx);

        // 根 Ui 没有背景和边距，这里用 Frame 铺底色 + 留白，
        // 否则内容会贴着窗口边缘，背景露的是 clear color。
        let mut actions = Vec::new();
        egui::Frame::new()
            .fill(PAGE_BG)
            .inner_margin(egui::Margin::ZERO)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.set_height(ui.available_height());

                // 先切出上下两条，剩下的才是三栏——顺序反了面板会抢不到空间。
                egui::Panel::top("app_header")
                    .frame(egui::Frame::new().fill(PAGE_BG).inner_margin(egui::Margin {
                        left: 20,
                        right: 20,
                        top: 12,
                        bottom: 10,
                    }))
                    .show(ui, |ui| self.header(ui));

                egui::Panel::bottom("app_footer")
                    .frame(egui::Frame::new().fill(NAV_BG).inner_margin(egui::Margin {
                        left: 20,
                        right: 20,
                        top: 6,
                        bottom: 6,
                    }))
                    .show(ui, |ui| self.footer(ui));

                egui::Panel::left("app_nav")
                    .exact_size(NAV_WIDTH)
                    .resizable(false)
                    .frame(egui::Frame::new().fill(NAV_BG).inner_margin(egui::Margin {
                        left: 10,
                        right: 10,
                        top: 8,
                        bottom: 8,
                    }))
                    .show(ui, |ui| self.nav_panel(ui, &mut actions));

                egui::Panel::right("app_inspector")
                    .resizable(true)
                    .default_size(INSPECTOR_WIDTH)
                    .min_size(300.0)
                    .max_size(460.0)
                    .frame(egui::Frame::new().fill(CARD_BG).inner_margin(egui::Margin {
                        left: 16,
                        right: 16,
                        top: 12,
                        bottom: 12,
                    }))
                    .show(ui, |ui| self.inspector(ui, &mut actions));

                egui::CentralPanel::default()
                    .frame(egui::Frame::new().fill(PAGE_BG).inner_margin(egui::Margin {
                        left: 14,
                        right: 12,
                        top: 8,
                        bottom: 4,
                    }))
                    .show(ui, |ui| self.library_panel(ui, &mut actions));
            });

        if !actions.is_empty() {
            self.run_actions(&ctx, actions);
            // 动作可能改了配置（音量/收藏/目录/契合度），立刻刷一次快照，
            // 否则下一帧读到的是动作之前的值，滑条和星标会闪一下。
            self.state.service.refresh_view();
        }

        // 轮播设置不再是独立窗口：它画在「本地播放管理」tab 里面，
        // 所以这里只留一块遮罩（慢动作期间盖住所有面板并吃掉输入）。
        // loading 遮罩画在最后，盖住所有面板，顺便吃掉这期间的输入。
        if let Some(busy) = self.state.service.busy() {
            self.draw_busy_overlay(&ctx, &busy);
            // 转圈要动起来：没有输入时 egui 不会自己重绘。
            ctx.request_repaint_after(Duration::from_millis(60));
        }

        // 界面平时是"只在有事件时重绘"的。健康检查需要定时醒来，
        // 否则鼠标不动的时候永远轮不到它跑。
        ctx.request_repaint_after(HEALTH_CHECK_INTERVAL);
    }

    /// 让窗口的 clear color 跟随主题面板色。
    ///
    /// 不覆盖这个方法的话，内容之外的区域会露出发黑的默认清屏色，
    /// 视觉效果就是"内容浮在一块黑板上"，和白底卡片严重割裂。
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        let fill = visuals.panel_fill;
        [
            fill.r() as f32 / 255.0,
            fill.g() as f32 / 255.0,
            fill.b() as f32 / 255.0,
            1.0,
        ]
    }
}

impl WallpaperApp {
    /// 顶部标题区。
    fn header(&self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(
                    egui::RichText::new("动态视频壁纸")
                        .size(19.0)
                        .color(TEXT_MAIN)
                        .strong(),
                );
                ui.add_space(1.0);
                ui.label(
                    egui::RichText::new("把本地图片或视频设成桌面壁纸")
                        .size(11.5)
                        .color(TEXT_SUB),
                );
            });

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // 版本号做成淡淡的胶囊。
                egui::Frame::new()
                    .fill(egui::Color32::from_rgb(0xEC, 0xEF, 0xF3))
                    .corner_radius(egui::CornerRadius::same(10))
                    .inner_margin(egui::Margin {
                        left: 8,
                        right: 8,
                        top: 3,
                        bottom: 3,
                    })
                    .show(ui, |ui| {
                        ui.label(
                            egui::RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                                .size(11.0)
                                .color(TEXT_SUB),
                        );
                    });

                // 状态点：整个程序"现在有没有壁纸在生效"一眼可见。
                let (color, text) = self.headline();
                ui.label(egui::RichText::new(text).size(12.0).color(TEXT_SUB));
                dot(ui, color);
                ui.add_space(6.0);
            });
        });
    }

    /// 顶部状态胶囊要显示的（圆点色、文案）。
    fn headline(&self) -> (egui::Color32, String) {
        // 后台慢动作优先：这时的快照还是动作之前的状态，直接说"正在设置"
        // 比先显示旧结论、再突然翻成新结论要诚实得多。
        if let Some(busy) = self.state.service.busy() {
            return (DOT_ACTIVE, format!("{}…", busy.label));
        }

        let view = self.state.view();
        match view.active_kind {
            Some(WallpaperKind::Video) => {
                let color = match view.playback {
                    PlaybackState::Paused => DOT_IDLE,
                    PlaybackState::Failed => DOT_FAILED,
                    _ => DOT_ACTIVE,
                };
                (color, view.playback.label().to_string())
            }
            Some(WallpaperKind::Image) => (DOT_ACTIVE, "图片壁纸生效中".to_string()),
            None => match self.state.status {
                WallpaperStatus::Failed => (DOT_FAILED, "设置失败".to_string()),
                _ => (DOT_IDLE, "未设置壁纸".to_string()),
            },
        }
    }

    // ---- 左栏 ---------------------------------------------------------- //

    /// 左栏：三个 tab + 文件夹列表 + 扫描设置。
    fn nav_panel(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        // 扫描设置先切到底部：用 `with_layout(bottom_up)` 在内容多的时候
        // 会被挤出可视区（实测窗口矮一点就只剩半个勾选框），
        // 切一个真正的底部面板才不会随内容多少而漂移。
        egui::Panel::bottom("nav_bottom")
            .frame(egui::Frame::new().fill(NAV_BG).inner_margin(egui::Margin {
                left: 0,
                right: 0,
                top: 6,
                bottom: 2,
            }))
            .show(ui, |ui| {
                let mut recursive = self.nav.recursive;
                if ui
                    .checkbox(
                        &mut recursive,
                        egui::RichText::new("包含子文件夹").size(11.5),
                    )
                    .on_hover_text("关闭后「全部」只列各文件夹的第一层")
                    .changed()
                {
                    actions.push(Action::SetRecursive(recursive));
                }
                ui.label(
                    egui::RichText::new(format!("{} 个扫描目录", self.nav.folders.len()))
                        .size(10.5)
                        .color(TEXT_WEAK),
                );
            });

        ui.add_space(2.0);
        ui.label(egui::RichText::new("壁纸库").size(11.0).color(TEXT_WEAK));
        ui.add_space(6.0);

        let all_count = self.nav.all.len();
        let fav_count = self.nav.favorite_paths.len();
        let folder_count = self.nav.folders.len();
        let playlist_count = self.state.view().slideshow.items.len();

        for (tab, count) in [
            (Tab::All, all_count),
            (Tab::Favorites, fav_count),
            (Tab::Folders, folder_count),
            (Tab::Playback, playlist_count),
        ] {
            let selected = self.nav.tab == tab;
            let response = nav_item(ui, selected, tab.title(), count);
            if response.clicked() && !selected {
                self.nav.tab = tab;
                // 切到「全部」时如果还没扫过，立刻补一次。
                if tab == Tab::All && !self.nav.all_scanned {
                    self.nav.dirty = true;
                }
                // 根目录的补位交给 `sync_library` 统一做，这里不重复。
            }
            ui.add_space(2.0);
        }

        ui.add_space(8.0);
        ui.separator();
        ui.add_space(8.0);

        // 文件夹 tab 激活时，左栏下面列出所有已添加的目录。
        if self.nav.tab == Tab::Folders {
            ui.label(egui::RichText::new("文件夹").size(11.0).color(TEXT_WEAK));
            ui.add_space(4.0);

            if self.nav.folders.is_empty() {
                ui.label(
                    egui::RichText::new("还没有添加文件夹")
                        .size(11.5)
                        .color(TEXT_WEAK),
                );
            } else {
                let folders = self.nav.folders.clone();
                egui::ScrollArea::vertical()
                    .id_salt("nav_folders")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for folder in folders {
                            let active = self
                                .nav
                                .root
                                .as_deref()
                                .map(|root| same_path(root, &folder))
                                .unwrap_or(false);
                            // 一行里两个动作：点目录名 = 切过去看，点 × = 从库里移除。
                            // 分开成两个控件，才不会"想删却切过去了"。
                            ui.horizontal(|ui| {
                                let row_width = (ui.available_width() - 22.0).max(60.0);
                                if folder_row(ui, &folder, active, row_width) {
                                    self.nav.root = Some(folder.clone());
                                    self.nav.listing = DirListing::default();
                                    actions.push(Action::OpenDir(folder.clone()));
                                }
                                if ui
                                    .small_button("×")
                                    .on_hover_text("从这个库里移除（不会删磁盘上的文件）")
                                    .clicked()
                                {
                                    actions.push(Action::RemoveFolder(folder.clone()));
                                }
                            });
                            ui.add_space(2.0);
                        }
                    });
            }

            ui.add_space(6.0);
            if ui
                .add_sized(
                    [ui.available_width(), 28.0],
                    egui::Button::new("添加文件夹…"),
                )
                .clicked()
            {
                actions.push(Action::AddFolder);
            }
        } else {
            // 其他 tab 下给一句说明：为什么这里没有文件夹列表。
            ui.label(
                egui::RichText::new("在「文件夹目录」里可以添加或移除扫描目录")
                    .size(11.0)
                    .color(TEXT_WEAK),
            );
        }
    }

    // ---- 中栏 ---------------------------------------------------------- //

    /// 中栏：当前 tab 对应的内容列表。
    fn library_panel(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        let title = self.nav.tab.title();
        let (count, truncated) = match self.nav.tab {
            Tab::All => (self.nav.all.len(), self.nav.all_truncated),
            Tab::Favorites => (self.nav.favorites.len(), false),
            Tab::Folders => (
                self.nav.listing.files.len() + self.nav.listing.folders.len(),
                self.nav.listing.truncated,
            ),
            Tab::Playback => (self.state.view().slideshow.items.len(), false),
        };

        // ── 工具条 ──
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(title)
                    .size(15.0)
                    .color(TEXT_MAIN)
                    .strong(),
            );
            ui.add_space(6.0);
            // 播放管理页上要是也写「N 项」，很容易被读成"轮播清单里只有 N 项"。
            // 这一页换成直接报轮播状态，信息更有用。
            let summary = match self.nav.tab {
                Tab::Playback => {
                    let slideshow = self.state.view().slideshow;
                    if slideshow.enabled {
                        format!("轮播 · {}", slideshow.interval_label())
                    } else {
                        "轮播未开启".to_string()
                    }
                }
                _ => format!("{count} 项"),
            };
            ui.label(egui::RichText::new(summary).size(11.5).color(TEXT_WEAK));

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("刷新").on_hover_text("重新扫描文件夹").clicked() {
                    actions.push(Action::Refresh);
                }
                if ui
                    .button("打开文件…")
                    .on_hover_text("直接选一个壁纸文件")
                    .clicked()
                {
                    actions.push(Action::ChooseFile);
                }
                // 扫描中给个轻提示，避免用户以为点了没反应。
                if self.nav.scan_all.is_some() || self.nav.scan_dir.is_some() {
                    ui.label(egui::RichText::new("扫描中…").size(11.0).color(ACCENT));
                }
            });
        });

        // ── 轮播入口（在「打开文件…」「刷新」下面，靠右一小块）──
        //
        // 它不再"打开一个窗口"，而是跳到「本地播放管理」并滚到轮播那一段。
        // 一份设置只留一处界面，就不会出现两边的值对不上。
        // 已经在那一页时干脆不画：一个通向当前页的按钮没有意义。
        //
        // 坑：不能直接在竖向布局里 `with_layout(right_to_left)`——那个子区域会
        // 拿满剩余**高度**，后面的内容会被整块挤出可视区（表现为中栏全空）。
        // 所以套一层 `horizontal`，再用留白把它顶到右边。
        if self.nav.tab != Tab::Playback {
            ui.add_space(4.0);
            let slideshow = self.state.view().slideshow;
            ui.horizontal(|ui| {
                let lead = (ui.available_width() - SLIDESHOW_CHIP_WIDTH).max(0.0);
                ui.add_space(lead);
                if self.slideshow_chip(ui, &slideshow) {
                    self.nav.tab = Tab::Playback;
                    self.scroll_to_slideshow = true;
                }
            });
            ui.add_space(4.0);
        }

        // ── 目录面包屑（只在文件夹视图显示）──
        if self.nav.tab == Tab::Folders {
            self.breadcrumb(ui, actions);
        }

        ui.add_space(6.0);

        if truncated {
            ui.label(
                egui::RichText::new("文件太多，只列出了一部分。可以用「文件夹目录」逐层查看。")
                    .size(11.0)
                    .color(TEXT_WEAK),
            );
            ui.add_space(4.0);
        }

        // ── 内容 ──
        let selected = self.nav.selected.clone();
        let active = self.active_wallpaper();
        let missing = self.nav.favorites_missing.clone();
        let favorites = self.nav.favorite_set.clone();

        match self.nav.tab {
            Tab::All => {
                if self.nav.all.is_empty() {
                    self.empty_hint(
                        ui,
                        if self.nav.folders.is_empty() {
                            "还没有添加文件夹。到「文件夹目录」里点「添加文件夹…」，\
                             或者直接点右上角的「打开文件…」选一个壁纸。"
                        } else if self.nav.scan_all.is_some() {
                            "正在扫描文件夹…"
                        } else {
                            "这些文件夹里没找到图片或视频。支持 png / jpg / bmp / webp / \
                             mp4 / webm / mkv / mov / gif。"
                        },
                    );
                } else {
                    let clicked = draw_grid(
                        ui,
                        Tab::All.scroll_id(),
                        &self.nav.all,
                        selected.as_deref(),
                        active.as_deref(),
                        &favorites,
                        &missing,
                        &mut self.thumbs,
                    );
                    if let Some(path) = clicked {
                        actions.push(Action::Select(path));
                    }
                }
            }
            Tab::Favorites => {
                if self.nav.favorites.is_empty() {
                    self.empty_hint(
                        ui,
                        "还没有收藏。选中一个文件后点右栏的「☆ 收藏」即可。\
                         收藏只是做个标记，不会复制或移动文件。",
                    );
                } else {
                    let clicked = draw_grid(
                        ui,
                        Tab::Favorites.scroll_id(),
                        &self.nav.favorites,
                        selected.as_deref(),
                        active.as_deref(),
                        &favorites,
                        &missing,
                        &mut self.thumbs,
                    );
                    if let Some(path) = clicked {
                        actions.push(Action::Select(path));
                    }
                }
            }
            Tab::Folders => {
                // 子文件夹单独一行胶囊，和文件格子分开：它们的动作是"进入"，
                // 不是"选中后应用"，混在一起会让人误点。
                if !self.nav.listing.folders.is_empty() {
                    let folders = self.nav.listing.folders.clone();
                    ui.horizontal_wrapped(|ui| {
                        for folder in folders {
                            let name = display_name(&folder);
                            if ui
                                .add(
                                    egui::Button::new(
                                        egui::RichText::new(format!("📁 {name}")).size(12.0),
                                    )
                                    .min_size(egui::vec2(0.0, 26.0)),
                                )
                                .clicked()
                            {
                                actions.push(Action::OpenDir(folder));
                            }
                        }
                    });
                    ui.add_space(6.0);
                }

                if self.nav.listing.files.is_empty() {
                    self.empty_hint(
                        ui,
                        if self.nav.root.is_none() {
                            "左边还没有添加文件夹。点「添加文件夹…」挑一个存壁纸的目录。"
                        } else if self.nav.scan_dir.is_some() {
                            "正在读取目录…"
                        } else {
                            "这个文件夹里没有壁纸文件。可以点上面的子文件夹进去看看。"
                        },
                    );
                } else {
                    let clicked = draw_grid(
                        ui,
                        Tab::Folders.scroll_id(),
                        &self.nav.listing.files,
                        selected.as_deref(),
                        active.as_deref(),
                        &favorites,
                        &missing,
                        &mut self.thumbs,
                    );
                    if let Some(path) = clicked {
                        actions.push(Action::Select(path));
                    }
                }
            }
            Tab::Playback => self.playback_panel(ui, actions),
        }
    }

    /// 中栏的「本地播放管理」：在播视频 + 轮播设置。
    ///
    /// 轮播设置原本是个独立窗口，现在整段挪进这一页：它本来就是"播放"这件事的
    /// 配置（放什么、多久换一次），和"现在在放什么"放在一起才连得上。
    /// 也因此这一页会变长，外面必须套滚动区。
    fn playback_panel(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        let view = self.state.view();
        // 先把一次性标志取走并清掉：滚动请求只应生效一帧。
        let mut scroll_to_slideshow = self.scroll_to_slideshow;
        self.scroll_to_slideshow = false;

        egui::ScrollArea::vertical()
            .id_salt(Tab::Playback.scroll_id())
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add_space(2.0);

                // ── 正在播放 ──
                ui.label(egui::RichText::new("正在播放").size(11.0).color(TEXT_WEAK));
                ui.add_space(4.0);

                match view.video.clone() {
                    Some(path) => {
                        egui::Frame::new()
                            .fill(CARD_BG)
                            .corner_radius(egui::CornerRadius::same(10))
                            .stroke(egui::Stroke::new(1.0, BORDER))
                            .inner_margin(egui::Margin::same(12))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(
                                    egui::RichText::new(display_name(&path))
                                        .size(13.5)
                                        .color(TEXT_MAIN)
                                        .strong(),
                                );
                                ui.add_space(2.0);
                                ui.label(
                                    egui::RichText::new(ellipsize(&path.display().to_string(), 54))
                                        .size(10.5)
                                        .color(TEXT_WEAK),
                                );

                                ui.add_space(8.0);
                                ui.horizontal(|ui| {
                                    if view.has_host {
                                        let text = if view.paused {
                                            "继续播放"
                                        } else {
                                            "暂停"
                                        };
                                        if ui
                                            .add_sized([76.0, 26.0], egui::Button::new(text))
                                            .clicked()
                                        {
                                            actions.push(Action::TogglePause);
                                        }
                                        if ui
                                            .add_sized([84.0, 26.0], egui::Button::new("停止壁纸"))
                                            .clicked()
                                        {
                                            actions.push(Action::StopWallpaper);
                                        }
                                    } else {
                                        // 宿主没了（Explorer 重启/被外部关掉）：
                                        // 记录还在，给一个"重新播放"比显示"已停止"有用。
                                        if ui
                                            .add_sized([100.0, 26.0], egui::Button::new("重新播放"))
                                            .clicked()
                                        {
                                            actions.push(Action::ApplyPath(path.clone()));
                                        }
                                        ui.label(
                                            egui::RichText::new("播放器未运行")
                                                .size(11.0)
                                                .color(TEXT_WEAK),
                                        );
                                    }

                                    ui.add_space(6.0);
                                    // 勾选框叫"有声"，内部存的是 muted，取反。
                                    let mut audible = !view.muted;
                                    if ui
                                        .checkbox(
                                            &mut audible,
                                            egui::RichText::new("有声").size(12.0),
                                        )
                                        .changed()
                                    {
                                        actions.push(Action::SetMuted(!audible));
                                    }
                                });

                                ui.add_space(6.0);
                                ui.label(
                                    egui::RichText::new(
                                        "这段视频的时长/进度不做界面，播放器不暴露时间轴。",
                                    )
                                    .size(10.5)
                                    .color(TEXT_WEAK),
                                );
                            });
                    }
                    None => {
                        self.empty_hint(
                            ui,
                            "当前没有视频壁纸在播放。到「全部本地壁纸」里挑一个视频，\
                             点右栏的「设为桌面壁纸」。",
                        );
                    }
                }

                // ── 轮播 ──
                ui.add_space(16.0);
                let header = ui.label(egui::RichText::new("轮播").size(11.0).color(TEXT_WEAK));
                if scroll_to_slideshow {
                    // 从工具条的胶囊跳过来：把这一段顶到视口最上面。
                    header.scroll_to_me(Some(egui::Align::TOP));
                    scroll_to_slideshow = false;
                }
                ui.add_space(4.0);
                self.slideshow_section(ui, &view.slideshow, actions);

                // ── 屏幕保护 ──
                //
                // 放在轮播下面：屏保放的正是轮播清单里的东西，顺序上先有内容、
                // 再有"空闲时把它铺满整屏"这个开关。
                ui.add_space(16.0);
                ui.label(egui::RichText::new("屏幕保护").size(11.0).color(TEXT_WEAK));
                ui.add_space(4.0);
                self.screensaver_section(ui);

                ui.add_space(10.0);
            });
    }

    /// 轮播入口：工具条右下角的一小块，返回是否被点击。
    ///
    /// 刻意不做成整行：它是个**设置入口**，不是内容。占满一行会和下面
    /// 的文件网格抢视觉重量，看起来像一条筛选条件。
    fn slideshow_chip(&self, ui: &mut egui::Ui, settings: &Slideshow) -> bool {
        let label = if settings.enabled {
            format!("轮播 · {}", settings.interval_label())
        } else {
            "轮播 · 未开启".to_string()
        };
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(SLIDESHOW_CHIP_WIDTH, 26.0), egui::Sense::click());
        let painter = ui.painter();

        painter.rect_filled(
            rect,
            13.0,
            if response.hovered() {
                TILE_HOVER
            } else {
                CARD_BG
            },
        );
        painter.rect_stroke(
            rect,
            13.0,
            egui::Stroke::new(1.0, BORDER),
            egui::StrokeKind::Inside,
        );

        let dot = egui::pos2(rect.left() + 12.0, rect.center().y);
        painter.circle_filled(
            dot,
            3.0,
            if settings.enabled {
                DOT_ACTIVE
            } else {
                TEXT_WEAK
            },
        );
        painter.text(
            egui::pos2(dot.x + 7.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            egui::FontId::proportional(11.5),
            if settings.enabled {
                TEXT_MAIN
            } else {
                TEXT_SUB
            },
        );

        response
            .on_hover_text("去「本地播放管理」里改轮播：间隔 / 顺序 / 轮播哪些图")
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .clicked()
    }

    /// 「本地播放管理」里的轮播设置段。
    ///
    /// 所有改动都"立刻提交"，没有确定/取消：配置写盘是几毫秒的事，
    /// 多一个确认按钮只会让人怀疑"是不是没保存"。
    fn slideshow_section(
        &mut self,
        ui: &mut egui::Ui,
        settings: &Slideshow,
        actions: &mut Vec<Action>,
    ) {
        // 慢动作期间禁用整块控件：那些动作都要写管理器，而锁在后台线程手上。
        let busy = self.state.service.busy().is_some();
        let remaining = self.state.service.slideshow_remaining();
        // 格子里要标出"哪张正在右栏里看"。先克隆出来：下面要可变借用缩略图缓存。
        let selected = self.nav.selected.clone();
        let mut preview: Option<PathBuf> = None;
        let mut remove: Option<PathBuf> = None;
        let mut add = false;

        egui::Frame::new()
            .fill(CARD_BG)
            .corner_radius(egui::CornerRadius::same(10))
            .stroke(egui::Stroke::new(1.0, BORDER))
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.add_enabled_ui(!busy, |ui| {
                    ui.spacing_mut().item_spacing.y = 8.0;

                    // ── 开关 + 运行状态 ──
                    ui.horizontal(|ui| {
                        let mut enabled = settings.enabled;
                        if ui
                            .checkbox(&mut enabled, egui::RichText::new("启用轮播").size(13.0))
                            .changed()
                        {
                            let mut next = settings.clone();
                            next.enabled = enabled;
                            actions.push(Action::SetSlideshow(next));
                        }

                        // 右对齐的状态行：开没开、还有多久换，一眼就能看到。
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let text = if settings.enabled {
                                match remaining {
                                    Some(left) => {
                                        format!("● 运行中 · 下一张约 {} 秒后", left.as_secs() + 1)
                                    }
                                    // 刚开启时线程还没算出下一次的时间，
                                    // 如实说"等计时"，不要编一个 0。
                                    None => "● 运行中 · 等待计时开始".to_string(),
                                }
                            } else {
                                "○ 未开启".to_string()
                            };
                            ui.label(egui::RichText::new(text).size(11.0).color(
                                if settings.enabled {
                                    TEXT_SUB
                                } else {
                                    TEXT_WEAK
                                },
                            ));
                        });
                    });
                    ui.label(
                        egui::RichText::new(if settings.enabled {
                            "关掉界面也不影响：轮播跑在独立线程里。"
                        } else {
                            "开启后会按下面的间隔，在下面这份清单里自动换桌面壁纸。"
                        })
                        .size(11.0)
                        .color(TEXT_WEAK),
                    );

                    ui.separator();

                    // ── 间隔 ──
                    ui.label(egui::RichText::new("切换间隔").size(12.0).color(TEXT_SUB));
                    // 手动按 4 个一行切：交给 `horizontal_wrapped` 自动换行会得到
                    // 5+2 这种参差的排布，看着像没对齐。
                    for row in SLIDESHOW_PRESETS.chunks(4) {
                        ui.horizontal(|ui| {
                            for &preset in row {
                                let chosen = settings.interval_secs == preset;
                                let text = egui::RichText::new(interval_label(preset))
                                    .size(11.5)
                                    .color(if chosen {
                                        egui::Color32::WHITE
                                    } else {
                                        TEXT_SUB
                                    });
                                if ui
                                    .add(
                                        egui::Button::new(text)
                                            .fill(if chosen { ACCENT } else { CARD_BG })
                                            .min_size(egui::vec2(62.0, 26.0)),
                                    )
                                    .clicked()
                                    && !chosen
                                {
                                    let mut next = settings.clone();
                                    next.interval_secs = preset;
                                    actions.push(Action::SetSlideshow(next));
                                }
                            }
                        });
                    }

                    // ── 顺序 ──
                    let mut shuffle = settings.shuffle;
                    if ui
                        .checkbox(&mut shuffle, egui::RichText::new("随机顺序").size(12.0))
                        .on_hover_text("不打乱的话按添加顺序一张张过")
                        .changed()
                    {
                        let mut next = settings.clone();
                        next.shuffle = shuffle;
                        actions.push(Action::SetSlideshow(next));
                    }

                    // ── 过渡效果 ──
                    //
                    // 分两行：上面选"淡不淡"，下面选"淡多久"。效果为「关闭」时
                    // 时长那行不画——没有动作可调的时候摆三个按钮只会让人犹豫。
                    ui.label(egui::RichText::new("过渡效果").size(12.0).color(TEXT_SUB));

                    let effect_chip = |ui: &mut egui::Ui, text: &str, chosen: bool| {
                        ui.add(
                            egui::Button::new(egui::RichText::new(text).size(11.5).color(
                                if chosen {
                                    egui::Color32::WHITE
                                } else {
                                    TEXT_SUB
                                },
                            ))
                            .fill(if chosen { ACCENT } else { CARD_BG })
                            .min_size(egui::vec2(72.0, 26.0)),
                        )
                    };

                    ui.horizontal_wrapped(|ui| {
                        for &(effect, tip) in TRANSITION_EFFECTS.iter() {
                            let chosen = settings.transition == effect;
                            if effect_chip(ui, effect.label(), chosen)
                                .on_hover_text(tip)
                                .clicked()
                                && !chosen
                            {
                                let mut next = settings.clone();
                                next.transition = effect;
                                actions.push(Action::SetSlideshow(next));
                            }
                        }
                    });

                    if settings.transition != Transition::None {
                        // 配置里的时长可能不是预设值（手改配置、或以后调过预设表）。
                        // 这时高亮**最接近**的那一档，而不是三个按钮全不亮——
                        // 全不亮会被读成"我的设置丢了"。
                        let active = TRANSITION_DURATIONS
                            .iter()
                            .min_by_key(|(ms, _)| settings.transition_ms.abs_diff(*ms))
                            .map(|(ms, _)| *ms);

                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("时长").size(11.0).color(TEXT_WEAK));
                            ui.add_space(2.0);
                            for &(ms, text) in TRANSITION_DURATIONS.iter() {
                                let chosen = active == Some(ms);
                                if ui
                                    .add(
                                        egui::Button::new(
                                            egui::RichText::new(text).size(11.5).color(if chosen {
                                                egui::Color32::WHITE
                                            } else {
                                                TEXT_SUB
                                            }),
                                        )
                                        .fill(if chosen { ACCENT } else { CARD_BG })
                                        .min_size(egui::vec2(62.0, 26.0)),
                                    )
                                    .on_hover_text(
                                        "新画面从全透明到完全不透明用多久，按钮上就是总时长",
                                    )
                                    .clicked()
                                    && !chosen
                                {
                                    let mut next = settings.clone();
                                    next.transition_ms = ms;
                                    actions.push(Action::SetSlideshow(next));
                                }
                            }
                        });
                        ui.add_space(6.0);
                        ui.label(
                            egui::RichText::new(
                                "过渡发生在壁纸层内部：只有画面本身在动，桌面图标、任务栏、\
                                 已打开的窗口都不受影响。只对轮播自动换图生效，「立即切换一张」\
                                 和手动设壁纸永远是瞬时的。轮到视频时会先定格当前这一帧再演，\
                                 过渡那几百毫秒里画面是静止的。",
                            )
                            .size(10.5)
                            .color(TEXT_WEAK),
                        );
                    }

                    ui.separator();

                    // ── 轮播图片（唯一的取图来源）──
                    //
                    // 不再有「全部壁纸 / 已收藏」这类范围：轮播就是"我挑的这几张"。
                    // 少一个选项，就少一种"开着却轮的不是我以为的图"的困惑。
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("轮播图片").size(12.0).color(TEXT_SUB));
                        ui.add_space(2.0);
                        ui.label(
                            egui::RichText::new(format!("共 {} 张", settings.items.len()))
                                .size(11.0)
                                .color(TEXT_WEAK),
                        );
                    });

                    if settings.items.is_empty() {
                        ui.label(
                            egui::RichText::new(
                                "还没有图片。轮播只轮这里加进来的图：点下面的「＋」一次多选。",
                            )
                            .size(11.0)
                            .color(TEXT_WEAK),
                        );
                    }

                    // 缩略图格子：确认"我挑的是哪几张"，点一下在右栏看大图。
                    // 清单为空时这里只剩末尾那个「＋」格子，所以不用单独分支。
                    playlist_grid(
                        ui,
                        &settings.items,
                        selected.as_deref(),
                        &mut self.thumbs,
                        &mut preview,
                        &mut remove,
                        &mut add,
                    );

                    let missing = settings.items.iter().filter(|path| !path.is_file()).count();
                    if missing > 0 {
                        ui.label(
                            egui::RichText::new(format!(
                                "有 {missing} 个文件找不到了，轮播会跳过它们"
                            ))
                            .size(10.5)
                            .color(NOTICE_ERR_TEXT),
                        );
                    }

                    ui.separator();

                    ui.label(
                        egui::RichText::new(
                            "视频会一直循环播放，到切换间隔再换下一个；换视频比换图片慢一点。",
                        )
                        .size(10.5)
                        .color(TEXT_WEAK),
                    );

                    ui.add_space(2.0);
                    if ui
                        .add_sized(
                            [124.0, 28.0],
                            egui::Button::new(egui::RichText::new("立即切换一张").size(12.0)),
                        )
                        .on_hover_text("不用等间隔到点，现在就让轮播换下一张")
                        .clicked()
                    {
                        actions.push(Action::SlideshowNext);
                    }
                });
            });

        // 点格子 = 选中（右栏立刻出大图），点 × = 从清单移除。
        // 统一在画完之后提交：闭包里同时可变借用 `thumbs` 和 `self.state` 会撞车。
        if let Some(path) = preview {
            actions.push(Action::Select(path));
        }
        if let Some(path) = remove {
            actions.push(Action::RemoveSlideshowImage(path));
        }
        if add {
            actions.push(Action::AddSlideshowImages);
        }
    }

    /// 「屏幕保护」面板：把「用哪个 .scr、空闲多久启动、恢复时是否登录」
    /// 直接写进系统，改的是控制面板那个对话框的同一组值。
    ///
    /// 为什么不自己存一份配置：这几项**本来就是系统设置**，权威在注册表。
    /// 存副本只会多出"配置里说 5 分钟、系统里其实是 10 分钟"这种分叉。
    fn screensaver_section(&mut self, ui: &mut egui::Ui) {
        // 第一次画这块才去读注册表。之后只在操作后重读，不是每帧读。
        if !self.screensaver.loaded {
            self.run_scr_action(ScrAction::Reload);
        }

        let Some(snapshot) = self.screensaver.snapshot.clone() else {
            if let Some(error) = &self.screensaver.error {
                ui.label(
                    egui::RichText::new(format!("读不到系统屏保设置：{error}"))
                        .size(11.0)
                        .color(NOTICE_ERR_TEXT),
                );
                if ui.button("重试").clicked() {
                    self.run_scr_action(ScrAction::Reload);
                }
            }
            return;
        };

        let settings = snapshot.settings.clone();
        let locked = snapshot.locked;
        let installed = settings.program.as_deref().is_some_and(scr::is_installed);
        let minutes = scr::minutes_of(settings.timeout_secs);
        // 操作先攒在局部变量里，画完再执行：闭包里同时可变借用
        // `self.screensaver` 和读 `self.thumbs` 会撞车。
        let error = self.screensaver.error.clone();
        let mut action: Option<ScrAction> = None;

        egui::Frame::new()
            .fill(CARD_BG)
            .corner_radius(egui::CornerRadius::same(10))
            .stroke(egui::Stroke::new(1.0, BORDER))
            .inner_margin(egui::Margin::same(12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 8.0;

                // ── 标题 + 装没装 ──
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("屏幕保护")
                            .size(13.0)
                            .color(TEXT_MAIN)
                            .strong(),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let (text, color) = if installed {
                            ("● 已装到系统", TEXT_SUB)
                        } else {
                            ("○ 未安装", TEXT_WEAK)
                        };
                        ui.label(egui::RichText::new(text).size(11.0).color(color));
                    });
                });

                match (&settings.program, installed) {
                    (Some(path), true) => {
                        let full = path.display().to_string();
                        ui.label(
                            egui::RichText::new(ellipsize(&full, 52))
                                .size(10.5)
                                .color(TEXT_WEAK),
                        )
                        .on_hover_text(full);
                    }
                    (Some(path), false) => {
                        ui.label(
                            egui::RichText::new(format!(
                                "注册表指着的 {} 已经不见了，重新装一次就好。",
                                ellipsize(&path.display().to_string(), 40)
                            ))
                            .size(10.5)
                            .color(NOTICE_ERR_TEXT),
                        );
                    }
                    (None, _) => {
                        ui.label(
                            egui::RichText::new(
                                "装到系统之后，空闲到点会自动全屏播放当前轮播清单；\
                                 视频静音，动一下鼠标或按任意键退出。",
                            )
                            .size(10.5)
                            .color(TEXT_WEAK),
                        );
                    }
                }

                ui.separator();

                // ── 系统当前状态（只读）──
                // 等待时间和「恢复时是否登录」由 Windows 自带的屏保对话框管，
                // 这里只显示现状：两条设置各存一份，迟早会分叉。
                let timeout = if minutes == 0 {
                    "从不自动启动".to_string()
                } else {
                    format!("空闲 {minutes} 分钟后启动")
                };
                ui.label(
                    egui::RichText::new(format!(
                        "系统当前：{timeout} · {}",
                        if settings.secure {
                            "恢复时要求登录"
                        } else {
                            "恢复时直接回到桌面"
                        }
                    ))
                    .size(12.0)
                    .color(TEXT_SUB),
                );
                if minutes == 0 {
                    ui.label(
                        egui::RichText::new(
                            "等待时间是 0，装了也不会启动——先去系统设置里把「等待」调大。",
                        )
                        .size(10.5)
                        .color(NOTICE_ERR_TEXT),
                    );
                }
                ui.label(
                    egui::RichText::new(
                        "这两项用 Windows 自带的屏保设置，这里只负责把本程序装进去。",
                    )
                    .size(10.5)
                    .color(TEXT_WEAK),
                );

                ui.separator();

                // ── 操作 ──
                ui.horizontal_wrapped(|ui| {
                    let install_label = if installed {
                        "重新安装"
                    } else {
                        "装到系统"
                    };
                    if ui
                        .add_enabled(
                            !locked.program,
                            egui::Button::new(egui::RichText::new(install_label).size(12.0))
                                .min_size(egui::vec2(104.0, 28.0)),
                        )
                        .on_hover_text("在程序旁边补一个 .scr，并把它设成系统当前屏保")
                        .clicked()
                    {
                        action = Some(ScrAction::Install);
                    }
                    if installed
                        && ui
                            .add_sized(
                                [96.0, 28.0],
                                egui::Button::new(egui::RichText::new("从系统移除").size(12.0)),
                            )
                            .on_hover_text("清掉 SCRNSAVE.EXE 并关掉屏保开关，等待时间保留")
                            .clicked()
                    {
                        action = Some(ScrAction::Uninstall);
                    }
                    if ui
                        .add_sized(
                            [140.0, 28.0],
                            egui::Button::new(egui::RichText::new("Windows 屏保设置").size(12.0)),
                        )
                        .on_hover_text(
                            "打开系统自带的屏保对话框：等待时间、恢复时登录、预览都在那里",
                        )
                        .clicked()
                    {
                        action = Some(ScrAction::OpenSystemDialog);
                    }
                    if ui
                        .add_sized(
                            [64.0, 28.0],
                            egui::Button::new(egui::RichText::new("刷新").size(12.0)),
                        )
                        .on_hover_text("在系统对话框里改过之后，点这里同步回来")
                        .clicked()
                    {
                        action = Some(ScrAction::Reload);
                    }
                });

                if locked.program || locked.active {
                    ui.label(
                        egui::RichText::new("屏保程序或开关由组策略管理，这里装了也不会生效。")
                            .size(10.5)
                            .color(NOTICE_ERR_TEXT),
                    );
                }

                if let Some(error) = &error {
                    ui.label(
                        egui::RichText::new(format!("刚才那步没成功：{error}"))
                            .size(10.5)
                            .color(NOTICE_ERR_TEXT),
                    );
                }

                ui.label(
                    egui::RichText::new(
                        "到点没启动？先看上面的等待时间是不是 0，再看 设置 → 系统 → 电源 里\
                         「关闭屏幕」的时间——屏幕先睡过去，屏保就没机会出来。",
                    )
                    .size(10.5)
                    .color(TEXT_WEAK),
                );
            });

        if let Some(action) = action {
            self.run_scr_action(action);
        }
    }

    /// 执行一次屏保设置操作，并把结果（或失败原因）写回面板状态。
    ///
    /// 一律以**回读**为结果：被组策略拦下、被系统夹到合法范围之后，界面显示
    /// 的应该是我真实做到的那一步，而不是我请求的那一步。
    fn run_scr_action(&mut self, action: ScrAction) {
        // 打开系统对话框不改变任何状态：送用户过去就够了，回来点「刷新」同步。
        if matches!(action, ScrAction::OpenSystemDialog) {
            self.screensaver.error = scr::open_system_dialog()
                .err()
                .map(|err| format!("{err:#}"));
            return;
        }

        let result = match action {
            ScrAction::Install => scr::install(),
            ScrAction::Uninstall => scr::uninstall(),
            ScrAction::Reload => scr::read(),
            ScrAction::OpenSystemDialog => unreachable!("上面已经提前返回"),
        };

        self.screensaver.loaded = true;
        match result {
            Ok(snapshot) => {
                self.screensaver.snapshot = Some(snapshot);
                self.screensaver.error = None;
            }
            Err(err) => {
                // 保留上一次的快照：一次读失败不该让整块面板空掉。
                self.screensaver.error = Some(format!("{err:#}"));
            }
        }
    }

    /// 目录视图的面包屑：从根目录到当前层，每一段可点。
    fn breadcrumb(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        let Some(current) = self.nav.current.clone() else {
            return;
        };
        let root = self.nav.root.clone();

        ui.horizontal_wrapped(|ui| {
            let can_go_up = root
                .as_deref()
                .map(|r| !same_path(r, &current))
                .unwrap_or(false);
            if can_go_up
                && ui
                    .add(
                        egui::Button::new(egui::RichText::new("↑ 上一级").size(11.5))
                            .min_size(egui::vec2(0.0, 24.0)),
                    )
                    .clicked()
            {
                actions.push(Action::GoUp);
            }

            // 相对根目录的层级：从根开始逐段拼回去。
            let base = root.clone().unwrap_or_else(|| current.clone());
            ui.label(
                egui::RichText::new(format!("📁 {}", base.display()))
                    .size(11.0)
                    .color(TEXT_SUB),
            );
            if let Ok(rest) = current.strip_prefix(&base) {
                let mut walked = base.clone();
                for part in rest.components() {
                    walked.push(part.as_os_str());
                    ui.label(egui::RichText::new("›").size(11.0).color(TEXT_WEAK));
                    let label = part.as_os_str().to_string_lossy().into_owned();
                    if ui
                        .add(
                            egui::Button::new(egui::RichText::new(label).size(11.0))
                                .min_size(egui::vec2(0.0, 22.0)),
                        )
                        .clicked()
                    {
                        actions.push(Action::OpenDir(walked.clone()));
                    }
                }
            }
        });
    }

    /// 空列表时的说明文字。
    ///
    /// 只写说明、不放按钮：按钮已经在工具条上了，重复放一份反而让人分不清
    /// 该点哪个。空态文案必须说出"下一步做什么"，否则等于什么都没说。
    fn empty_hint(&self, ui: &mut egui::Ui, text: &str) {
        ui.add_space(40.0);
        ui.vertical_centered(|ui| {
            ui.label(
                egui::RichText::new("这里还是空的")
                    .size(14.0)
                    .color(TEXT_SUB),
            );
            ui.add_space(6.0);
            ui.label(egui::RichText::new(text).size(12.0).color(TEXT_WEAK));
        });
    }

    // ---- 右栏 ---------------------------------------------------------- //

    /// 右栏：实时预览 + 当前文件参数。
    fn inspector(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        let focused = self.focused();
        let active = self.active_wallpaper();
        let kind = focused.as_deref().and_then(classify);

        // 先取快照，闭包里就不用一边读 self 一边收集动作。
        let texture = self.preview.texture.clone();
        let loading = self.preview.loading();
        let failure = self.preview.failure.clone();

        // 视频播放器状态。只在真的有宿主时显示播放控制。
        // 全部读快照：设置壁纸期间管理器锁在后台，读它会卡住整帧。
        let view = self.state.view();
        let has_host = view.has_host;
        let paused = view.paused;
        let playback = view.playback;
        let (fit, volume, muted) = (view.image_fit, view.volume, view.muted);
        let is_favorite = focused
            .as_deref()
            .map(|path| self.state.is_favorite(path))
            .unwrap_or(false);
        let busy = self.state.service.busy();
        let applied = match (&focused, &active) {
            (Some(target), Some(current)) => same_path(target, current),
            _ => false,
        };

        let mut volume_draft = self.state.volume_draft;
        let mut submit_volume = None;
        let mut submit_muted = None;
        // 后台慢动作期间其余参数一律禁用：它们都要写管理器，
        // 这时候点下去只会被遮罩吞掉，不如直接画成不可用。
        let interactive = busy.is_none();

        egui::ScrollArea::vertical()
            .id_salt("inspector_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.label(egui::RichText::new("预览").size(11.0).color(TEXT_WEAK));
                ui.add_space(6.0);
                preview_block(ui, texture.as_ref(), loading, failure.as_deref());
                ui.add_space(10.0);

                match &focused {
                    Some(path) => {
                        ui.label(
                            egui::RichText::new(display_name(path))
                                .size(14.5)
                                .color(TEXT_MAIN)
                                .strong(),
                        );
                        ui.add_space(3.0);
                        ui.horizontal(|ui| {
                            if let Some(kind) = kind {
                                ui.label(kind_badge(kind));
                            }
                            if applied {
                                ui.add_space(4.0);
                                ui.label(
                                    egui::RichText::new("正在使用").size(11.0).color(DOT_ACTIVE),
                                );
                            }
                        });
                        ui.add_space(3.0);
                        ui.label(
                            egui::RichText::new(path.display().to_string())
                                .size(10.5)
                                .color(TEXT_WEAK),
                        );

                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            // 主按钮：整宽，强调色，是右栏唯一的"执行"动作。
                            // 后台正在跑时它变成"正在设置…"并禁用——按钮自己
                            // 就是最靠近鼠标的那个 loading，比只在屏幕中间转圈
                            // 更清楚"我刚才点的那一下已经被接住了"。
                            let running = busy.is_some();
                            let label = if running {
                                "正在设置…"
                            } else if applied {
                                "重新应用"
                            } else {
                                "设为桌面壁纸"
                            };
                            if ui
                                .add_enabled(
                                    !running,
                                    egui::Button::new(
                                        egui::RichText::new(label)
                                            .size(13.5)
                                            .color(egui::Color32::WHITE),
                                    )
                                    .fill(ACCENT),
                                )
                                .on_hover_text(if running {
                                    "后台正在设置，完成后会自动刷新状态"
                                } else {
                                    "图片直接铺到桌面；视频会起播放器挂到壁纸层"
                                })
                                .clicked()
                            {
                                actions.push(Action::Apply);
                            }
                            let star = if is_favorite {
                                "★ 已收藏"
                            } else {
                                "☆ 收藏"
                            };
                            if ui
                                .add_enabled(
                                    !running,
                                    egui::Button::new(egui::RichText::new(star).size(12.0)),
                                )
                                .clicked()
                            {
                                actions.push(Action::ToggleFavorite);
                            }
                        });
                    }
                    None => {
                        ui.label(
                            egui::RichText::new("还没有选择壁纸")
                                .size(14.0)
                                .color(TEXT_SUB),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new(
                                "在左边点一个文件，或者点上面工具条里的「打开文件…」。\
                                 也可以把文件直接拖进窗口。",
                            )
                            .size(11.5)
                            .color(TEXT_WEAK),
                        );
                    }
                }

                ui.add_space(14.0);
                ui.separator();
                ui.add_space(10.0);

                // ── 画面参数：位置填充（图片和视频都按它铺） ──
                if kind.is_some() {
                    ui.label(egui::RichText::new("位置填充").size(11.0).color(TEXT_WEAK));
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        for option in WallpaperFit::ALL {
                            let chosen = option == fit;
                            if ui
                                .add_enabled(
                                    interactive,
                                    egui::Button::new(
                                        egui::RichText::new(option.label()).size(12.0).color(
                                            if chosen {
                                                egui::Color32::WHITE
                                            } else {
                                                TEXT_MAIN
                                            },
                                        ),
                                    )
                                    .fill(if chosen { ACCENT } else { CARD_BG })
                                    .min_size(egui::vec2(56.0, 28.0)),
                                )
                                .clicked()
                                && !chosen
                            {
                                actions.push(Action::SetFit(option));
                            }
                        }
                    });
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(
                            "填充会裁掉多余部分，适应会留黑边；图片和视频都按这里铺，改完立刻生效。",
                        )
                        .size(10.5)
                        .color(TEXT_WEAK),
                    );
                    ui.add_space(12.0);
                }

                // ── 播放参数 ──
                // 图片和视频挂在同一个宿主窗口上，所以「停止」对两者都成立；
                // 「暂停」只对视频有意义——静态图暂停不会让画面有任何变化。
                let is_video = kind == Some(WallpaperKind::Video);
                if kind.is_some() || has_host {
                    ui.label(egui::RichText::new("播放").size(11.0).color(TEXT_WEAK));
                    ui.add_space(6.0);

                    ui.horizontal(|ui| {
                        if has_host {
                            if is_video {
                                let text = if paused { "继续播放" } else { "暂停" };
                                if ui
                                    .add_enabled(
                                        interactive,
                                        egui::Button::new(text).min_size(egui::vec2(76.0, 28.0)),
                                    )
                                    .clicked()
                                {
                                    actions.push(Action::TogglePause);
                                }
                            }
                            if ui
                                .add_enabled(
                                    interactive,
                                    egui::Button::new("停止壁纸")
                                        .min_size(egui::vec2(96.0, 28.0)),
                                )
                                .clicked()
                            {
                                actions.push(Action::StopWallpaper);
                            }
                            ui.add_space(4.0);
                            dot(
                                ui,
                                if is_video && paused {
                                    DOT_IDLE
                                } else {
                                    DOT_ACTIVE
                                },
                            );
                            ui.add_space(2.0);
                            ui.label(
                                egui::RichText::new(if is_video {
                                    playback.label().to_string()
                                } else {
                                    "静态图常驻显示".to_string()
                                })
                                .size(11.5)
                                .color(TEXT_SUB),
                            );
                        } else {
                            ui.label(
                                egui::RichText::new("应用这个文件后才会出现播放控制")
                                    .size(11.0)
                                    .color(TEXT_WEAK),
                            );
                        }
                    });

                    // 声音：只有视频在宿主里跑时才可调——静态图没有音轨。
                    if has_host && is_video {
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            // 界面上写的是"有声"，配置里存的是 `muted`，语义相反。
                            // 直接用 `muted` 绑复选框会出现"勾着有声、旁边写着不出声"
                            // 这种自相矛盾的画面，所以这里单独转一次。
                            let mut audible = !muted;
                            if ui
                                .add_enabled(
                                    interactive,
                                    egui::Checkbox::new(
                                        &mut audible,
                                        egui::RichText::new("有声").size(12.0),
                                    ),
                                )
                                .on_hover_text("勾上才会播放声音，默认静音")
                                .changed()
                            {
                                submit_muted = Some(!audible);
                            }
                            ui.add_space(6.0);
                            ui.label(
                                egui::RichText::new(if muted {
                                    "壁纸不出声"
                                } else {
                                    "壁纸会出声，注意音量"
                                })
                                .size(10.5)
                                .color(TEXT_WEAK),
                            );
                        });

                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("音量").size(12.0).color(TEXT_MAIN));
                            let response = ui.add_enabled(
                                !muted && interactive,
                                egui::Slider::new(&mut volume_draft, 0..=100)
                                    .show_value(false)
                                    .trailing_fill(true),
                            );
                            // 点击轨道（单帧变更且没在拖）与拖动松手，都要提交。
                            if response.changed() && !response.dragged() {
                                submit_volume = Some(volume_draft);
                            }
                            if response.drag_stopped() {
                                submit_volume = Some(volume_draft);
                            }
                            ui.add_space(4.0);
                            ui.label(
                                egui::RichText::new(format!("{volume}%"))
                                    .size(11.5)
                                    .color(if muted { TEXT_WEAK } else { ACCENT }),
                            );
                        });
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new(
                                "暂停只停画面、不销毁播放器；停止会解挂并让桌面回到系统壁纸。",
                            )
                            .size(10.5)
                            .color(TEXT_WEAK),
                        );
                    }
                    ui.add_space(12.0);
                }

                // ── 提示条 ──
                if let Some(notice) = &self.notice {
                    let (fill, border, color, text) = match notice {
                        Notice::Error(text) => {
                            (NOTICE_ERR_BG, NOTICE_ERR_BORDER, NOTICE_ERR_TEXT, text)
                        }
                        Notice::Success(text) => {
                            (NOTICE_OK_BG, NOTICE_OK_BORDER, NOTICE_OK_TEXT, text)
                        }
                    };
                    egui::Frame::new()
                        .fill(fill)
                        .stroke(egui::Stroke::new(1.0, border))
                        .corner_radius(egui::CornerRadius::same(8))
                        .inner_margin(egui::Margin {
                            left: 10,
                            right: 10,
                            top: 8,
                            bottom: 8,
                        })
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(egui::RichText::new(text).size(11.5).color(color));
                        });
                }
            });

        // 闭包结束后再提交，避免在 UI 构建过程中改动 manager。
        self.state.volume_draft = volume_draft;
        if let Some(volume) = submit_volume {
            actions.push(Action::SetVolume(volume));
        }
        if let Some(muted) = submit_muted {
            actions.push(Action::SetMuted(muted));
        }
    }

    /// 底部：配置路径 + 两个退出相关的按钮。
    ///
    /// 「收进托盘」和「退出」必须区分成两个动作：后果差很远（一个壁纸继续播，
    /// 一个彻底停掉并恢复桌面），靠一个 × 表达不清楚。
    fn footer(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("配置").size(10.5).color(TEXT_WEAK));
            match &self.state.config_path {
                Some(path) => {
                    ui.label(
                        egui::RichText::new(path.display().to_string())
                            .size(10.5)
                            .monospace()
                            .color(TEXT_WEAK),
                    );
                }
                None => {
                    ui.label(
                        egui::RichText::new("未定位到配置目录")
                            .size(10.5)
                            .color(DOT_FAILED),
                    );
                }
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("退出程序").clicked() {
                    // 只置标记，真正的 Close 由 handle_close_request 在下一帧发。
                    // 这样"退出"和"关窗"走同一条路径，不会有两套收尾逻辑。
                    self.state.service.request_quit();
                }
                if ui.button("收进托盘").clicked() {
                    ui.ctx()
                        .send_viewport_cmd(egui::ViewportCommand::Visible(false));
                }
                ui.label(
                    egui::RichText::new(if self.state.has_host() {
                        "关闭窗口 = 收进托盘，壁纸继续显示"
                    } else {
                        "关闭窗口 = 收进托盘，程序在后台待命"
                    })
                    .size(10.5)
                    .color(TEXT_WEAK),
                );
            });
        });
    }
}

/// 应用浅色主题。
///
/// 为什么要锁 `Light`：系统是深色模式时 egui 默认跟随系统，但这套配色是按浅色
/// 设计的，不锁定会出现"浅色卡片 + 深色控件"的割裂感。
fn configure_theme(ctx: &egui::Context) {
    ctx.set_theme(egui::ThemePreference::Light);

    // 先拿官方 light 主题做底，再覆盖需要调整的字段，比从零构造稳。
    let mut visuals = egui::Visuals::light();
    visuals.panel_fill = PAGE_BG;
    visuals.window_fill = CARD_BG;
    visuals.extreme_bg_color = egui::Color32::from_rgb(0xFA, 0xFB, 0xFC);
    // 全局文字色兜底：某个控件忘了指定颜色时也不会退回灰色。
    visuals.override_text_color = Some(TEXT_MAIN);
    visuals.selection.bg_fill = egui::Color32::from_rgb(0xD8, 0xE6, 0xFF);
    visuals.selection.stroke = egui::Stroke::new(1.0, ACCENT);

    // 非交互控件（标签、分隔线）用浅描边 + 主文字色。
    visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, BORDER);
    visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, TEXT_MAIN);

    // 普通按钮：白底、浅边框、深色文字。
    visuals.widgets.inactive.bg_fill = CARD_BG;
    visuals.widgets.inactive.weak_bg_fill = CARD_BG;
    visuals.widgets.inactive.bg_stroke =
        egui::Stroke::new(1.0, egui::Color32::from_rgb(0xD5, 0xDA, 0xE1));
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0, TEXT_MAIN);
    visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(6);

    // 悬停：淡蓝底 + 蓝色文字。
    visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(0xEE, 0xF4, 0xFF);
    visuals.widgets.hovered.weak_bg_fill = egui::Color32::from_rgb(0xEE, 0xF4, 0xFF);
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, ACCENT);
    visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0, ACCENT);
    visuals.widgets.hovered.corner_radius = egui::CornerRadius::same(6);

    // 按下：更深的蓝。
    visuals.widgets.active.bg_fill = egui::Color32::from_rgb(0xDF, 0xEA, 0xFD);
    visuals.widgets.active.weak_bg_fill = egui::Color32::from_rgb(0xDF, 0xEA, 0xFD);
    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0, ACCENT);
    visuals.widgets.active.fg_stroke =
        egui::Stroke::new(1.0, egui::Color32::from_rgb(0x1B, 0x4E, 0xB8));
    visuals.widgets.active.corner_radius = egui::CornerRadius::same(6);

    ctx.set_visuals(visuals);

    // 字号与间距统一设定，避免各处再写 .size()。
    ctx.all_styles_mut(|style| {
        use egui::TextStyle;
        style
            .text_styles
            .insert(TextStyle::Heading, egui::FontId::proportional(19.0));
        style
            .text_styles
            .insert(TextStyle::Body, egui::FontId::proportional(13.5));
        style
            .text_styles
            .insert(TextStyle::Button, egui::FontId::proportional(13.0));
        style
            .text_styles
            .insert(TextStyle::Small, egui::FontId::proportional(11.0));
        style
            .text_styles
            .insert(TextStyle::Monospace, egui::FontId::monospace(11.0));

        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.button_padding = egui::vec2(10.0, 4.0);
        style.spacing.interact_size.y = 26.0;
    });
}

/// 左栏的一个导航项。
///
/// 自己画而不是用 `selectable_label`：选中态需要"左侧竖条 + 浅蓝底"这套
/// 视觉，用现成控件要么拼不出竖条，要么得在外面套两层 Frame。
fn nav_item(ui: &mut egui::Ui, selected: bool, title: &str, count: usize) -> egui::Response {
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, 34.0), egui::Sense::click());
    let painter = ui.painter();

    if selected {
        painter.rect_filled(rect, 8.0, TILE_SELECTED);
        // 左侧竖条：比整块高亮更"轻"，也更能标出"当前在哪一栏"。
        let bar = egui::Rect::from_min_size(
            egui::pos2(rect.left() + 1.0, rect.top() + 8.0),
            egui::vec2(3.0, rect.height() - 16.0),
        );
        painter.rect_filled(bar, 1.5, ACCENT);
    } else if response.hovered() {
        painter.rect_filled(rect, 8.0, TILE_HOVER);
    }

    painter.text(
        egui::pos2(rect.left() + 14.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        title,
        egui::FontId::proportional(13.5),
        if selected { TEXT_MAIN } else { TEXT_SUB },
    );

    if count > 0 {
        painter.text(
            egui::pos2(rect.right() - 10.0, rect.center().y),
            egui::Align2::RIGHT_CENTER,
            count.to_string(),
            egui::FontId::proportional(10.5),
            TEXT_WEAK,
        );
    }

    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// 左栏里的一个文件夹条目，返回是否被点击。
fn folder_row(ui: &mut egui::Ui, path: &Path, active: bool, width: f32) -> bool {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, 28.0), egui::Sense::click());
    let painter = ui.painter();

    if active {
        painter.rect_filled(rect, 6.0, TILE_SELECTED);
    } else if response.hovered() {
        painter.rect_filled(rect, 6.0, TILE_HOVER);
    }

    // 只显示文件夹名：完整路径太长，左栏放不下，鼠标悬停时看 tooltip。
    painter.text(
        egui::pos2(rect.left() + 6.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        ellipsize(&display_name(path), 16),
        egui::FontId::proportional(12.0),
        if active { TEXT_MAIN } else { TEXT_SUB },
    );

    response
        .on_hover_text(path.display().to_string())
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}

/// 画中栏的格子网格，返回被点击的文件。
///
/// 两个要点：
/// - 用 `show_rows` 做**行级虚拟化**：文件再多也只画可见的几行，
///   否则一次几百个格子的绘制调用会让滚动明显掉帧；
/// - 只有要画的格子才 `thumbs.request`，滚动到哪儿加载到哪儿。
#[allow(clippy::too_many_arguments)]
fn draw_grid(
    ui: &mut egui::Ui,
    scroll_id: &str,
    items: &[LibraryItem],
    selected: Option<&Path>,
    active: Option<&Path>,
    favorites: &HashSet<PathBuf>,
    missing: &HashSet<PathBuf>,
    thumbs: &mut ThumbCache,
) -> Option<PathBuf> {
    // 预留 12pt 给滚动条，否则最后一列的右边会被压住。
    let available = (ui.available_width() - 12.0).max(TILE_MIN_WIDTH);
    let cols = (((available + TILE_GAP) / (TILE_MIN_WIDTH + TILE_GAP)).floor() as usize).max(1);
    let tile_w = ((available - TILE_GAP * cols.saturating_sub(1) as f32) / cols as f32).max(96.0);
    let thumb_h = (tile_w * 0.62).round();
    let tile_h = thumb_h + 32.0;
    let rows = items.len().div_ceil(cols);

    let mut clicked = None;
    egui::ScrollArea::vertical()
        .id_salt(scroll_id)
        .auto_shrink([false, false])
        .show_rows(ui, tile_h + TILE_GAP, rows, |ui, range| {
            for row in range {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = TILE_GAP;
                    for col in 0..cols {
                        let Some(item) = items.get(row * cols + col) else {
                            break;
                        };
                        let is_selected = selected
                            .map(|path| same_path(path, &item.path))
                            .unwrap_or(false);
                        let is_active = active
                            .map(|path| same_path(path, &item.path))
                            .unwrap_or(false);
                        let is_favorite = favorites.contains(&item.path);
                        let is_missing = missing.contains(&item.path);

                        let response = draw_tile(
                            ui,
                            item,
                            tile_w,
                            thumb_h,
                            tile_h,
                            is_selected,
                            is_active,
                            is_favorite,
                            is_missing,
                            thumbs,
                        );
                        if response.clicked() {
                            clicked = Some(item.path.clone());
                        }
                    }
                });
            }
        });

    clicked
}

/// 画一个壁纸格子：缩略图 + 文件名 + 状态标记。
#[allow(clippy::too_many_arguments)]
fn draw_tile(
    ui: &mut egui::Ui,
    item: &LibraryItem,
    width: f32,
    thumb_h: f32,
    height: f32,
    selected: bool,
    active: bool,
    favorite: bool,
    missing: bool,
    thumbs: &mut ThumbCache,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click());

    let hovered = response.hovered();
    let bg = if selected {
        TILE_SELECTED
    } else if hovered {
        TILE_HOVER
    } else {
        TILE_BG
    };
    let stroke = if selected {
        egui::Stroke::new(1.6, ACCENT)
    } else {
        egui::Stroke::new(1.0, BORDER)
    };

    let painter = ui.painter();
    painter.rect_filled(rect, 8.0, bg);
    painter.rect_stroke(rect, 8.0, stroke, egui::StrokeKind::Inside);

    // 缩略图区域：格子顶部，留 1pt 内边距避免盖住描边。
    let thumb_rect = egui::Rect::from_min_size(
        egui::pos2(rect.left() + 1.0, rect.top() + 1.0),
        egui::vec2(rect.width() - 2.0, thumb_h),
    );

    if missing {
        // 收藏的文件被删了：仍然留在列表里，但明确标出来。
        painter.text(
            thumb_rect.center(),
            egui::Align2::CENTER_CENTER,
            "文件已不存在",
            egui::FontId::proportional(11.0),
            DOT_FAILED,
        );
    } else {
        // 只有真的要画这个格子才请求缩略图——这是"只加载可见行"的关键。
        thumbs.request(&item.path);
        let clip = painter.with_clip_rect(thumb_rect.intersect(rect));
        match thumbs.state(&item.path) {
            Some(ThumbState::Ready(texture)) => {
                let size = texture.size_vec2();
                // 等比"塞进"格子（contain），留一点内边距，不裁剪内容。
                let available = thumb_rect.shrink(4.0);
                let scale = (available.width() / size.x)
                    .min(available.height() / size.y)
                    .min(4.0);
                let image_rect = egui::Rect::from_center_size(thumb_rect.center(), size * scale);
                clip.image(
                    texture.id(),
                    image_rect,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    egui::Color32::WHITE,
                );
            }
            Some(ThumbState::Loading) | None => {
                painter.text(
                    thumb_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "…",
                    egui::FontId::proportional(12.0),
                    TEXT_WEAK,
                );
            }
            Some(ThumbState::Failed(_)) => {
                // 常见于 mkv 这类系统没有缩略图提供者的格式。
                // 用类型名顶上，总比一个灰块好认。
                painter.text(
                    thumb_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    if item.kind == WallpaperKind::Video {
                        "视频"
                    } else {
                        "图片"
                    },
                    egui::FontId::proportional(12.0),
                    TEXT_WEAK,
                );
            }
        }

        // 视频角标：小三角，一眼分清"这个点上去会放视频"。
        if item.kind == WallpaperKind::Video {
            let badge = egui::Rect::from_min_size(
                egui::pos2(thumb_rect.left() + 6.0, thumb_rect.top() + 6.0),
                egui::vec2(18.0, 18.0),
            );
            painter.rect_filled(
                badge,
                9.0,
                egui::Color32::from_rgba_unmultiplied(0, 0, 0, 90),
            );
            painter.add(egui::Shape::convex_polygon(
                vec![
                    egui::pos2(badge.center().x - 2.0, badge.center().y - 4.0),
                    egui::pos2(badge.center().x - 2.0, badge.center().y + 4.0),
                    egui::pos2(badge.center().x + 4.0, badge.center().y),
                ],
                egui::Color32::WHITE,
                egui::Stroke::NONE,
            ));
        }
    }

    // 正在生效的那张：右上角一个绿点（带白圈，压在缩略图上也能看清）。
    if active {
        let center = egui::pos2(thumb_rect.right() - 12.0, thumb_rect.top() + 12.0);
        painter.circle_filled(center, 5.5, egui::Color32::WHITE);
        painter.circle_filled(center, 4.0, DOT_ACTIVE);
    }

    // 收藏标记：右上角一颗小黄点，和"正在使用"的绿点错开位置。
    if favorite {
        let center = egui::pos2(thumb_rect.left() + 12.0, thumb_rect.bottom() - 8.0);
        painter.circle_filled(center, 3.0, DOT_IDLE);
    }

    // 文件名。按格子宽度估算能放几个字：中文一个约 12.5pt 宽。
    let max_chars = ((width - 14.0) / 7.2).max(6.0) as usize;
    painter.text(
        egui::pos2(rect.left() + 7.0, rect.bottom() - 15.0),
        egui::Align2::LEFT_CENTER,
        ellipsize(&item.display_name(), max_chars),
        egui::FontId::proportional(11.5),
        if missing { TEXT_WEAK } else { TEXT_MAIN },
    );

    response
        .on_hover_text(format!(
            "{}\n{}\n{}",
            item.display_name(),
            item.size_label(),
            item.path.display()
        ))
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// 轮播清单的缩略图格子区。
///
/// 用格子而不是一行行文件名：这一节要回答的是"我挑的到底是哪几张"，
/// 缩略图一眼就能看出来，文件名做不到。
#[allow(clippy::too_many_arguments)]
fn playlist_grid(
    ui: &mut egui::Ui,
    items: &[PathBuf],
    selected: Option<&Path>,
    thumbs: &mut ThumbCache,
    preview: &mut Option<PathBuf>,
    remove: &mut Option<PathBuf>,
    add: &mut bool,
) {
    const MIN_TILE_W: f32 = 104.0;
    const GAP: f32 = 8.0;

    let available = ui.available_width();
    let cols = (((available + GAP) / (MIN_TILE_W + GAP)).floor() as usize).max(1);
    let tile_w = ((available - GAP * cols.saturating_sub(1) as f32) / cols as f32).max(72.0);
    let thumb_h = (tile_w * 0.62).round();
    let tile_h = thumb_h + 18.0;

    // 手动分行而不是 `horizontal_wrapped`：格子的宽度要由列数算出来，
    // 交给自动换行会出现最后一行宽度不齐、缩略图大小不一。
    //
    // 末尾多留一个位置给「＋ 添加图片」：加图这件事就长在图片旁边，
    // 比在角落放一个按钮更容易找到（也省掉一条右对齐的行）。
    let total = items.len() + 1;
    for row_start in (0..total).step_by(cols) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = GAP;
            for pos in row_start..(row_start + cols).min(total) {
                match items.get(pos) {
                    Some(path) => {
                        let (clicked, removed) =
                            playlist_tile(ui, path, tile_w, thumb_h, tile_h, selected, thumbs);
                        if removed {
                            *remove = Some(path.clone());
                        } else if clicked {
                            *preview = Some(path.clone());
                        }
                    }
                    None => {
                        if add_tile(ui, tile_w, tile_h) {
                            *add = true;
                        }
                    }
                }
            }
        });
    }
}

/// 清单末尾的「＋ 添加图片」格子。
fn add_tile(ui: &mut egui::Ui, width: f32, height: f32) -> bool {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click());
    let hovered = response.hovered();
    let painter = ui.painter();

    painter.rect_filled(rect, 8.0, if hovered { TILE_HOVER } else { PREVIEW_BG });
    painter.rect_stroke(
        rect,
        8.0,
        egui::Stroke::new(1.0, if hovered { ACCENT } else { BORDER }),
        egui::StrokeKind::Inside,
    );

    // 加号比文字大一号：这个格子的全部含义就是"点我加东西"。
    painter.text(
        egui::pos2(rect.center().x, rect.center().y - 6.0),
        egui::Align2::CENTER_CENTER,
        "＋",
        egui::FontId::proportional(20.0),
        ACCENT,
    );
    painter.text(
        egui::pos2(rect.center().x, rect.bottom() - 9.0),
        egui::Align2::CENTER_CENTER,
        "添加素材",
        egui::FontId::proportional(10.5),
        ACCENT,
    );

    response
        .on_hover_text("一次可以多选（图片或视频）")
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}

/// 画一个轮播格子：缩略图 + 文件名，悬停时右上角出现 ×。
///
/// 返回 `(点了格子, 点了 ×)`。× 只在悬停时出现：常驻会让每个格子都带一个疤，
/// 而"移除"是低频动作，不值得一直占视觉重量。
fn playlist_tile(
    ui: &mut egui::Ui,
    path: &Path,
    width: f32,
    thumb_h: f32,
    height: f32,
    selected: Option<&Path>,
    thumbs: &mut ThumbCache,
) -> (bool, bool) {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click());
    let exists = path.is_file();
    let hovered = response.hovered();
    let is_selected = selected
        .map(|current| same_path(current, path))
        .unwrap_or(false);

    let painter = ui.painter();
    // 这一块底色用 PREVIEW_BG 而不是 TILE_BG：后者是纯白，白卡片里再放白格子
    // 只剩一圈 1pt 描边能看出边界，缩略图像是浮在卡片上。
    painter.rect_filled(
        rect,
        8.0,
        if is_selected {
            TILE_SELECTED
        } else if hovered {
            TILE_HOVER
        } else {
            PREVIEW_BG
        },
    );
    painter.rect_stroke(
        rect,
        8.0,
        if is_selected {
            egui::Stroke::new(1.6, ACCENT)
        } else {
            egui::Stroke::new(1.0, BORDER)
        },
        egui::StrokeKind::Inside,
    );

    let thumb_rect = egui::Rect::from_min_size(
        egui::pos2(rect.left() + 1.0, rect.top() + 1.0),
        egui::vec2(rect.width() - 2.0, thumb_h),
    );

    if !exists {
        painter.text(
            thumb_rect.center(),
            egui::Align2::CENTER_CENTER,
            "文件已不存在",
            egui::FontId::proportional(10.5),
            DOT_FAILED,
        );
    } else {
        // 只有真的要画这一格才请求缩略图（和壁纸网格同一条规矩）。
        thumbs.request(path);
        let clip = painter.with_clip_rect(thumb_rect.intersect(rect));
        match thumbs.state(path) {
            Some(ThumbState::Ready(texture)) => {
                let size = texture.size_vec2();
                let available = thumb_rect.shrink(4.0);
                let scale = (available.width() / size.x)
                    .min(available.height() / size.y)
                    .min(4.0);
                clip.image(
                    texture.id(),
                    egui::Rect::from_center_size(thumb_rect.center(), size * scale),
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    egui::Color32::WHITE,
                );
            }
            Some(ThumbState::Loading) | None => {
                painter.text(
                    thumb_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "…",
                    egui::FontId::proportional(12.0),
                    TEXT_WEAK,
                );
            }
            Some(ThumbState::Failed(_)) => {
                // 视频没有可解的封面（缩略图走的是 WIC，只认图片），
                // 这里别写成"图片"——用户会以为是那张图坏了。
                let label = match classify(path) {
                    Some(WallpaperKind::Video) => "视频",
                    _ => "图片",
                };
                painter.text(
                    thumb_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    label,
                    egui::FontId::proportional(11.0),
                    TEXT_WEAK,
                );
            }
        }
    }

    // 文件名。按格子宽度估算能放几个字，中文一个约 11pt 宽。
    let max_chars = ((width - 12.0) / 6.8).max(4.0) as usize;
    painter.text(
        egui::pos2(rect.left() + 6.0, rect.bottom() - 9.0),
        egui::Align2::LEFT_CENTER,
        ellipsize(&display_name(path), max_chars),
        egui::FontId::proportional(10.5),
        if exists { TEXT_MAIN } else { TEXT_WEAK },
    );

    // × 的命中区在右上角；只看"点没点在这一小块里"，不去嵌套一个真按钮——
    // 格子本身要响应点击（去预览），再塞一个按钮会让命中判断打架。
    let hit = egui::Rect::from_min_size(
        egui::pos2(rect.right() - 22.0, rect.top() + 4.0),
        egui::vec2(18.0, 18.0),
    );
    let clicked = response.clicked();
    let on_remove = hovered
        && response
            .interact_pointer_pos()
            .map(|pos| hit.contains(pos))
            .unwrap_or(false);

    if hovered {
        painter.circle_filled(
            hit.center(),
            9.0,
            egui::Color32::from_rgba_unmultiplied(0, 0, 0, 110),
        );
        painter.text(
            hit.center(),
            egui::Align2::CENTER_CENTER,
            "×",
            egui::FontId::proportional(12.0),
            egui::Color32::WHITE,
        );
    }

    response
        .on_hover_text(format!(
            "{}\n{}\n点一下在右栏看大图，右上角 × 从清单移除（不会删文件）",
            display_name(path),
            path.display()
        ))
        .on_hover_cursor(egui::CursorIcon::PointingHand);

    (clicked && !on_remove, clicked && on_remove)
}

/// 画预览区：出图 / 加载中 / 无法预览三种形态。
///
/// 三种形态**占同一块矩形**（高度由宽度决定），所以从"加载中"变成"出图"时
/// 下面的内容不会整块跳一下。布局抖动会让人以为点错了什么。
fn preview_block(
    ui: &mut egui::Ui,
    texture: Option<&egui::TextureHandle>,
    loading: bool,
    failure: Option<&str>,
) {
    let width = ui.available_width();
    // 预览框高度跟随宽度，最矮 140、最高 260：右栏拉宽后预览不至于变成一条。
    let height = (width * 0.58).clamp(140.0, 260.0);

    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 8.0, PREVIEW_BG);
    painter.rect_stroke(
        rect,
        8.0,
        egui::Stroke::new(1.0, BORDER),
        egui::StrokeKind::Inside,
    );

    if let Some(texture) = texture {
        // 等比缩放到内边距 6pt 的可用区域，再居中。
        // 小图允许放大：预览框就这么大，按原始尺寸摆在中间会小得看不清。
        let available = rect.shrink(6.0);
        let size = texture.size_vec2();
        let scale = (available.width() / size.x)
            .min(available.height() / size.y)
            .min(4.0);
        let image_rect = egui::Rect::from_center_size(rect.center(), size * scale);
        painter.image(
            texture.id(),
            image_rect,
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            egui::Color32::WHITE,
        );
        return;
    }

    // 没有图时按状态给文字。失败必须带原因：系统"没有该格式的缩略图提供者"
    // 和"文件损坏"是两回事，只说"预览失败"等于什么都没说。
    let (title, detail) = match (loading, failure) {
        (true, _) => ("正在生成预览…".to_string(), String::new()),
        (false, Some(reason)) => ("无法显示预览".to_string(), reason.to_string()),
        (false, None) => ("暂无预览".to_string(), String::new()),
    };

    if detail.is_empty() {
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            title,
            egui::FontId::proportional(12.0),
            TEXT_WEAK,
        );
    } else {
        painter.text(
            rect.center() - egui::vec2(0.0, 10.0),
            egui::Align2::CENTER_CENTER,
            title,
            egui::FontId::proportional(12.0),
            TEXT_SUB,
        );
        // 原因可能很长（带完整系统错误），一行放不下就截断——
        // 完整内容在日志里，界面上只需要看得懂的那一截。
        painter.text(
            rect.center() + egui::vec2(0.0, 10.0),
            egui::Align2::CENTER_CENTER,
            ellipsize(&detail, 40),
            egui::FontId::proportional(10.5),
            TEXT_WEAK,
        );
    }
}

/// 画一个状态圆点，并把布局位置让出来。
fn dot(ui: &mut egui::Ui, color: egui::Color32) {
    // 先占用 10x10 的布局空间，再往这块矩形里画圆。用 allocate 而不是按固定坐标
    // 直接画，圆点才会跟着布局流走，窗口缩放时不会错位。
    let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.5, color);
}

/// 壁纸类型小标签：让用户一眼看到"这个文件会被当成图片还是视频"。
fn kind_badge(kind: WallpaperKind) -> egui::RichText {
    let (text, color) = match kind {
        WallpaperKind::Image => ("静态图片", ACCENT),
        WallpaperKind::Video => ("视频 / 动图", VIDEO_TAG),
    };
    egui::RichText::new(text).size(10.5).color(color)
}

/// 按字符（不是字节）截断，超出部分用省略号。
///
/// 必须按字符：中文一个字三字节，按字节切会切出半个字，直接变成乱码方块。
fn ellipsize(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// 按主显示器工作区算窗口左上角（逻辑点）。
///
/// `ViewportBuilder::position` 收的是逻辑坐标，eframe 会再乘上窗口缩放转成
/// 物理像素，所以这里先把工作区从物理像素折回逻辑点，算完直接交给它。
///
/// 拿不到显示器信息时返回 `None`，让系统用默认位置——总比算出一个屏幕外的
/// 坐标、窗口开在看不见的地方强。
fn initial_position() -> Option<egui::Pos2> {
    let work = desktop::primary_work_area()?;
    let scale = if work.scale > 0.0 { work.scale } else { 1.0 };

    // 客户区物理尺寸 → 外框物理尺寸。`with_position` 设的是**外框**左上角，
    // 直接用客户区尺寸算会让窗口整体偏右下（标题栏那一截）。
    let dpi = (96.0 * scale).round() as u32;
    let client_w = (INITIAL_SIZE[0] * scale).round() as i32;
    let client_h = (INITIAL_SIZE[1] * scale).round() as i32;
    let (frame_w, frame_h) = desktop::frame_size(client_w, client_h, dpi);

    // 窗口不能比工作区还大（小屏 + 高缩放时会），否则算出来的坐标是负的。
    let frame_w = (frame_w as f32).min(work.width as f32);
    let frame_h = (frame_h as f32).min(work.height as f32);

    let x = work.x as f32 + (work.width as f32 - frame_w) / 2.0;
    let y = work.y as f32 + (work.height as f32 - frame_h) / 2.0;

    // `with_position` 收逻辑点，eframe 会再乘缩放转成物理像素。
    Some(egui::pos2(x / scale, y / scale))
}

/// 启动界面事件循环（阻塞直到窗口真正关闭）。
///
/// 注意"真正关闭"很罕见：点 × 只会把窗口藏起来，只有托盘里的「退出程序」
/// 才会让这个函数返回。
pub fn run(
    service: Arc<Service>,
    startup: StartupReport,
    icon: Option<crate::platform::windows::app_icon::IconImage>,
) -> eframe::Result<()> {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("动态视频壁纸")
        .with_inner_size(INITIAL_SIZE)
        .with_min_inner_size(MIN_SIZE);

    // 标题栏与任务栏图标。不给的话 eframe 用一个默认的窗口图标，
    // 和托盘里的封面就不是同一张了。
    if let Some(icon) = icon {
        viewport = viewport.with_icon(std::sync::Arc::new(egui::IconData {
            rgba: icon.pixels,
            width: icon.size,
            height: icon.size,
        }));
    }

    // 窗口位置自己算，不用 eframe 的 `centered`：
    // ① `centered` 按**显示器全尺寸**居中，没扣任务栏，垂直方向会偏下；
    // ② 它算出来的坐标要经过 zoom/scale 折算，实测会偏出几十像素。
    if let Some(pos) = initial_position() {
        log::debug!("界面窗口居中到 ({:.0}, {:.0})", pos.x, pos.y);
        viewport = viewport.with_position(pos);
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        APP_NAME,
        options,
        Box::new(move |cc| Ok(Box::new(WallpaperApp::new(cc, service, startup)))),
    )
}

/// 相对亮度（WCAG 2.1 定义）。
#[cfg(test)]
fn relative_luminance(color: egui::Color32) -> f32 {
    fn channel(value: u8) -> f32 {
        let v = value as f32 / 255.0;
        if v <= 0.039_28 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * channel(color.r()) + 0.7152 * channel(color.g()) + 0.0722 * channel(color.b())
}

/// 对比度（1.0 ~ 21.0）。
#[cfg(test)]
fn contrast_ratio(a: egui::Color32, b: egui::Color32) -> f32 {
    let (la, lb) = (relative_luminance(a), relative_luminance(b));
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// 对比度回归测试。
///
/// 背景：界面第一版就是踩了"深底灰字"的坑，小字号根本读不出来。
/// 用测试把配色的可读性钉住，以后调色只要不满足 WCAG AA（正文 4.5:1）就直接挂掉，
/// 不用再靠肉眼判断。
#[cfg(test)]
mod tests {
    use super::*;

    /// 正文级文字（14px 及以下）的门槛是 4.5:1。
    const AA_NORMAL: f32 = 4.5;

    fn assert_readable(fg: egui::Color32, bg: egui::Color32, what: &str) {
        let ratio = contrast_ratio(fg, bg);
        assert!(
            ratio >= AA_NORMAL,
            "{what} 对比度只有 {ratio:.2}，低于 AA 要求的 {AA_NORMAL:.1}"
        );
    }

    #[test]
    fn 主文字在三种底色上都清晰() {
        assert_readable(TEXT_MAIN, CARD_BG, "主文字/卡片");
        assert_readable(TEXT_MAIN, PAGE_BG, "主文字/页面");
        assert_readable(TEXT_MAIN, NAV_BG, "主文字/侧栏");
    }

    #[test]
    fn 次级与弱化文字都达到可读门槛() {
        assert_readable(TEXT_SUB, CARD_BG, "次级文字/卡片");
        assert_readable(TEXT_SUB, PAGE_BG, "次级文字/页面");
        assert_readable(TEXT_WEAK, CARD_BG, "弱化文字/卡片");
        assert_readable(TEXT_WEAK, PAGE_BG, "弱化文字/页面");
        assert_readable(TEXT_WEAK, NAV_BG, "弱化文字/侧栏");
    }

    #[test]
    fn 强调色在悬停底色上也够清楚() {
        let hover_bg = egui::Color32::from_rgb(0xEE, 0xF4, 0xFF);
        assert_readable(ACCENT, CARD_BG, "强调色/卡片");
        assert_readable(ACCENT, hover_bg, "强调色/悬停底");
        assert_readable(ACCENT, TILE_SELECTED, "强调色/选中格子");
    }

    #[test]
    fn 文字层级有明显梯度() {
        // 层级不能靠"都很淡"来区分，必须是逐级变浅且每一级都可读。
        let main = contrast_ratio(TEXT_MAIN, CARD_BG);
        let sub = contrast_ratio(TEXT_SUB, CARD_BG);
        let weak = contrast_ratio(TEXT_WEAK, CARD_BG);
        assert!(main > sub && sub > weak, "层级应为 主 > 次级 > 弱化");
        assert!(sub - weak > 1.0, "次级与弱化差距太小，视觉上会糊成一级");
    }

    #[test]
    fn 提示条文字在自身底色上可读() {
        assert_readable(NOTICE_ERR_TEXT, NOTICE_ERR_BG, "错误提示");
        assert_readable(NOTICE_OK_TEXT, NOTICE_OK_BG, "成功提示");
    }

    #[test]
    fn 按字符截断不会切出半个中文() {
        // 按字节切会把"动态壁纸"切成乱码，这是常见事故。
        assert_eq!(ellipsize("动态壁纸测试", 3), "动态壁…");
        assert_eq!(ellipsize("短", 5), "短");
    }

    #[test]
    fn 每个键位视图都有标题和独立滚动区() {
        // 两处漏写一处，界面上就会出现空 tab 或两个 tab 共用滚动位置。
        for tab in [Tab::All, Tab::Favorites, Tab::Folders] {
            assert!(!tab.title().is_empty());
            assert!(!tab.scroll_id().is_empty());
        }
        assert_ne!(Tab::All.scroll_id(), Tab::Favorites.scroll_id());
        assert_ne!(Tab::Favorites.scroll_id(), Tab::Folders.scroll_id());
    }
}
