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

use test_wallpaper::platform::windows::window::{self, WindowConfig, WindowMode};
use test_wallpaper::platform::windows::{desktop, dpi};
use test_wallpaper::ui;
use test_wallpaper::wallpaper::WallpaperHost;

/// `host` 子命令默认的存活时长。
///
/// 全屏窗口会盖住整个桌面，给个默认上限，避免退出路径出问题时用户被困住。
const DEFAULT_HOST_SECONDS: u64 = 12;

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
        Some("-h" | "--help" | "help") => {
            print_help();
            Ok(())
        }
        Some(other) => {
            // 打错子命令时明确报错。静默启动界面会让人以为参数被忽略了。
            bail!("未知子命令：{other}\n\n{}", help_text());
        }
        None => {
            ui::run()?;
            log::info!("主窗口已关闭，程序退出");
            Ok(())
        }
    }
}

/// `host` 子命令：创建宿主窗口并验证它。
///
/// 这是步骤 1 的验证入口。它**不挂载桌面**，只证明四件事：
/// 窗口能建、尺寸/DPI 正确、棋盘格画上了、线程能干净退出。
fn run_host_command(args: &[String]) -> Result<()> {
    let mut mode = WindowMode::Fullscreen;
    // None 表示不限时，需要在命令行显式用 --seconds 0 指定。
    let mut auto_close_secs: Option<u64> = Some(DEFAULT_HOST_SECONDS);

    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--windowed" => mode = WindowMode::Windowed,
            "--seconds" => {
                let raw = args.get(index + 1).context("--seconds 后面要跟一个秒数")?;
                let value: u64 = raw
                    .parse()
                    .with_context(|| format!("`{raw}` 不是合法的秒数"))?;
                // 0 单独约定为"不限时"：排查问题时需要窗口一直挂着慢慢观察。
                auto_close_secs = (value > 0).then_some(value);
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

    // 控制台默认代码页是 GBK，不切成 UTF-8 中文会乱码。
    desktop::ensure_utf8_console();

    println!("== 步骤 1 · 宿主窗口验证 ==");
    println!("模式：{}", mode.label());
    if mode.is_fullscreen() {
        println!("说明：窗口覆盖主屏但**未挂载**桌面层，桌面结构与 Explorer 不受影响。");
    }
    match auto_close_secs {
        Some(secs) => println!("退出方式：点击窗口 / 按 ESC / {secs} 秒后自动关闭"),
        None => println!("退出方式：点击窗口 / 按 ESC（已禁用自动关闭）"),
    }
    println!();

    let config = WindowConfig {
        mode,
        auto_close: auto_close_secs.map(Duration::from_secs),
    };

    let started = std::time::Instant::now();
    let host = WallpaperHost::start(config)?;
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

    // 绘制自检：采样两个相邻格子的中心，颜色必须分别等于两块设计底色。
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

    println!();
    println!("等待窗口关闭…");
    let code = host.join()?;

    println!(
        "宿主线程已退出（消息循环返回 {code}），窗口已销毁，总耗时 {} ms",
        started.elapsed().as_millis()
    );
    Ok(())
}

/// `(r, g, b)` 格式化成 `#RRGGBB`。
fn hex(rgb: (u8, u8, u8)) -> String {
    format!("#{:02X}{:02X}{:02X}", rgb.0, rgb.1, rgb.2)
}

fn print_help() {
    print!("{}", help_text());
}

fn help_text() -> String {
    "\
动态视频壁纸

用法:
    test-wallpaper                启动管理界面
    test-wallpaper host           创建宿主窗口做验证（全屏，12 秒后自动关闭）
    test-wallpaper host --windowed  同上，但用普通窗口（调试通道）
    test-wallpaper host --seconds 30  自定义存活时长，0 = 不限时
    test-wallpaper probe          打印桌面窗口结构（只读，不改动桌面）
    test-wallpaper probe all      同上，连不可见的辅助窗口一起打印
    test-wallpaper --help         显示本帮助
"
    .to_string()
}

fn host_help_text() -> String {
    "\
test-wallpaper host —— 创建壁纸宿主窗口（步骤 1 验证）

参数:
    --windowed        用 960x540 的普通窗口显示，不覆盖桌面
    --seconds <N>     存活 N 秒后自动关闭；N=0 表示一直显示
    -h, --help        显示本帮助

关闭方式: 点击窗口 / 右键 / 按 ESC / 定时器

注意: 这一步只建窗口，不挂载到桌面层。桌面图标与 Explorer 不受影响。
"
    .to_string()
}
