//! 缩略图自检：对给定文件取预览，打印尺寸与像素统计。
//!
//! 用法：
//! ```text
//! cargo run --example thumbnail_check -- test1.jpg test1.mp4 test1.gif
//! ```
//!
//! 为什么输出统计而不是存成图片：判定"系统到底给没给画面"需要客观数字。
//! 尺寸对但像素全黑、或 alpha 全 0，都是"看起来调用成功、实际不能用"的
//! 典型情况，光看一眼文件大小是发现不了的。

use std::path::Path;

use test_wallpaper::platform::windows::thumbnail;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        println!("用法：thumbnail_check <文件>...");
        return Ok(());
    }

    for arg in args {
        let path = Path::new(&arg);
        println!("── {} ──", path.display());
        match thumbnail::load(path, 320) {
            Ok(thumb) => {
                let total = (thumb.width * thumb.height) as usize;
                let mut sum = 0u64;
                let mut opaque = 0usize;
                let mut non_black = 0usize;
                for pixel in thumb.pixels.chunks_exact(4) {
                    let luma =
                        (pixel[0] as u32 * 299 + pixel[1] as u32 * 587 + pixel[2] as u32 * 114)
                            / 1000;
                    sum += luma as u64;
                    if pixel[3] > 0 {
                        opaque += 1;
                    }
                    if luma > 8 {
                        non_black += 1;
                    }
                }
                println!(
                    "  尺寸    {}x{}（{} 像素）",
                    thumb.width, thumb.height, total
                );
                println!(
                    "  平均亮度 {} / 255",
                    if total > 0 { sum / total as u64 } else { 0 }
                );
                println!(
                    "  不透明   {opaque}/{total} = {:.1}%",
                    opaque as f64 * 100.0 / total.max(1) as f64
                );
                println!(
                    "  非纯黑   {non_black}/{total} = {:.1}%",
                    non_black as f64 * 100.0 / total.max(1) as f64
                );
                // 判据：要有尺寸、要基本不透明、要有相当比例的可见像素。
                // 三个都满足才算"真的取到了画面"。
                let ok = thumb.width > 0
                    && thumb.height > 0
                    && opaque * 10 >= total * 9
                    && non_black * 20 >= total;
                println!("  结论    {}", if ok { "可用 ✅" } else { "可疑 ❌" });
            }
            Err(err) => {
                // 失败也要如实打印：mkv / webm 没有系统缩略图提供者时，
                // 这里失败是预期行为，界面会显示"无法预览"。
                println!("  失败    {err:#}");
            }
        }
        println!();
    }

    Ok(())
}
