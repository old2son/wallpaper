//! 程序入口。
//!
//! 启动顺序有讲究，不能调换：
//! 1. 初始化日志 —— 之后任何一步失败才有痕迹可查。
//! 2. 声明 DPI 感知 —— **必须在创建任何窗口之前**。
//! 3. 启动 egui 界面（内部会创建窗口）。
//!
//! release 版用 `windows_subsystem = "windows"` 去掉黑色控制台窗口；
//! debug 版保留控制台，方便看日志。

// 只有 release 构建隐藏控制台，debug 构建保留以便查看 log 输出。
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use anyhow::Result;

fn main() -> Result<()> {
    test_wallpaper::logging::init();
    log::info!("启动 test-wallpaper v{}", env!("CARGO_PKG_VERSION"));

    // DPI 感知必须在窗口创建前设置，详见 platform::windows::dpi 的模块注释。
    test_wallpaper::platform::windows::dpi::enable_per_monitor_dpi_awareness();

    test_wallpaper::ui::run()?;
    log::info!("主窗口已关闭，程序退出");
    Ok(())
}
