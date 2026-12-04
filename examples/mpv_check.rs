//! mpv 控制通道自检（手动运行，不参与打包）。
//!
//! 目的：在没有窗口、没有 GPU 呈现的干净环境里，验证 JSON IPC 的每一条
//! 命令都能**往返成功**——也就是"界面点暂停，mpv 真的暂停了"。
//!
//! 用法：
//! ```text
//! cargo run --example mpv_check -- test1.mp4
//! cargo run --example mpv_check            # 不传文件时用内置测试源
//! ```
//!
//! 为什么单独做成 example 而不是单元测试：它需要外部的 mpv.exe，
//! 而 `cargo test` 应该在没装 mpv 的机器上也能全绿。

use std::time::Duration;

use anyhow::{bail, Result};

use test_wallpaper::wallpaper::model::{PlaybackState, VideoSource};
use test_wallpaper::wallpaper::player::{MpvProcessPlayer, Player, PlayerOptions};

fn main() -> Result<()> {
    test_wallpaper::logging::init();

    let file = std::env::args().nth(1);
    let source = match &file {
        Some(path) => {
            if !std::path::Path::new(path).is_file() {
                bail!("文件不存在：{path}");
            }
            VideoSource::from_path(path)
        }
        // 没有素材时用 ffmpeg 的 color 源：mpv 的 lavfi 输入，
        // 不依赖磁盘上任何文件，任何机器都能跑。
        None => VideoSource::from_path("av://lavfi:color=c=0x336699:s=640x360:d=600"),
    };

    println!("== mpv 控制通道自检 ==");
    println!("输入：{}", source.path.display());
    println!(
        "mpv ：{}",
        test_wallpaper::wallpaper::player::locate_mpv()?.display()
    );

    let mut options = PlayerOptions::new(0);
    options.headless = true;
    // 这里**故意不手动设静音**：`PlayerOptions::new` 的默认值就是静音
    // （产品决策：壁纸是常驻程序，第一次运行不该突然出声）。
    // 下面会直接从 mpv 读回 `mute` 属性，验证这条默认真的落到 mpv 里了，
    // 而不只是我们记了个 bool。

    let started = std::time::Instant::now();
    let mut player = MpvProcessPlayer::spawn(source, options)?;
    println!(
        "已启动（pid {}，{} ms）",
        player.pid(),
        started.elapsed().as_millis()
    );

    // 每条命令走一次完整的"写管道 → 读回 request_id 匹配的响应"，
    // 任何一条拿不到 success 就会在 ? 处失败——这就是要验证的东西。
    let mut checks = 0;

    // 默认静音必须体现在 mpv 内部，而不是我们的 bool 字段。
    // `query_property` 走的是真正的 `get_property` 往返，
    // 这也顺带验证了查询通道（接界面时显示真实状态要用它）。
    let mute = player.query_property("mute")?;
    checks += 1;
    if mute != serde_json::json!(true) {
        bail!("默认静音没生效：mpv 内部的 mute = {mute}");
    }
    println!("  查询 mute={mute}      ✅（默认静音）");

    player.set_paused(true)?;
    checks += 1;
    println!("  set pause=true    ✅");
    if player.state() != PlaybackState::Paused {
        bail!("状态没跟着变：期望 Paused，实际 {:?}", player.state());
    }

    std::thread::sleep(Duration::from_millis(300));

    player.set_paused(false)?;
    checks += 1;
    println!("  set pause=false   ✅");
    if player.state() != PlaybackState::Playing {
        bail!("状态没跟着变：期望 Playing，实际 {:?}", player.state());
    }

    player.set_volume(35)?;
    checks += 1;
    println!("  set volume=35     ✅");
    if player.volume() != 35 {
        bail!("音量没跟着变：期望 35，实际 {}", player.volume());
    }

    player.set_muted(false)?;
    checks += 1;
    println!("  set mute=false    ✅");

    player.set_muted(true)?;
    checks += 1;
    println!("  set mute=true     ✅");

    // 超过 100 的音量应该被夹住，而不是原样丢给 mpv。
    player.set_volume(250)?;
    checks += 1;
    if player.volume() != 100 {
        bail!("音量为应被夹到 100，实际 {}", player.volume());
    }
    println!("  set volume=250 → 100（已夹住）✅");

    if !player.is_running() {
        bail!("mpv 进程意外退出了");
    }
    println!("  进程存活          ✅");

    println!();
    println!(
        "全部 {checks} 条 IPC 命令往返成功。mpv 日志：{}",
        player.log_path().display()
    );

    // 这里显式 drop 会走"先 quit 再兜底 kill"的收尾路径，
    // 顺便验证了退出不会卡住（Drop 里最多等 800ms）。
    drop(player);
    println!(
        "播放器已正常退出（耗时 {} ms）",
        started.elapsed().as_millis()
    );

    Ok(())
}
