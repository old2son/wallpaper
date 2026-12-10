//! 程序入口。
//!
//! 启动顺序有讲究，不能调换：
//! 1. 初始化日志 —— 之后任何一步失败才有痕迹可查。
//! 2. 声明 DPI 感知 —— **必须在创建任何窗口之前**。
//! 3. 分派子命令，或启动 egui 界面。
//!
//! release 版用 `windows_subsystem = "windows"` 去掉黑色控制台窗口；
//! debug 版保留控制台，方便看日志和子命令输出。

// 只有 release 构建隐藏控制台，debug 构建保留以便查看 log 输出。
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::time::Duration;

use anyhow::{bail, Context, Result};

use test_wallpaper::platform::windows::app_icon::IconImage;
use test_wallpaper::platform::windows::mount::{self, MountOptions, MountReport, MountStrategy};
use test_wallpaper::platform::windows::tray::{self, Tray, TrayCommand, TrayState};
use test_wallpaper::platform::windows::window::{
    self, Backdrop, VideoConfig, WindowConfig, WindowContent, WindowMode,
};
use test_wallpaper::platform::windows::{
    desktop, desktop_wallpaper, dpi, screensaver_settings, single_instance,
};
use test_wallpaper::ui;
use test_wallpaper::wallpaper::model::{classify, display_name, WallpaperFit, WallpaperKind};
use test_wallpaper::wallpaper::{Fade, Service, Transition, WallpaperHost};

/// `host` 子命令默认的存活时长。
///
/// 全屏窗口会盖住整个桌面，给个默认上限，避免退出路径出问题时用户被困住。
const DEFAULT_HOST_SECONDS: u64 = 12;

/// 管理界面的窗口标题。`ui-close` / `ui-show` 靠它找窗口。
const UI_WINDOW_TITLE: &str = "动态视频壁纸";

fn main() -> Result<()> {
    test_wallpaper::logging::init();
    log::info!("启动 test-wallpaper v{}", env!("CARGO_PKG_VERSION"));

    // DPI 感知必须在窗口创建前设置，详见 platform::windows::dpi 的模块注释。
    // probe 也需要它：否则 GetWindowRect 返回的是被系统缩放过的逻辑坐标，
    // 探测出来的尺寸会跟实际物理像素对不上。
    dpi::enable_per_monitor_dpi_awareness();

    let args: Vec<String> = std::env::args().skip(1).collect();

    match args.first().map(String::as_str) {
        Some("probe") => {
            // 探测只读，跑完就退出，不进入界面。
            // 第二个参数 all 表示连不可见的辅助窗口一起打印。
            let show_all = args.get(1).is_some_and(|arg| arg == "all");
            desktop::ensure_utf8_console();
            desktop::run_probe(show_all);
            Ok(())
        }
        Some("host") => run_host_command(&args[1..]),
        Some("/s") | Some("/S") | Some("scr") => {
            // 屏保。系统调用 `.scr` 时固定传 `/s`；`scr` 是同一个入口的手工通道，
            // 可以不改名、直接在 debug 构建里试。
            //
            // 可选参数是调试用的时长上限（秒），真实运行不传 = 一直放到有输入。
            let limit = args
                .get(1)
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|seconds| *seconds > 0)
                .map(Duration::from_secs);
            test_wallpaper::wallpaper::screensaver::run(
                test_wallpaper::platform::windows::screensaver::DEFAULT_TOLERANCE,
                limit,
            )
        }
        Some("/p") | Some("/P") => {
            // `/p <hwnd>` 是控制面板里那个小预览框：得把渲染器嵌成别人的子窗口，
            // 第一版不做。安静退出，比弹半个界面让人不知所措好。
            log::info!("屏保预览参数 {} 暂不支持，直接退出", args[0]);
            Ok(())
        }
        Some("/c") | Some("/C") => run_ui_entry(),
        // `/c:<hwnd>` 是控制面板「设置...」按钮的调用形式，hwnd 用不上：
        // 我们打开自己的管理界面，屏保设置就在里面的「本地播放管理」。
        Some(arg) if is_settings_request(arg) => run_ui_entry(),
        Some("scr-status") => {
            // 只读：看一眼系统里现在用的是哪个屏保、等多久、恢复时锁不锁。
            desktop::ensure_utf8_console();
            print_screensaver_state(&screensaver_settings::read()?);
            Ok(())
        }
        Some("scr-install") => {
            // 把自己装成系统屏保：exe 旁边补一个 .scr，再写注册表 + 通知系统。
            // 等待时间、恢复登录不碰——那两项由 Windows 自带的屏保对话框管。
            desktop::ensure_utf8_console();
            let snapshot = screensaver_settings::install()?;
            println!("已安装为系统屏保");
            print_screensaver_state(&snapshot);
            if screensaver_settings::minutes_of(snapshot.settings.timeout_secs) == 0 {
                println!("提示：等待时间是 0，系统不会自动启动。");
                println!("      运行 control desk.cpl,,@screensaver 把「等待」设成非零。");
            }
            Ok(())
        }
        Some("scr-uninstall") => {
            desktop::ensure_utf8_console();
            let snapshot = screensaver_settings::uninstall()?;
            println!("已从系统屏保中移除");
            print_screensaver_state(&snapshot);
            Ok(())
        }
        Some("repair-desktop") => {
            // 修复被 0x052C 催生的空壁纸层搞白的桌面。
            desktop::ensure_utf8_console();
            for line in mount::force_desktop_repaint()? {
                println!("  {line}");
            }
            println!("已完成重绘请求");
            Ok(())
        }
        Some("desk") => {
            // 诊断：把屏幕网格的"像素 + 该点最上层窗口"一起打出来。
            desktop::ensure_utf8_console();
            let points = mount::sample_desktop_grid();
            let desktop: Vec<_> = points
                .iter()
                .filter(|point| {
                    let class = point.top_class;
                    class.eq_ignore_ascii_case("SysListView32")
                        || class.eq_ignore_ascii_case("SHELLDLL_DefView")
                        || class.eq_ignore_ascii_case("WorkerW")
                        || class.eq_ignore_ascii_case("Progman")
                })
                .collect();
            println!(
                "共 {} 个采样点，其中 {} 个落在桌面层",
                points.len(),
                desktop.len()
            );
            for point in &desktop {
                let color = match point.rgb {
                    Some((r, g, b)) => format!("#{r:02X}{g:02X}{b:02X}"),
                    None => "读不到".to_string(),
                };
                println!(
                    "  ({:>4},{:>4}) {color}  {} ",
                    point.x, point.y, point.top_class
                );
            }
            Ok(())
        }
        Some("image-demo") => {
            // 诊断：在**真实桌面层**里跑一次图片显示 + 交叉溶解。
            //
            // 存在理由：这个渲染器有没有真的画进壁纸层、溶解时图标有没有被碰到，
            // 只有"挂上去 + 抓一张屏"能证明。走界面去验证要配轮播、等计时，
            // 一次几分钟；这里直接调渲染器的公开接口，几秒出结果。
            //
            // 参数：图片A、图片B（可省）、溶解毫秒、保持毫秒。
            desktop::ensure_utf8_console();
            let first = args.get(1).context("image-demo 需要至少一张图片的路径")?;
            let second = args.get(2).filter(|value| !value.ends_with(".exe"));
            let fade: u64 = args
                .get(3)
                .and_then(|value| value.parse().ok())
                .unwrap_or(1500);
            let hold: u64 = args
                .get(4)
                .and_then(|value| value.parse().ok())
                .unwrap_or(3000);

            let mut window =
                test_wallpaper::platform::windows::window::HostWindow::create(&WindowConfig {
                    mode: WindowMode::Fullscreen,
                    auto_close: None,
                    mount: None,
                    content: None,
                    close_on_click: false,
                    topmost: false,
                    // 这个入口本来就是"看窗口里的棋盘格对不对"，必须画格子。
                    backdrop: Backdrop::Checker,
                    show_when_ready: false,
                })?;
            window.mount_to_desktop(MountOptions::default())?;

            let mut view = test_wallpaper::platform::windows::image_view::ImageView::new(
                window.hwnd_raw(),
                std::path::Path::new(first),
                WallpaperFit::Fill,
            )?;
            println!(
                "第一张已显示在桌面层，1 秒后{}",
                if second.is_some() {
                    "开始溶解"
                } else {
                    "结束"
                }
            );
            std::thread::sleep(Duration::from_secs(1));

            if let Some(second) = second {
                view.show(
                    std::path::Path::new(second),
                    Some((
                        test_wallpaper::platform::windows::image_view::Effect::Fade,
                        Duration::from_millis(fade),
                    )),
                )?;
                println!("已溶解到第二张（{fade}ms），保持 {hold}ms，可以抓屏了");
            }
            std::thread::sleep(Duration::from_millis(hold));

            // 先放渲染器再销毁窗口：交换链绑在这个 HWND 上。
            drop(view);
            window.destroy();
            println!("已解挂并销毁窗口");
            Ok(())
        }
        Some("fade-demo") => {
            // 诊断：走**真实宿主路径**换一次壁纸，验证定格交叉溶解。
            //
            // 和 `image-demo` 的分工：那个只验证图片渲染器（自绘 + 溶解）；
            // 这个验证 `Renderers::dissolve` 这一整套编排——旧视频截帧、
            // 新视频暂停载入并推首帧、图片层盖住 mpv、溶完再放行播放。
            //
            // 两个参数都按扩展名自动判定类型，所以 图→视频 / 视频→图 /
            // 视频→视频 / 图→图 四种方向用同一条命令就能验。
            //
            // 参数：素材A、素材B、溶解毫秒、保持毫秒。
            desktop::ensure_utf8_console();
            let first = args.get(1).context("fade-demo 需要素材A的路径")?;
            let second = args.get(2).context("fade-demo 需要素材B的路径")?;
            let fade: u64 = args
                .get(3)
                .and_then(|value| value.parse().ok())
                .unwrap_or(800);
            let hold: u64 = args
                .get(4)
                .and_then(|value| value.parse().ok())
                .unwrap_or(2500);
            // 第 6 位是效果名；以 `--` 开头的开关（`--windowed` / `--scr`）
            // 可以占这个位置，别当成效果名报错。
            let effect = parse_transition(args.get(5).filter(|value| !value.starts_with("--")))?;
            // 可选 `--windowed`：改用普通窗口、不挂桌面。
            //
            // 验证几何转场必须用这条通道：挂到桌面层后，壁纸被前台窗口整块盖住，
            // 全屏截图里只剩前台窗口，什么都抓不到；普通窗口会浮到最前面，
            // 抓屏才看得到画面。
            let windowed = args.iter().any(|value| value == "--windowed");
            // 可选 `--scr`：用**屏保的窗口形态**（全屏 + 置顶 + 不挂载）跑一遍。
            // 屏保出问题时用它复现：既保留可抓屏的性质（置顶窗口不会被前台盖住），
            // 又带上 `topmost` 这个屏保独有的变量。
            let scr_shape = args.iter().any(|value| value == "--scr");

            let first_path = std::path::PathBuf::from(first);
            let content = match classify(&first_path) {
                Some(WallpaperKind::Image) => WindowContent::Image(first_path),
                Some(WallpaperKind::Video) => WindowContent::Video(VideoConfig {
                    path: first_path,
                    volume: 0,
                    muted: true,
                }),
                None => bail!("素材A 不是支持的壁纸格式：{first}"),
            };

            let mut host = WallpaperHost::start(
                WindowConfig {
                    mode: if windowed {
                        WindowMode::Windowed
                    } else {
                        WindowMode::Fullscreen
                    },
                    auto_close: None,
                    mount: if windowed || scr_shape {
                        None
                    } else {
                        Some(MountOptions::default())
                    },
                    content: Some(content),
                    close_on_click: false,
                    topmost: scr_shape,
                    // 诊断入口保留棋盘格：画面没出来时能立刻分辨"没画"还是
                    // "画了没上屏"。但 `--scr` 是屏保的复现通道，必须和屏保
                    // 用同一套观感参数——否则"屏保露出棋盘格"这种问题在这里
                    // 永远复现不出来。
                    backdrop: if scr_shape {
                        Backdrop::Black
                    } else {
                        Backdrop::Checker
                    },
                    // 同理：屏保等首帧就绪才显示，诊断通道要能验证这段时序。
                    show_when_ready: scr_shape,
                },
                WallpaperFit::Fill,
            )?;

            println!(
                "素材A 已在显示，2 秒后切到素材B（{} {fade}ms）",
                effect.label()
            );
            std::thread::sleep(Duration::from_secs(2));

            host.send_command(test_wallpaper::wallpaper::PlayerCommand::Load {
                path: std::path::PathBuf::from(second),
                fade: Some(Fade {
                    effect,
                    duration: Duration::from_millis(fade),
                }),
            })?;

            // `send_command` 只是把命令丢给宿主线程就返回，而溶解（截帧 + 等新
            // 文件就绪 + 淡完那段）是在宿主线程里**阻塞**进行的。这里按"保持 +
            // 溶解 + 余量"来等，否则会在溶解刚结束、画面刚稳定时就把窗口关掉，
            // 抓屏只会抓到桌面壁纸，看起来像"切完就没了"。
            println!(
                "已切到素材B（{} {fade}ms + 保持 {hold}ms），可以抓屏了",
                effect.label()
            );
            std::thread::sleep(Duration::from_millis(hold + fade + 2500));

            host.close()?;
            println!("宿主已关闭");
            Ok(())
        }
        Some("capture") => {
            // 纯 GDI 截屏。参数是输出路径，默认写到当前目录 screen.bmp。
            desktop::ensure_utf8_console();
            let path = args.get(1).map(String::as_str).unwrap_or("screen.bmp");
            let (width, height) =
                test_wallpaper::platform::windows::capture::capture_screen_to_bmp(
                    std::path::Path::new(path),
                )?;
            println!("已保存 {path}（{width}x{height}）");
            Ok(())
        }
        Some("capture-window") => {
            // 只抓界面窗口本身。桌面上常有置顶的悬浮窗盖住半屏，
            // 屏幕截图永远看不到被盖住的部分，验界面布局必须用这个。
            desktop::ensure_utf8_console();
            let path = args.get(1).map(String::as_str).unwrap_or("ui.bmp");
            // 可选的第二个参数是窗口标题，默认抓管理界面。
            let title = args.get(2).map(String::as_str).unwrap_or(UI_WINDOW_TITLE);
            let (width, height) =
                test_wallpaper::platform::windows::capture::capture_window_to_bmp(
                    title,
                    std::path::Path::new(path),
                )?;
            println!("已保存 {path}（{width}x{height}）");
            Ok(())
        }
        Some("ui-close") => {
            // 模拟用户点标题栏的 ×：投一条 WM_CLOSE。
            // 这是验证"关窗 = 收进托盘，壁纸继续播"唯一能脚本化的入口。
            desktop::ensure_utf8_console();
            match window::find_top_level_by_title(UI_WINDOW_TITLE) {
                Some(hwnd) => {
                    window::request_close(hwnd);
                    println!("已向界面窗口 0x{:08X} 投递关闭请求", hwnd as u32);
                    println!("预期：窗口消失、托盘图标仍在、视频壁纸继续播放");
                    Ok(())
                }
                None => bail!("没有找到标题为「{UI_WINDOW_TITLE}」的窗口，界面可能已经关闭"),
            }
        }
        Some("ui-show") => {
            // 走和"第二个实例启动"完全相同的路径：给托盘窗口发唤醒消息。
            desktop::ensure_utf8_console();
            match tray::find() {
                Some(hwnd) => {
                    if tray::request_show(hwnd) {
                        println!("已请求托盘窗口 0x{:08X} 唤回界面", hwnd as u32);
                        Ok(())
                    } else {
                        bail!("向托盘窗口投递唤醒消息失败")
                    }
                }
                None => bail!("没有找到托盘窗口（程序没在运行？）"),
            }
        }
        Some("ui-quit") => {
            // 走和托盘菜单「退出程序」完全相同的分支，把退出链路脚本化：
            // 请求退出 → 唤醒界面 → 界面发 Close → eframe 收尾 → 摘托盘 → 停壁纸。
            desktop::ensure_utf8_console();
            match tray::find() {
                Some(hwnd) => {
                    if tray::request_quit(hwnd) {
                        println!("已请求退出（托盘窗口 0x{:08X}）", hwnd as u32);
                        println!("预期：界面关闭、托盘图标消失、mpv 进程退出、桌面复原");
                        Ok(())
                    } else {
                        bail!("向托盘窗口投递退出消息失败")
                    }
                }
                None => bail!("没有找到托盘窗口（程序没在运行？）"),
            }
        }
        Some("-h" | "--help" | "help") => {
            print_help();
            Ok(())
        }
        Some(other) => {
            // 打错子命令时明确报错。静默启动界面会让人以为参数被忽略了。
            bail!("未知子命令：{other}\n\n{}", help_text());
        }
        None => run_ui_entry(),
    }
}

/// 屏保的 `/c:<hwnd>` 调用：控制面板点「设置...」时会走这里。
///
/// 只认前缀，不看后面的 hwnd——我们不打算把界面嵌进那个对话框。
fn is_settings_request(arg: &str) -> bool {
    arg.to_ascii_lowercase().starts_with("/c:")
}

/// 把系统里的屏保状态打印成人能读的几行。
///
/// 「等待时间」「恢复登录」只读：这两项归 Windows 自带的屏保对话框管，
/// 这里读回来只是让用户知道"现在装上去会按什么条件触发"。
fn print_screensaver_state(snapshot: &screensaver_settings::Snapshot) {
    let settings = &snapshot.settings;
    match &settings.program {
        Some(path) => {
            let state = if screensaver_settings::is_installed(path) {
                "文件在"
            } else {
                "文件已经不在了，重新安装一次"
            };
            println!("屏保程序：{}（{state}）", path.display());
        }
        None => println!("屏保程序：未设置"),
    }
    let minutes = screensaver_settings::minutes_of(settings.timeout_secs);
    if minutes == 0 {
        println!("启动条件：等待时间为 0（从不自动启动）——装了也不会出来，");
        println!("          去 Windows 屏保设置里把「等待」调大");
    } else {
        println!("启动条件：空闲 {minutes} 分钟（由 Windows 屏保设置决定）");
    }
    println!(
        "屏保开关：{}",
        if settings.active {
            "已启用"
        } else {
            "已关闭"
        }
    );
    println!(
        "恢复登录：{}（由 Windows 屏保设置决定）",
        if settings.secure {
            "要求登录"
        } else {
            "直接回到桌面"
        }
    );

    let locked = snapshot.locked;
    if locked.any() {
        let mut fields = Vec::new();
        if locked.program {
            fields.push("程序");
        }
        if locked.timeout {
            fields.push("等待时间");
        }
        if locked.active {
            fields.push("开关");
        }
        if locked.secure {
            fields.push("恢复登录");
        }
        println!("注意：{} 由组策略管理，改这里不会生效", fields.join(" / "));
    }
}

/// 打开桌面程序（界面 + 托盘 + 壁纸）。
///
/// 单个进程只能有一个事件循环，所以这里是**全进程唯一**的界面入口：
/// 无参数启动、`.scr /c` 都是同一条路。
fn run_ui_entry() -> Result<()> {
    // 单实例保护：两个壁纸进程会各自催生壁纸层、各自挂窗口，
    // 画面互相覆盖，退出时还会互相拆楼层。
    match single_instance::acquire()? {
        single_instance::Acquired::Owner(guard) => {
            // 必须绑到具名变量：写成 `_` 会立刻 drop，互斥量随即释放，
            // 保护形同虚设。
            let _guard = guard;
            run_desktop_app()
        }
        single_instance::Acquired::AlreadyRunning => {
            // 已有实例在跑：不要弹框报错，直接把它的界面叫出来——
            // 用户双击图标的本意几乎总是"我要看到界面"。
            log::info!("已有实例在运行，尝试唤回它的界面");
            if single_instance::wake_existing() {
                Ok(())
            } else {
                single_instance::notify_already_running();
                Ok(())
            }
        }
    }
}

/// 完整的桌面程序：托盘 + 界面 + 壁纸，三者一起活到用户显式退出。
///
/// 顺序不能换：
/// 1. 先建服务 —— 它负责恢复上次的壁纸，界面出现之前桌面就该是对的。
/// 2. 再建托盘 —— 界面一关，唯一的入口就是托盘；托盘起不来时必须立刻报错，
///    否则用户关掉界面后既看不到图标也停不掉壁纸。
/// 3. 最后进界面事件循环 —— 它是阻塞的，且**只有一次机会**（见下）。
///
/// # 为什么界面只能跑一次
///
/// winit 的 `EVENT_LOOP_CREATED` 是进程级的：一个进程只能建一个事件循环，
/// 而且只在 web 平台会复位。eframe 的 `run_native` 内部就要建事件循环，
/// 所以"关掉窗口再重新打开"在本进程内做不到。
///
/// 这也决定了整个交互模型：**关窗 = 隐藏**，不是销毁重建。
fn run_desktop_app() -> Result<()> {
    let (service, startup) = Service::bootstrap();

    // 封面只解码一次：托盘线程拿 32px 的副本、界面拿 128px 的原图。
    // 放在这里而不是各个模块内部，是为了让"用哪张图"只有一个答案。
    let icon = IconImage::load(128);

    let mut tray = Tray::start(
        Box::new({
            let service = service.clone();
            move || tray_state(&service)
        }),
        Box::new({
            let service = service.clone();
            move |command| handle_tray_command(&service, command)
        }),
        Some(icon.clone()),
    )
    .context("创建托盘图标失败")?;

    ui::run(service.clone(), startup, Some(icon))?;

    // 走到这里说明界面是**真的**被关掉了（托盘的「退出程序」或页脚的按钮）。
    log::info!("界面已关闭，开始收尾");
    tray.shutdown();
    service.shutdown();
    log::info!("已退出");
    Ok(())
}

/// 托盘打开菜单时读的状态快照。
///
/// 读的是服务里那份小快照，不是管理器本体：界面上正在设置壁纸时管理器锁
/// 在后台线程手里，直接问管理器会让菜单卡住一两秒才弹出来。
/// 快照由界面每帧刷新、后台动作结束时也会刷新，足够新。
fn tray_state(service: &Service) -> TrayState {
    let view = service.view();
    let paused = view.paused;
    let kind = view.active_kind;

    // 摘要放在菜单第一行（灰色不可点），一眼能看出现在是什么状态。
    let summary = if service.busy().is_some() {
        "正在设置壁纸…".to_string()
    } else {
        match kind {
            Some(WallpaperKind::Video) => {
                let state = if paused { "已暂停" } else { "正在播放" };
                match view.video.as_deref() {
                    Some(path) => format!("{state} · {}", display_name(path)),
                    None => state.to_string(),
                }
            }
            Some(WallpaperKind::Image) => match view.image.as_deref() {
                Some(path) => format!("图片壁纸 · {}", display_name(path)),
                None => "图片壁纸".to_string(),
            },
            None => "未设置壁纸".to_string(),
        }
    };

    TrayState {
        // 「暂停」只对视频有意义：静态图没有画面在走，暂停了也看不出区别。
        // 图片时只亮「停止壁纸」，那个对两者都成立。
        has_video: kind == Some(WallpaperKind::Video),
        paused,
        summary,
    }
}

/// 执行托盘菜单命令。
///
/// 这些操作和界面里的按钮走**同一套**管理器方法，不存在"托盘改不了界面设的
/// 状态"这类分叉。
fn handle_tray_command(service: &Service, command: TrayCommand) {
    match command {
        TrayCommand::ShowUi => service.request_show(),
        TrayCommand::TogglePause => {
            {
                let mut manager = service.manager();
                let paused = manager.is_paused();
                if let Err(err) = manager.set_paused(!paused) {
                    log::warn!("托盘切换暂停失败：{err:#}");
                }
            }
            // 尽快把新状态写进快照，下次打开菜单才是对的。
            service.refresh_view();
        }
        TrayCommand::StopVideo => {
            {
                let mut manager = service.manager();
                if let Err(err) = manager.stop_wallpaper() {
                    log::warn!("托盘停止壁纸失败：{err:#}");
                }
            }
            service.refresh_view();
        }
        TrayCommand::Quit => service.request_quit(),
    }
}

/// `host` 子命令：创建宿主窗口，可选挂进桌面层。
///
/// 两个用途：
/// - 不带 `--mount`：验证窗口本身（步骤 1）——尺寸、DPI、绘制、线程退出。
/// - 带 `--mount`：验证桌面挂载（步骤 2）——图标可点、其它窗口能覆盖、退出复原。
fn run_host_command(args: &[String]) -> Result<()> {
    let mut mode = WindowMode::Fullscreen;
    // None 表示不限时，需要在命令行显式用 --seconds 0 指定。
    let mut auto_close_secs: Option<u64> = Some(DEFAULT_HOST_SECONDS);
    // None = 不挂载；Some(..) = 按给定参数挂载。
    let mut mount_options: Option<MountOptions> = None;
    // 要播放的视频 / 动图。None = 只画棋盘格。
    let mut video: Option<std::path::PathBuf> = None;
    // 验收用截屏：(输出路径, 等待秒数)。等待是为了让 mpv 出第一帧。
    let mut capture: Option<(String, u64)> = None;
    let mut capture_delay: u64 = 3;

    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--windowed" => mode = WindowMode::Windowed,
            // 实验开关：24H2 上"挂哪一层、要不要分层"存在多种说法，
            // 这四组参数能在同一台机器上实测出结论。
            // 这几个开关是**可叠加**的：分层方式与目标层是两个独立维度，
            // 叠加起来才能做对照实验（例如"非分层 + Progman"）。
            "--mount" => {
                mount_options.get_or_insert_with(MountOptions::default);
            }
            "--mount-plain" => {
                mount_options
                    .get_or_insert_with(MountOptions::default)
                    .layered = false;
            }
            "--mount-layered" => {
                mount_options
                    .get_or_insert_with(MountOptions::default)
                    .layered = true;
            }
            "--mount-workerw" => {
                mount_options
                    .get_or_insert_with(MountOptions::default)
                    .force = Some(MountStrategy::WorkerWUnderProgman);
            }
            "--mount-progman" => {
                mount_options
                    .get_or_insert_with(MountOptions::default)
                    .force = Some(MountStrategy::ProgmanBelowDefView);
            }
            "--mount-defview" => {
                mount_options
                    .get_or_insert_with(MountOptions::default)
                    .force = Some(MountStrategy::DefViewUnderIcons);
            }
            "--mount-bottom" => {
                mount_options
                    .get_or_insert_with(MountOptions::default)
                    .force = Some(MountStrategy::TopLevelBehindDesktop);
            }
            "--seconds" => {
                let raw = args.get(index + 1).context("--seconds 后面要跟一个秒数")?;
                let value: u64 = raw
                    .parse()
                    .with_context(|| format!("`{raw}` 不是合法的秒数"))?;
                // 0 单独约定为"不限时"：排查问题时需要窗口一直挂着慢慢观察。
                auto_close_secs = (value > 0).then_some(value);
                index += 1;
            }
            "--video" => {
                let raw = args
                    .get(index + 1)
                    .context("--video 后面要跟一个视频文件路径")?;
                let path = std::path::PathBuf::from(raw);
                // 测试源（`av://lavfi:...`）不是文件。只在显式写了协议前缀时放行，
                // 这样正常路径仍然严格校验——"路径打错"应该在建窗口之前就被拒绝，
                // 而不是等 mpv 起不来再报错。
                let is_uri = raw.starts_with("av://") || raw.starts_with("lavfi://");
                if !is_uri && !path.is_file() {
                    bail!("--video 指向的文件不存在：{}", path.display());
                }
                video = Some(path);
                index += 1;
            }
            "--capture" => {
                let raw = args
                    .get(index + 1)
                    .context("--capture 后面要跟一个输出路径")?;
                capture = Some((raw.clone(), 3));
                index += 1;
            }
            "--capture-delay" => {
                let raw = args
                    .get(index + 1)
                    .context("--capture-delay 后面要跟一个秒数")?;
                capture_delay = raw
                    .parse()
                    .with_context(|| format!("`{raw}` 不是合法的秒数"))?;
                index += 1;
            }
            "-h" | "--help" => {
                print!("{}", host_help_text());
                return Ok(());
            }
            other => bail!("host 不认识参数 `{other}`\n\n{}", host_help_text()),
        }
        index += 1;
    }

    let mount_to_desktop = mount_options.is_some();
    if mount_to_desktop && !mode.is_fullscreen() {
        // 挂一个 960x540 的窗口进桌面只会得到一张小图，没有验证价值，
        // 而且会让人误以为挂载失败。直接拒绝比"悄悄忽略"清楚。
        bail!("--mount 系列参数只能配全屏模式使用（不要同时给 --windowed）");
    }

    // 控制台默认代码页是 GBK，不切成 UTF-8 中文会乱码。
    desktop::ensure_utf8_console();

    let has_video = video.is_some();

    println!(
        "== 步骤 {} · {} ==",
        match (has_video, mount_to_desktop) {
            (true, true) => "3（视频 + 挂载）",
            (true, false) => "3（视频播放）",
            (false, true) => "2（挂载）",
            (false, false) => "1",
        },
        if has_video {
            "视频壁纸验证"
        } else {
            "宿主窗口验证"
        }
    );
    println!(
        "模式：{}",
        if mount_to_desktop {
            "全屏 + 挂载到桌面层"
        } else {
            mode.label()
        }
    );
    if mount_to_desktop {
        println!("说明：窗口会真正挂到桌面图标之后，桌面层级被改动。");
        println!("      退出时会自动解挂并让桌面重绘，退出后会做前后像素对比确认已复原。");
    } else if mode.is_fullscreen() {
        println!("说明：窗口覆盖主屏但**未挂载**桌面层，桌面结构与 Explorer 不受影响。");
    }
    match auto_close_secs {
        Some(secs) => println!("退出方式：点击窗口 / 按 ESC / {secs} 秒后自动关闭"),
        None => println!("退出方式：点击窗口 / 按 ESC（已禁用自动关闭）"),
    }
    println!();

    // 挂载会改动桌面层级，先拍一张快照，退出后再拍一张对比。
    // 这是唯一能证明"桌面真的复原了"的客观依据——窗口属性看不出来。
    let before = mount_to_desktop.then(mount::snapshot_desktop);
    if before.is_some() {
        println!("已记录挂载前的桌面像素快照（用于退出后比对）");
    }

    let config = WindowConfig {
        mode,
        mount: mount_options,
        auto_close: auto_close_secs.map(Duration::from_secs),
        // 命令行验证通道用和界面一致的默认：音量 50、静音。
        // 这里不读用户配置——`host` 子命令是排查工具，行为必须可复现，
        // 不能被用户在界面里调过的音量带偏。
        // 同一个参数既能给视频也能给图片：按扩展名分派到对应渲染器，
        // 这样 `host --mount --video 某张图.png` 就能单独验证图片渲染器。
        content: video.map(
            |path| match test_wallpaper::wallpaper::model::classify(&path) {
                Some(WallpaperKind::Image) => WindowContent::Image(path),
                _ => WindowContent::Video(VideoConfig {
                    path,
                    volume: 50,
                    muted: true,
                }),
            },
        ),
        // `host` 子命令是手工验证通道：让窗口点一下就退出，
        // 用户不会被一个盖住桌面的窗口困住。
        close_on_click: true,
        // 验证窗口不抢 Z 序：它只需要盖住桌面，不需要盖住任务栏。
        topmost: false,
        // `host` 子命令就是来验证几何的，棋盘格必须保留。
        backdrop: Backdrop::Checker,
        show_when_ready: false,
    };

    let started = std::time::Instant::now();
    // 命令行验证通道固定用「填充」：它要可复现，不能被用户配置带偏。
    let host = WallpaperHost::start(config, WallpaperFit::Fill)?;
    let info = host.info();
    let ready_ms = started.elapsed().as_millis();

    println!("窗口已就绪（{ready_ms} ms，创建 + 首次绘制都已完成）");
    println!("  HWND    0x{:08X}", info.hwnd as u32);
    println!("  位置    ({}, {})", info.rect.0, info.rect.1);
    println!("  尺寸    {} x {}", info.rect.2, info.rect.3);
    println!("  DPI     {}", info.dpi);
    println!("  可见    {}", if info.visible { "是" } else { "否" });
    println!(
        "  样式    {}",
        desktop::format_flags(info.style, info.ex_style)
    );
    println!("  线程    wallpaper-host（消息循环运行在其中）");

    // 视频壁纸：先把播放器的事实打出来（文件、进程号、日志位置）。
    // 进程号是有用的：出问题时用户能去任务管理器确认 mpv 到底起没起来。
    if let Some(video) = host.video_report() {
        println!("  视频    {}", video.file.display());
        println!(
            "  mpv     pid {} ｜ 日志 {}",
            video.mpv_pid,
            video.log_path.display()
        );
    }

    if let Some(report) = host.mount_report() {
        print_mount_report(report);
        println!();
        if has_video {
            println!("请现在确认：桌面上是正在播放的视频，图标在视频之上、能点能拖、能双击打开。");
        } else {
            println!("请现在确认桌面表现：图标能点能拖、双击能打开、打开别的窗口能盖住壁纸。");
        }
    } else if host.video_report().is_none() {
        // 绘制自检只对棋盘格有意义：播视频时画面内容由 mpv 决定，
        // 拿固定色去比对只会误报。
        let check = window::check_checkerboard(&info);
        match (check.first, check.second) {
            (Some(a), Some(b)) => println!(
                "  绘制    格(0,0)={} 格(1,0)={} 格边长={}px → {}",
                hex(a),
                hex(b),
                check.cell,
                if check.passed() {
                    "棋盘格已正确绘制 ✅"
                } else {
                    "颜色与预期不符 ❌"
                }
            ),
            _ => println!("  绘制    读不到窗口像素（GetPixel 返回 CLR_INVALID），跳过自检"),
        }
    }

    println!();
    println!("等待窗口关闭…");

    // 验收截屏：在宿主线程跑消息循环的同时，从主线程抓一张全屏图。
    //
    // 放在这里而不是宿主线程里，是因为宿主线程正阻塞在 GetMessageW 上；
    // 而截屏是纯 GDI 调用，任意线程都能做，不需要窗口句柄。
    // 等待是必需的：mpv 从进程启动到第一帧上屏实测要 300~600ms。
    if let Some((path, _)) = &capture {
        std::thread::sleep(Duration::from_secs(capture_delay));
        match test_wallpaper::platform::windows::capture::capture_screen_to_bmp(
            std::path::Path::new(path),
        ) {
            Ok((width, height)) => println!("已截屏 {path}（{width}x{height}）"),
            Err(err) => println!("截屏失败：{err:#}"),
        }
    }

    let code = host.join()?;

    println!(
        "宿主线程已退出（消息循环返回 {code}），窗口已销毁，总耗时 {} ms",
        started.elapsed().as_millis()
    );

    if let Some(before) = before {
        verify_desktop_restored(&before);
    }
    Ok(())
}

/// 打印挂载自检结果。每项都是可独立验证的事实，不是笼统的"成功"。
fn print_mount_report(report: &MountReport) {
    println!();
    println!("== 桌面挂载自检 ==");
    println!("  策略      {}", report.strategy.label());
    println!(
        "  目标窗口  {} 0x{:08X}",
        report.target_class, report.target as u32
    );
    if let Some(defview) = report.defview {
        println!("  图标层    0x{:08X}", defview as u32);
    }
    for line in &report.spawn_log {
        println!("  壁纸层    {line}");
    }
    println!(
        "  父窗口    {}",
        check_mark(report.parent_ok, "GetParent 等于目标")
    );
    println!(
        "  子窗口    {}",
        check_mark(report.child_style_ok, "WS_CHILD 已置位")
    );
    println!(
        "  Z 序      {}",
        match report.z_order_ok {
            Some(true) => "✅ 位于图标层之下".to_string(),
            Some(false) => "❌ 跑到图标层上面了（会挡住点击）".to_string(),
            None => "… 无法判定层级关系".to_string(),
        }
    );
    println!(
        "  命中测试  {}（桌面中心命中 {}）",
        check_mark(report.hit_test_ok, "点击未被壁纸截走"),
        if report.hit_test_class.is_empty() {
            "无窗口"
        } else {
            &report.hit_test_class
        }
    );
    println!(
        "  屏幕像素  {}",
        if report.paint_checked {
            format!(
                "{}{}",
                report.paint_summary(),
                if report.paint_matched > 0 {
                    "  ✅ 画面确实在屏幕上"
                } else {
                    "  ← 画面没上去或被擦掉"
                }
            )
        } else {
            format!(
                "{}（未指定期望色，仅记录，不参与判定）",
                report.paint_summary()
            )
        }
    );
    for line in &report.paint_detail {
        println!("             {line}");
    }
    if report.window_paint_readable > 0 {
        println!(
            "  窗口 DC   {}/{} 个采样点正确（说明绘制本身{}）",
            report.window_paint_matched,
            report.window_paint_readable,
            if report.window_paint_matched == report.window_paint_readable {
                "没问题，问题在合成/层级"
            } else {
                "也有问题"
            }
        );
    }
    println!(
        "  DWM 合成  {}",
        match report.dwm_cloaked {
            Some(0) => "✅ 未被 cloaked（正常参与合成）".to_string(),
            Some(other) => format!("❌ 被 cloaked（标志={other}），画面必然不可见"),
            None => "… 查询失败（系统不支持该属性）".to_string(),
        }
    );
    println!(
        "  结论      {}",
        if report.passed() {
            "挂载通过 ✅"
        } else {
            "挂载后自检未全部通过 ❌"
        }
    );
}

/// 退出后确认桌面复原：对比挂载前后的屏幕像素。
///
/// 只比"两次都属于桌面层"的点，避免中途开关窗口造成误判。
fn verify_desktop_restored(before: &mount::ScreenSnapshot) {
    let after = mount::snapshot_desktop();
    let (compared, changed) = before.diff(&after);

    println!();
    println!("== 桌面复原校验 ==");
    if compared == 0 {
        println!("  无可用采样点（桌面被窗口完全遮挡），跳过比对");
        return;
    }
    if changed == 0 {
        println!("  {compared} 个采样点与挂载前一致 → 桌面已复原 ✅");
        return;
    }

    println!("  {compared} 个采样点里有 {changed} 个与挂载前不同，尝试重放壁纸强制重绘…");
    // WorkerW 不会自己重画被腾出的区域，重放一次 SPI 让 Explorer 把壁纸铺回去。
    // 只带 SENDCHANGE，不动用户配置。
    if desktop_wallpaper::repaint_desktop() {
        let repaired = mount::snapshot_desktop();
        let (_, still) = before.diff(&repaired);
        println!(
            "  重放壁纸后：{}",
            if still == 0 {
                "已复原 ✅".to_string()
            } else {
                format!("仍有 {still} 个点不同，请运行 `cargo run -- probe` 检查桌面结构")
            }
        );
    } else {
        println!("  重放壁纸失败（可能当前是纯色壁纸）。请肉眼确认桌面是否正常。");
    }
}

/// `✅` / `❌` + 说明。
fn check_mark(ok: bool, what: &str) -> String {
    format!("{} {what}", if ok { "✅" } else { "❌" })
}

/// `(r, g, b)` 格式化成 `#RRGGBB`。
fn hex(rgb: (u8, u8, u8)) -> String {
    format!("#{:02X}{:02X}{:02X}", rgb.0, rgb.1, rgb.2)
}

fn print_help() {
    print!("{}", help_text());
}

/// 按界面上的中文名取过渡效果。
///
/// 用中文名而不是配置里的 key，是因为这条命令是给人敲的：`fade` / `curtain`
/// 还得回去查一遍，界面上的字直接照抄就行。
fn parse_transition(raw: Option<&String>) -> anyhow::Result<Transition> {
    let Some(raw) = raw else {
        return Ok(Transition::Fade);
    };
    Transition::ALL
        .into_iter()
        .find(|effect| effect.label() == raw.as_str())
        .with_context(|| {
            let names: Vec<&str> = Transition::ALL
                .iter()
                .map(|effect| effect.label())
                .collect();
            format!("不认识的过渡效果 `{raw}`，可选：{}", names.join(" / "))
        })
}

fn help_text() -> String {
    "\
动态视频壁纸

用法:
    test-wallpaper                启动管理界面
    test-wallpaper scr            进入屏保（全屏置顶播材质，任意输入退出）
    test-wallpaper scr 20         同上，20 秒后自动退出（调试用）
    test-wallpaper host           创建宿主窗口做验证（全屏，12 秒后自动关闭）
    test-wallpaper host --mount   同上，并挂载到桌面图标之后（步骤 2，会改动桌面层级）
    test-wallpaper host --windowed  同上，但用普通窗口（调试通道，不挂载）
    test-wallpaper host --seconds 30  自定义存活时长，0 = 不限时
    test-wallpaper probe          打印桌面窗口结构（只读，不改动桌面）
    test-wallpaper probe all      同上，连不可见的辅助窗口一起打印
    test-wallpaper capture a.bmp  抓一张屏（纯 GDI，用于客观核对画面）
    test-wallpaper capture-window ui.bmp  只抓界面窗口（被置顶窗盖住也能抓全）
    test-wallpaper capture-window x.bmp 标题   同上，按指定标题找窗口
    test-wallpaper ui-close       模拟点界面标题栏的 ×（验证「收进托盘，壁纸继续播」）
    test-wallpaper ui-show        让正在运行的程序把界面显示出来（走托盘 IPC）
    test-wallpaper ui-quit        让正在运行的程序退出（等同于托盘「退出程序」）
    test-wallpaper repair-desktop 修复桌面壁纸（隐藏并重绘壁纸层）
    test-wallpaper desk           诊断：打印桌面层采样点的像素与窗口
    test-wallpaper image-demo <图片A> [图片B] [溶解毫秒] [保持毫秒]
                                  诊断：在真实桌面层跑一次图片显示 + 交叉溶解
    test-wallpaper fade-demo <素材A> <素材B> [毫秒] [保持] [效果] [--windowed|--scr]
                                  诊断：真实宿主路径换片（图片/视频任意方向，可抓屏）
                                  效果：淡化 / 滑动 / 上滑 / 中心展开 / 窗帘（默认淡化）
                                  --windowed：普通窗口、不挂桌面，抓屏不会被前台窗口挡住
                                  --scr：屏保形态（全屏置顶 + 黑底 + 等首帧才显示）
    test-wallpaper scr-install    把自己装成系统屏保（只写程序路径 + 启用）
    test-wallpaper scr-uninstall  从系统屏保里移除（清掉 SCRNSAVE.EXE 并关掉开关）
    test-wallpaper scr-status     打印系统里的屏保设置（只读）
    test-wallpaper --help         显示本帮助

屏保:
    一般不用改文件名，直接 `scr-install`：它会在 exe 旁边补一个 test-wallpaper.scr，
    再写注册表和通知系统，之后到点自动启动。素材和过渡跟随壁纸配置：
    轮播清单非空就按清单轮，否则放当前壁纸；视频一律静音。
    「等待多久」「恢复时显示登录屏幕」请用 Windows 自带的屏保设置：
        控制面板 / 设置 → 个性化 → 锁屏界面 → 屏幕保护程序
        （或运行 control desk.cpl,,@screensaver）
    系统调用约定：/s 运行（等同 scr）、/c 打开本管理界面、/p 预览暂不支持。
"
    .to_string()
}

fn host_help_text() -> String {
    "\
test-wallpaper host —— 创建壁纸宿主窗口（步骤 1 / 2 / 3 验证）

参数:
    --video <路径>    在窗口里播放视频 / 动图（mp4 webm mkv mov gif 都行）
    --windowed        用 960x540 的普通窗口显示，不覆盖桌面（调试通道）
    --mount           全屏创建后挂载到桌面图标之后（步骤 2）
    --mount-plain     不加 WS_EX_LAYERED（默认就是不加，保留开关做对照）
    --mount-layered   加 WS_EX_LAYERED（GDI 对照实验用；会挡死 DXGI 呈现）
    --mount-defview   同上，强制挂 DefView 之下、图标列表之上（兜底通道）
    --mount-progman   同上，强制挂 Progman（官方文档描述的兜底路线）
    --mount-bottom    不挂载，把顶层窗口压到 Z 序最底（实验方案）
    --mount-workerw   同上，强制挂 Progman 下的 WorkerW（会发 0x052C，可能弄白桌面）
    --seconds <N>     存活 N 秒后自动关闭；N=0 表示一直显示
    --capture <路径>  第 3 秒抓一张全屏截图（验收用，配合 --capture-delay 调整）
    --capture-delay <N>  截图前等待的秒数，默认 3
    -h, --help        显示本帮助

关闭方式: 点击窗口 / 右键 / 按 ESC / 定时器（挂载后点击落在图标层，只有定时器和 ESC 有效）

注意:
    不带 --mount 时只建窗口，桌面图标与 Explorer 不受影响。
    带 --mount 时会真的改桌面层级，退出时自动解挂并重绘桌面。
    --video 需要 mpv：放在 vendor/mpv/mpv.exe，或用 WB_MPV_PATH 指定。
"
    .to_string()
}
