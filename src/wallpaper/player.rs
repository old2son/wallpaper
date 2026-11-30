//! 播放器抽象与 mpv 实现（阶段 2 实现）。
//!
//! 这里会定义一个 `Player` trait：
//!
//! ```text
//! load(&mut self, path: &Path) -> Result<()>
//! play(&mut self) -> Result<()>
//! pause(&mut self) -> Result<()>
//! set_volume(&mut self, vol: u8) -> Result<()>
//! set_muted(&mut self, muted: bool) -> Result<()>
//! stop(&mut self) -> Result<()>
//! ```
//!
//! 当前计划实现 `MpvProcessPlayer`（spawn mpv.exe + `--wid` + 命名管道 IPC）。
//! 之所以先用 trait 而不是直接写死：将来要换成 libmpv 内嵌渲染，只需新增一个
//! `LibMpvPlayer` 实现，`manager` 与 UI 完全不用改。
//!
//! 本文件在阶段 0 只占位，不写假实现。
