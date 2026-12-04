//! 壁纸相关的命令行小工具（不参与主程序，`cargo` 只会编译示例）。
//!
//! ```text
//! cargo run --example wallpaper_tool                  # 打印当前**系统**壁纸
//! cargo run --example wallpaper_tool -- classify <文件>  # 这个文件会被当成什么、怎么铺
//! cargo run --example wallpaper_tool -- dialog        # 弹系统文件对话框，看分类结果
//! ```
//!
//! 曾经的 `apply` 子命令已删除：它验证的是"静态图走 `SPI_SETDESKWALLPAPER`"，
//! 而图片现在和视频一样由 mpv 渲染，脱离程序单独设一张图没有意义
//! （窗口会被立即销毁）。要验证"设一张图"，请直接用界面或轮播。

use anyhow::{bail, Result};

use test_wallpaper::platform::windows::desktop_wallpaper;
use test_wallpaper::wallpaper::model::classify;
use test_wallpaper::wallpaper::WallpaperFit;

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
        Some("classify") => {
            let path = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("缺少参数。用法：classify <文件路径>"))?;
            let path = std::path::Path::new(&path);
            match classify(path) {
                Some(kind) => {
                    println!("{} → {}", path.display(), kind.label());
                    // 铺法是所有壁纸共用的，顺手把映射打出来，
                    // 排查"点了填充却没变化"时能一眼看出属性对不对。
                    for (name, value) in WallpaperFit::Fill.mpv_props() {
                        println!("  填充：--{name}={value}");
                    }
                }
                None => bail!("不支持的壁纸格式：{}", path.display()),
            }
            Ok(())
        }
        Some("dialog") => {
            // 单独验证系统文件对话框这条链路（COM 初始化 / 创建 / 过滤器 / 取消处理）。
            // 弹出后随便选一张图或一个视频，这里只把结果和会被判定成哪一类打印出来。
            match test_wallpaper::platform::windows::dialog::pick_wallpaper_file()? {
                Some(path) => {
                    let kind = test_wallpaper::wallpaper::model::classify(&path);
                    println!("已选择：{}（类型：{kind:?}）", path.display());
                }
                None => println!("已取消（取消不是错误）"),
            }
            Ok(())
        }
        Some(other) => bail!("未知子命令：{other}。可用：current / classify / dialog"),
    }
}
