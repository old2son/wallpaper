//! 静态壁纸的实机验证工具（不参与主程序，`cargo` 只会编译示例）。
//!
//! 用途：在**不开界面**的情况下直接验证"设置壁纸"这条链路，
//! 因为界面只能人工点，而这个可以脚本化、可以看退出码。
//!
//! ```text
//! cargo run --example wallpaper_tool                     # 打印当前系统壁纸
//! cargo run --example wallpaper_tool -- apply <图片> [fill|fit|stretch|center|tile]
//! ```
//!
//! 退出码：0 = 已设置且回读一致；1 = 调用成功但回读不一致或出错。

use std::path::Path;

use anyhow::{bail, Context, Result};

use test_wallpaper::platform::windows::desktop_wallpaper;
use test_wallpaper::storage::config::config_path;
use test_wallpaper::storage::Config;
use test_wallpaper::wallpaper::{WallpaperFit, WallpaperManager};

fn main() -> Result<()> {
    test_wallpaper::logging::init();

    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        None | Some("current") => {
            match desktop_wallpaper::current_wallpaper() {
                Some(path) => println!("当前壁纸：{}", path.display()),
                None => println!("当前壁纸：无（纯色）"),
            }
            Ok(())
        }
        Some("apply") => {
            let path = args
                .next()
                .context("缺少参数。用法：apply <图片路径> [契合度]")?;
            let fit = match args.next() {
                Some(text) => {
                    WallpaperFit::parse(&text).with_context(|| format!("不认识的契合度：{text}"))?
                }
                None => WallpaperFit::Fill,
            };

            // 走和界面**完全相同**的路径：manager → platform，并写入真实配置文件。
            // 这样才能顺带验证配置持久化，而不只是调一下 Win32。
            let config_file = config_path().ok();
            let config = match &config_file {
                Some(file) => Config::load(file)?,
                None => Config::default(),
            };
            let mut manager = WallpaperManager::new(config, config_file.clone());

            println!("下发：{path}（{}）", fit.label());
            let report = manager.apply_image(Path::new(&path), fit)?;
            println!("回读：{:?}", report.actual);

            if !report.verified {
                bail!("回读不一致，壁纸可能没有真正生效");
            }
            match config_file {
                Some(file) => println!("✅ 壁纸已生效，配置已写入：{}", file.display()),
                None => println!("✅ 壁纸已生效（未定位到配置目录，本次不会被记住）"),
            }
            Ok(())
        }
        Some("dialog") => {
            // 单独验证系统文件对话框这条链路（COM 初始化 / 创建 / 过滤器 / 取消处理）。
            // 弹出后随便选一张图或直接取消，这里只把结果打印出来。
            match test_wallpaper::platform::windows::dialog::pick_image_file()? {
                Some(path) => println!("已选择：{}", path.display()),
                None => println!("已取消（取消不是错误）"),
            }
            Ok(())
        }
        Some(other) => bail!("未知子命令：{other}。可用：current / apply / dialog"),
    }
}
