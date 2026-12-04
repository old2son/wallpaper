//! 列表缩略图缓存。
//!
//! 中栏一屏可能有几十个文件，每个缩略图都要走一次 Shell 的
//! `IShellItemImageFactory::GetImage`——对视频还得解首帧。这在 UI 线程里
//! 同步做，滚动就会一格一格地卡。
//!
//! 所以这里维护一个「按需加载 + 有限缓存」的小池子：
//!
//! - 只有界面**真正要画**的格子才会调用 [`ThumbCache::request`]，
//!   滚动到哪儿就加载到哪儿，不会因为文件夹里有 2000 个文件就去解 2000 张图；
//! - 两个后台线程消费请求，加载结果回传给 UI 线程再上传成纹理
//!   （纹理必须在有 [`egui::Context`] 的线程创建，不能在工作线程做）；
//! - 缓存有上限，按最近使用时间淘汰。不设上限的话，浏览一个大目录
//!   能把几百兆纹理留在显存里。
//!
//! # 为什么工作线程是两个而不是线程池
//!
//! 缩略图是"一次几十毫秒"的细碎任务，池子带来的调度收益抵不过复杂度；
//! 两个线程已经足够让滚动时下一屏和再下一屏同时预热。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};

use eframe::egui;

use crate::platform::windows::thumbnail::{self, Thumbnail};

/// 缓存里最多留多少张缩略图。
///
/// 192px 见方的 RGBA 一张约 150KB，加上纹理对齐，200 张大约 30–40MB。
/// 这个量级既能让来回滚动不重新解码，又不会把显存吃满。
const CACHE_LIMIT: usize = 200;

/// 列表格子里缩略图的最长边（像素）。
///
/// 格子在界面上大约 120pt 宽，200% DPI 下是 240px；取 192 是折中——
/// 再大对"看个大概"没有帮助，只是多占内存。
const THUMB_EDGE: u32 = 192;

/// 一张缩略图的加载状态。
pub enum ThumbState {
    /// 已入队，结果还没回来。
    Loading,
    /// 可用。
    Ready(egui::TextureHandle),
    /// 取不到（格式没有提供者、文件损坏……），带上原因。
    Failed(String),
}

struct Entry {
    state: ThumbState,
    /// 最近一次被画到的帧序号，用来做 LRU 淘汰。
    used: u64,
}

/// 缩略图缓存。
pub struct ThumbCache {
    entries: HashMap<PathBuf, Entry>,
    /// 已经派给工作线程、结果还没回来的路径（防止同一个文件重复入队）。
    queued: HashSet<PathBuf>,
    /// 每个工作线程一个通道，轮流派活。
    workers: Vec<Sender<PathBuf>>,
    next_worker: usize,
    results: Receiver<(PathBuf, Result<Thumbnail, String>)>,
    /// 自增的帧计数，只在 `state()` 里 +1。
    clock: u64,
}

impl ThumbCache {
    /// 建缓存并启动工作线程。
    pub fn new(ctx: &egui::Context, workers: usize) -> Self {
        let (result_tx, results) = mpsc::channel();
        let workers = workers.max(1);
        let mut senders = Vec::with_capacity(workers);

        for index in 0..workers {
            let (job_tx, job_rx) = mpsc::channel::<PathBuf>();
            let result_tx = result_tx.clone();
            // 工作线程只做"取图 + 回传"，纹理上传留给 UI 线程。
            let ctx = ctx.clone();
            std::thread::Builder::new()
                .name(format!("thumb-worker-{index}"))
                .spawn(move || {
                    while let Ok(path) = job_rx.recv() {
                        let result =
                            thumbnail::load(&path, THUMB_EDGE).map_err(|err| format!("{err:#}"));
                        if result_tx.send((path, result)).is_err() {
                            // UI 已经销毁，没人要结果了。
                            break;
                        }
                        // 结果到了要主动叫醒界面，否则鼠标不动时新图不会出现。
                        ctx.request_repaint();
                    }
                })
                .ok();
            senders.push(job_tx);
        }

        Self {
            entries: HashMap::new(),
            queued: HashSet::new(),
            workers: senders,
            next_worker: 0,
            results,
            clock: 0,
        }
    }

    /// 请求一张缩略图。已缓存或已在队列里时什么也不做。
    ///
    /// 由界面在**真正要画**的时候调用——这是"只加载可见区域"的关键，
    /// 不要在一开始就把整个文件列表都请求一遍。
    pub fn request(&mut self, path: &Path) {
        if self.entries.contains_key(path) || self.queued.contains(path) {
            return;
        }
        let worker = &self.workers[self.next_worker % self.workers.len()];
        self.next_worker = self.next_worker.wrapping_add(1);
        if worker.send(path.to_path_buf()).is_ok() {
            self.queued.insert(path.to_path_buf());
        }
    }

    /// 取一张图的状态，同时刷新它的"最近使用"时间。
    ///
    /// 没有状态时返回 `None`（调用方此时应该 `request` 一次并画占位）。
    pub fn state(&mut self, path: &Path) -> Option<&ThumbState> {
        self.clock += 1;
        let clock = self.clock;
        let entry = self.entries.get_mut(path)?;
        entry.used = clock;
        Some(&entry.state)
    }

    /// 收工作线程的结果。每帧调用一次。
    pub fn pump(&mut self, ctx: &egui::Context) {
        loop {
            match self.results.try_recv() {
                Ok((path, result)) => {
                    self.queued.remove(&path);
                    let state = match result {
                        Ok(thumb) => {
                            // 纹理名带上路径：egui 按名字区分纹理，
                            // 同名会被当成同一张图，换文件时就串了。
                            let name = format!("thumb:{}", path.display());
                            let image = egui::ColorImage::from_rgba_unmultiplied(
                                [thumb.width as usize, thumb.height as usize],
                                &thumb.pixels,
                            );
                            ThumbState::Ready(ctx.load_texture(
                                name,
                                image,
                                egui::TextureOptions::LINEAR,
                            ))
                        }
                        Err(message) => {
                            // 记一条日志：界面上只会显示"图片/视频"占位，
                            // 真正的原因（没有缩略图提供者 / 文件损坏 / COM 失败）
                            // 必须能在日志里查，否则这类问题只能靠猜。
                            log::debug!("缩略图取不到：{} —— {message}", path.display());
                            ThumbState::Failed(message)
                        }
                    };
                    self.entries.insert(
                        path,
                        Entry {
                            state,
                            used: self.clock,
                        },
                    );
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
        self.trim();
    }

    /// 清掉最久没被画到的那些，保持缓存不无限增长。
    fn trim(&mut self) {
        if self.entries.len() <= CACHE_LIMIT {
            return;
        }
        let mut by_age: Vec<(u64, PathBuf)> = self
            .entries
            .iter()
            .map(|(path, entry)| (entry.used, path.clone()))
            .collect();
        by_age.sort_by_key(|(used, _)| *used);

        let remove_count = self.entries.len() - CACHE_LIMIT;
        for (_, path) in by_age.into_iter().take(remove_count) {
            self.entries.remove(&path);
        }
    }

    /// 当前缓存了多少张（含加载失败的占位）。
    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 只有纯逻辑能被单测：纹理和线程都要真的 egui 上下文，
    /// 那部分靠真机自检（`cargo run -- thumbnail-check`）覆盖。
    #[test]
    fn 淘汰只保留上限内的条目() {
        let (_, results) = mpsc::channel();
        let mut cache = ThumbCache {
            entries: HashMap::new(),
            queued: HashSet::new(),
            workers: Vec::new(),
            next_worker: 0,
            results,
            clock: 0,
        };

        // 造 300 条，前 100 条的"最近使用"最旧。
        for index in 0..300u32 {
            let path = PathBuf::from(format!("D:/pics/{index}.png"));
            let texture_stub = ThumbState::Failed("stub".to_string());
            cache.entries.insert(
                path,
                Entry {
                    state: texture_stub,
                    used: index as u64,
                },
            );
        }

        cache.trim();
        assert_eq!(cache.len(), CACHE_LIMIT, "必须削到上限");
        assert!(
            !cache.entries.contains_key(Path::new("D:/pics/0.png")),
            "最久没用的那张应该被淘汰"
        );
        assert!(
            cache.entries.contains_key(Path::new("D:/pics/299.png")),
            "最新的那张要留着"
        );
    }
}
