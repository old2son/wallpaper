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

use anyhow::{bail, Result};

use test_wallpaper::platform::windows::{desktop, dpi};
use test_wallpaper::ui;

fn main() -> Result<()> {
    test_wallpaper::logging::init();
    log::info!("启动 test-wallpaper v{}", env!("CARGO_PKG_VERSION"));

    // DPI 感知必须在窗口创建前设置，详见 platform::windows::dpi 的模块注释。
    // probe 也需要它：否则 GetWindowRect 返回的是被系统缩放过的逻辑坐标，
    // 探测出来的尺寸会跟实际物理像素对不上。
    dpi::enable_per_monitor_dpi_awareness();

    match std::env::args().nth(1).as_deref() {
        Some("probe") => {
            // 探测只读，跑完就退出，不进入界面。
            // 第二个参数 all 表示连不可见的辅助窗口一起打印。
            let show_all = std::env::args().nth(2).as_deref() == Some("all");
            desktop::ensure_utf8_console();
            desktop::run_probe(show_all);
            Ok(())
        }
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

fn print_help() {
    print!("{}", help_text());
}

fn help_text() -> String {
    "\
动态视频壁纸

用法:
    test-wallpaper            启动管理界面
    test-wallpaper probe      打印桌面窗口结构（只读，不改动桌面）
    test-wallpaper probe all  同上，连不可见的辅助窗口一起打印
    test-wallpaper --help     显示本帮助
"
    .to_string()
}
