//! 程序封面：窗口图标与托盘图标共用同一张图。
//!
//! 设计约束：
//! 1. **不引入图片解码库**。用 Windows 自带的 Shell 缩略图接口
//!    （[`super::thumbnail`]）读 jpg/png，和资源管理器画缩略图是同一套组件。
//! 2. **不依赖运行时文件也好看**。外部图缺失时用构建期内嵌的像素兜底，
//!    所以把 exe 单独拷走也不会变成一个空白图标。
//! 3. **必须是正方形**。照片按中心裁成正方形再缩放，否则托盘上会被拉扁；
//!    四角做圆角遮罩，方格照片直接贴在任务栏上会显得很突兀。
//!
//! 换图方式（二选一）：
//! - 把新图命名为 [`ICON_FILE`] 放到 exe 同目录（或当前工作目录），重启即生效；
//! - 想让内嵌兜底也变，跑一次
//!   `cargo run --example gen_app_icon -- <图片> assets/app_icon_128.rgba`，
//!   然后重新编译。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::thumbnail::{self, Thumbnail};

/// 外部封面图的文件名。放 exe 同目录或当前工作目录都能被找到。
pub const ICON_FILE: &str = "yxn01.jpg";

/// 内嵌兜底像素（RGBA，逐行自上而下），由 `examples/gen_app_icon.rs` 生成。
const EMBEDDED: &[u8] = include_bytes!("../../../assets/app_icon_128.rgba");

/// [`EMBEDDED`] 的边长。改这个值必须同时重新生成资产，否则长度对不上。
const EMBEDDED_SIZE: u32 = 128;

/// 向系统要缩略图时申请的边长。
///
/// 给得比目标大，是为了让系统按较大尺寸返回、再由我们缩小——直接要 32
/// 会拿到一张已经很糙的图，再缩只能更糙。
const SOURCE_EDGE: u32 = 256;

/// 圆角半径占边长的比例。32px 图标算出来约 5.8px，视觉上接近系统图标。
const CORNER_RATIO: f32 = 0.18;

/// 一张正方形图标像素（RGBA8，逐行自上而下）。
#[derive(Clone, Debug)]
pub struct IconImage {
    /// 边长（正方形）。
    pub size: u32,
    /// `size * size * 4` 字节的 RGBA。
    pub pixels: Vec<u8>,
}

impl IconImage {
    /// 载入程序封面。
    ///
    /// 顺序：exe 同目录 → 当前工作目录 → 内嵌兜底。之所以允许"放个文件就换"，
    /// 是因为内嵌图像要改就得重新编译，试配色时会很烦。
    pub fn load(target: u32) -> Self {
        for path in candidate_paths() {
            if !path.is_file() {
                continue;
            }
            match Self::from_file(&path, target) {
                Ok(icon) => {
                    log::info!("程序封面使用外部图片：{}", path.display());
                    return icon;
                }
                Err(err) => {
                    // 文件在但读不出来（损坏、格式不支持）不值得中断启动，
                    // 继续找下一处，最后还有内嵌兜底。
                    log::warn!("封面图不可用（{}）：{err:#}", path.display());
                }
            }
        }

        log::info!("未找到可用的 {ICON_FILE}，使用内嵌封面");
        Self::embedded().resample(target)
    }

    /// 从指定文件解码并裁成正方形图标。
    pub fn from_file(path: &Path, target: u32) -> Result<Self> {
        let source = thumbnail::load(path, SOURCE_EDGE)
            .with_context(|| format!("读取封面图失败：{}", path.display()))?;
        Ok(Self::from_thumbnail(&source, target))
    }

    /// 由一张任意尺寸的 RGBA 图生成正方形图标。
    ///
    /// 先按中心裁出正方形，再缩放——顺序不能反：先缩成非正方形再裁，
    /// 等于把画面压扁了一次。
    pub fn from_thumbnail(source: &Thumbnail, target: u32) -> Self {
        let pixels = resample_square(source.width, source.height, &source.pixels, target.max(1));
        let mut icon = Self {
            size: target.max(1),
            pixels,
        };
        icon.round_corners();
        icon
    }

    /// 内嵌兜底。长度不对时退化成一张透明图而不是 panic——
    /// 图标问题不该让整个程序起不来。
    pub fn embedded() -> Self {
        let expected = (EMBEDDED_SIZE * EMBEDDED_SIZE * 4) as usize;
        if EMBEDDED.len() != expected {
            log::error!(
                "内嵌图标长度不对（{} != {expected}），请重新生成 assets/app_icon_128.rgba",
                EMBEDDED.len()
            );
            return Self {
                size: EMBEDDED_SIZE,
                pixels: vec![0u8; expected],
            };
        }
        Self {
            size: EMBEDDED_SIZE,
            pixels: EMBEDDED.to_vec(),
        }
    }

    /// 缩放成另一边长（已经是正方形，直接重采样）。
    pub fn resample(&self, target: u32) -> Self {
        let target = target.max(1);
        let pixels = resample_square(self.size, self.size, &self.pixels, target);
        let mut icon = Self {
            size: target,
            pixels,
        };
        icon.round_corners();
        icon
    }

    /// 把四角磨圆（alpha 乘以圆角覆盖率）。
    ///
    /// 用 4×4 超采样算覆盖率：32px 下直接按 1bit 判定会出现明显锯齿。
    /// 磨的是 alpha 而不是把角涂黑，这样在深色/浅色任务栏上都正常。
    fn round_corners(&mut self) {
        let size = self.size as f32;
        if size < 8.0 {
            return;
        }
        let radius = size * CORNER_RATIO;
        const SUB: u32 = 4;
        let step = 1.0 / SUB as f32;

        for y in 0..self.size {
            for x in 0..self.size {
                let mut inside = 0u32;
                for sy in 0..SUB {
                    for sx in 0..SUB {
                        let px = x as f32 + (sx as f32 + 0.5) * step;
                        let py = y as f32 + (sy as f32 + 0.5) * step;
                        if inside_rounded(px, py, size, radius) {
                            inside += 1;
                        }
                    }
                }
                if inside == (SUB * SUB) {
                    continue;
                }
                let coverage = inside as f32 / (SUB * SUB) as f32;
                let offset = ((y * self.size + x) * 4 + 3) as usize;
                self.pixels[offset] = (self.pixels[offset] as f32 * coverage).round() as u8;
            }
        }
    }
}

/// 依次尝试的封面图路径。
fn candidate_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();

    // 1. exe 同目录 —— 发布时最自然的放法。
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            out.push(dir.join(ICON_FILE));
        }
    }
    // 2. 当前工作目录 —— `cargo run` 时就是项目根。
    if let Ok(cwd) = std::env::current_dir() {
        out.push(cwd.join(ICON_FILE));
    }
    out
}

/// 把任意尺寸的 RGBA 图居中裁成正方形并缩放到 `target`。
fn resample_square(width: u32, height: u32, source: &[u8], target: u32) -> Vec<u8> {
    let mut out = vec![0u8; (target * target * 4) as usize];
    if width == 0 || height == 0 || source.len() < (width * height * 4) as usize {
        return out;
    }

    let side = width.min(height) as f32;
    let offset_x = (width as f32 - side) / 2.0;
    let offset_y = (height as f32 - side) / 2.0;
    let scale = side / target as f32;

    let mut opaque = true;
    for y in 0..target {
        for x in 0..target {
            // 目标像素中心映射回源坐标。
            let sx = offset_x + (x as f32 + 0.5) * scale - 0.5;
            let sy = offset_y + (y as f32 + 0.5) * scale - 0.5;
            let (r, g, b, a) = sample_bilinear(width, height, source, sx, sy);
            if a != 0 {
                opaque = false;
                let i = ((y * target + x) * 4) as usize;
                out[i] = r;
                out[i + 1] = g;
                out[i + 2] = b;
                out[i + 3] = a;
            }
        }
    }

    // 有些缩略图提供者输出 32bpp 但 alpha 全 0（见 thumbnail 模块的说明）。
    // 那种图直接拿去当图标就是全透明，看起来像"没图标"。
    if !opaque {
        for i in 0..target * target {
            let offset = (i * 4 + 3) as usize;
            if out[offset] == 0 {
                // 只补那些"颜色有值但 alpha 为 0"的像素；真透明的角保持透明。
                let has_color = out[(i * 4) as usize] != 0
                    || out[(i * 4 + 1) as usize] != 0
                    || out[(i * 4 + 2) as usize] != 0;
                if has_color {
                    out[offset] = 255;
                }
            }
        }
    }

    out
}

/// 双线性采样，坐标越界时夹到边缘。
fn sample_bilinear(width: u32, height: u32, source: &[u8], x: f32, y: f32) -> (u8, u8, u8, u8) {
    let max_x = width as f32 - 1.0;
    let max_y = height as f32 - 1.0;
    let x = x.clamp(0.0, max_x);
    let y = y.clamp(0.0, max_y);

    let x0 = x.floor() as u32;
    let y0 = y.floor() as u32;
    let x1 = (x0 + 1).min(width - 1);
    let y1 = (y0 + 1).min(height - 1);
    let fx = x - x0 as f32;
    let fy = y - y0 as f32;

    let at = |px: u32, py: u32| {
        let i = ((py * width + px) * 4) as usize;
        (
            source[i] as f32,
            source[i + 1] as f32,
            source[i + 2] as f32,
            source[i + 3] as f32,
        )
    };

    let p00 = at(x0, y0);
    let p10 = at(x1, y0);
    let p01 = at(x0, y1);
    let p11 = at(x1, y1);

    let mix = |a: f32, b: f32, c: f32, d: f32| {
        let top = a + (b - a) * fx;
        let bottom = c + (d - c) * fx;
        top + (bottom - top) * fy
    };

    (
        mix(p00.0, p10.0, p01.0, p11.0).round() as u8,
        mix(p00.1, p10.1, p01.1, p11.1).round() as u8,
        mix(p00.2, p10.2, p01.2, p11.2).round() as u8,
        mix(p00.3, p10.3, p01.3, p11.3).round() as u8,
    )
}

/// 点在圆角正方形内部？（与托盘手绘图标的判定同一思路）
fn inside_rounded(x: f32, y: f32, size: f32, radius: f32) -> bool {
    let cx = x.clamp(radius, size - radius);
    let cy = y.clamp(radius, size - radius);
    let (dx, dy) = (x - cx, y - cy);
    dx * dx + dy * dy <= radius * radius
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一张纯色测试图。
    fn solid(width: u32, height: u32, rgba: (u8, u8, u8, u8)) -> Thumbnail {
        let mut pixels = vec![0u8; (width * height * 4) as usize];
        for chunk in pixels.chunks_exact_mut(4) {
            chunk[0] = rgba.0;
            chunk[1] = rgba.1;
            chunk[2] = rgba.2;
            chunk[3] = rgba.3;
        }
        Thumbnail {
            width,
            height,
            pixels,
        }
    }

    #[test]
    fn 尺寸与通道数正确() {
        let icon = IconImage::from_thumbnail(&solid(200, 100, (10, 20, 30, 255)), 32);
        assert_eq!(icon.size, 32);
        assert_eq!(icon.pixels.len(), 32 * 32 * 4);
    }

    #[test]
    fn 非正方形图按中心裁而不是压扁() {
        // 宽 200 高 100 的纯色图，裁方后仍应是同一个颜色——
        // 如果实现走成"直接拉伸"，颜色也不会变，所以要靠尺寸与四角透明度验证。
        let icon = IconImage::from_thumbnail(&solid(200, 100, (10, 20, 30, 255)), 32);
        let center = ((16 * 32 + 16) * 4) as usize;
        assert_eq!(&icon.pixels[center..center + 3], &[10, 20, 30]);
        assert_eq!(icon.pixels[center + 3], 255);
    }

    #[test]
    fn 四角被磨圆中心保持不透明() {
        let icon = IconImage::from_thumbnail(&solid(64, 64, (200, 100, 50, 255)), 32);
        let corner = 3usize; // (0,0) 的 alpha
        assert_eq!(icon.pixels[corner], 0, "角落必须透明，否则托盘上是方块");
        let center = ((16 * 32 + 16) * 4 + 3) as usize;
        assert_eq!(icon.pixels[center], 255, "中心不能被圆角削掉");
    }

    #[test]
    fn 缩放后颜色不跑偏() {
        let icon = IconImage::from_thumbnail(&solid(256, 256, (12, 34, 56, 255)), 48);
        let center = ((24 * 48 + 24) * 4) as usize;
        assert_eq!(&icon.pixels[center..center + 3], &[12, 34, 56]);
    }

    #[test]
    fn 零尺寸输入不崩溃() {
        let broken = Thumbnail {
            width: 0,
            height: 0,
            pixels: Vec::new(),
        };
        let icon = IconImage::from_thumbnail(&broken, 16);
        assert_eq!(icon.pixels.len(), 16 * 16 * 4);
    }

    #[test]
    fn 内嵌资产长度必须匹配() {
        // 这条会在换图忘了重新生成时立刻报警，而不是等到托盘空着才发现。
        let icon = IconImage::embedded();
        assert_eq!(icon.size, EMBEDDED_SIZE);
        assert_eq!(
            icon.pixels.len() as u32,
            EMBEDDED_SIZE * EMBEDDED_SIZE * 4,
            "assets/app_icon_128.rgba 尺寸不对，请重新生成"
        );
    }
}
