//! 命令通道自检：验证"界面点暂停，画面真的停住"。
//!
//! 用法：
//! ```text
//! cargo run --example host_control -- test1.mp4
//! ```
//!
//! 它验证的是一条很长的链路，任何一环断了都会失败：
//!
//! ```text
//! 主线程 send_command
//!   → mpsc 队列
//!   → PostMessage(WM_APP_COMMAND)
//!   → 宿主线程 wnd_proc 取出处理器
//!   → 闭包从队列取命令
//!   → MpvProcessPlayer::set_paused
//!   → 命名管道 JSON IPC
//!   → mpv 真的暂停
//! ```
//!
//! 判据不靠日志（日志只能证明"命令发出去了"），靠**像素**：
//! 暂停期间连拍两张，画面必须完全一致；恢复后再拍一张，必须与暂停时不同。
//!
//! 为什么单独做成 example：它要建真窗口、起真 mpv、抓屏幕，
//! 不适合放进 `cargo test`（CI 上没桌面、没 mpv）。

use std::path::Path;
use std::time::Duration;

use anyhow::{bail, Context, Result};

use test_wallpaper::platform::windows::capture;
use test_wallpaper::platform::windows::window::{
    Backdrop, VideoConfig, WindowConfig, WindowContent, WindowMode,
};
use test_wallpaper::wallpaper::{PlayerCommand, WallpaperFit, WallpaperHost};

fn main() -> Result<()> {
    test_wallpaper::logging::init();

    let file = std::env::args()
        .nth(1)
        .context("用法：host_control <视频路径>")?;
    let path = std::path::PathBuf::from(&file);
    if !path.is_file() {
        bail!("文件不存在：{file}");
    }

    let config = WindowConfig {
        // 普通窗口就够：要验的是"命令能不能到 mpv"，不是挂载。
        mode: WindowMode::Windowed,
        // 不限时：由本程序自己关，避免验证过程中窗口自己消失。
        auto_close: None,
        mount: None,
        content: Some(WindowContent::Video(VideoConfig {
            path,
            // 自检不该出声。
            volume: 50,
            muted: true,
        })),
        // 鼠标划过窗口不该把自检打断——第一次跑就是被这个坑到，
        // 命令还没发出去窗口已经被一次点击关掉了。
        close_on_click: false,
        // 自检窗口不抢 Z 序：它只要浮在普通窗口之上，不需要盖住任务栏。
        topmost: false,
        // 自检时画面可能还没上来，棋盘格能区分"没画"和"画了看不见"。
        backdrop: Backdrop::Checker,
        show_when_ready: false,
    };

    // 这个自检只关心暂停/恢复，铺法用默认的「填充」。
    let mut host = WallpaperHost::start(config, WallpaperFit::Fill)?;
    let info = host.info();
    println!(
        "宿主已就绪：HWND 0x{:08X}，位置 ({}, {}) {}x{}",
        info.hwnd as u32, info.rect.0, info.rect.1, info.rect.2, info.rect.3
    );
    if let Some(report) = host.video_report() {
        println!(
            "mpv pid {}，日志 {}",
            report.mpv_pid,
            report.log_path.display()
        );
    }

    // 等第一帧出来。太早抓图会抓到还没画上的窗口，导致"暂停前后都一样"
    // 的假通过。
    std::thread::sleep(Duration::from_millis(1800));

    println!("发送：暂停");
    host.send_command(PlayerCommand::SetPaused(true))?;
    // 暂停要等 mpv 处理完并停住最后一帧，再抓。
    std::thread::sleep(Duration::from_millis(700));
    let (w, h) = capture::capture_screen_to_bmp(Path::new("ctrl_pause_a.bmp"))?;
    println!("  抓图 ctrl_pause_a.bmp（{w}x{h}）");

    std::thread::sleep(Duration::from_millis(1200));
    capture::capture_screen_to_bmp(Path::new("ctrl_pause_b.bmp"))?;
    println!("  抓图 ctrl_pause_b.bmp（间隔 1.2 秒）");

    println!("发送：恢复");
    host.send_command(PlayerCommand::SetPaused(false))?;
    std::thread::sleep(Duration::from_millis(700));
    capture::capture_screen_to_bmp(Path::new("ctrl_play.bmp"))?;
    println!("  抓图 ctrl_play.bmp");

    println!("发送：音量 30 + 取消静音");
    host.send_command(PlayerCommand::SetVolume(30))?;
    host.send_command(PlayerCommand::SetMuted(false))?;
    std::thread::sleep(Duration::from_millis(400));

    host.close()?;
    println!("已关闭，退出");
    Ok(())
}
