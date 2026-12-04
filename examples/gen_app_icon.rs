//! 生成内嵌的程序封面资产。
//!
//! 用法：
//! ```text
//! cargo run --example gen_app_icon -- yxn01.jpg assets/app_icon_128.rgba
//! ```
//!
//! 为什么需要这一步：内嵌兜底要求像素在**编译期**就存在（`include_bytes!`），
//! 而项目不想为此引入图片解码库。所以用系统 Shell 缩略图接口解码一次，
//! 把原始 RGBA 落盘，之后再随二进制一起编进去。
//!
//! 换封面时：先跑这个命令，再重新编译。只换外部文件（exe 同目录的
//! `yxn01.jpg`）则不必重新编译，见 `platform::windows::app_icon`。

use std::path::PathBuf;

use test_wallpaper::platform::windows::app_icon::{self, IconImage};

/// 资产边长，必须与 `app_icon` 里的常量一致。
const SIDE: u32 = 128;

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args_os().skip(1);
    let source = args
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(app_icon::ICON_FILE));
    let output = args
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("assets/app_icon_128.rgba"));

    println!("源图片：{}", source.display());
    let icon = IconImage::from_file(&source, SIDE)?;

    // 顺手做一次质量核对：调用成功不等于画面可用（全黑/全透明都算失败）。
    let stats = Stats::of(&icon);
    println!(
        "输出尺寸：{}×{}，不透明 {:.1}%，非纯黑 {:.1}%",
        icon.size,
        icon.size,
        stats.opaque * 100.0,
        stats.non_black * 100.0
    );
    if stats.opaque < 0.5 {
        anyhow::bail!("算出来的图有一半以上是透明的，多半是解码失败");
    }
    if stats.non_black < 0.05 {
        anyhow::bail!("算出来的图几乎全黑，多半是解码失败");
    }

    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(&output, &icon.pixels)?;
    println!("已写入：{}（{} 字节）", output.display(), icon.pixels.len());
    Ok(())
}

/// 像素统计，用来判断"图是不是真的有内容"。
struct Stats {
    opaque: f32,
    non_black: f32,
}

impl Stats {
    fn of(icon: &IconImage) -> Self {
        let total = (icon.size * icon.size).max(1) as f32;
        let mut opaque = 0u32;
        let mut non_black = 0u32;
        for pixel in icon.pixels.chunks_exact(4) {
            if pixel[3] > 200 {
                opaque += 1;
            }
            if pixel[0] as u32 + pixel[1] as u32 + pixel[2] as u32 > 24 {
                non_black += 1;
            }
        }
        Self {
            opaque: opaque as f32 / total,
            non_black: non_black as f32 / total,
        }
    }
}
