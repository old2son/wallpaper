//! 从界面发往宿主线程的播放命令。
//!
//! # 为什么命令要跨线程传递
//!
//! 播放器（`MpvProcessPlayer`）住在宿主线程：它握着 mpv 的子进程句柄和命名
//! 管道，而窗口消息是线程亲和的，所以所有播放器操作都只能在那个线程做。
//! 界面跑在主线程，只能"请求"，不能"直接调用"。
//!
//! ```text
//! 主线程（界面）                       宿主线程
//!   send(SetPaused(true))
//!        │  mpsc 队列
//!        ├────────────► notify_command(hwnd)  →  PostMessage(WM_APP_COMMAND)
//!        │                                          │
//!        │                                     wnd_proc 取出处理器
//!        │                                          │
//!        │                                     try_recv() 逐条应用
//!        │                                          └─► mpv IPC
//! ```
//!
//! 这里用的是"队列 + 消息提醒"而不是"把命令塞进消息参数"：
//! `PostMessage` 的 `wParam`/`lParam` 只能带两个整数，放不下带路径的命令，
//! 硬塞就得自己管理堆内存的生命周期。队列没有这个限制，消息只负责"叫一声"。

use std::path::PathBuf;

use super::model::WallpaperFit;

/// 一条播放命令。
///
/// 刻意做成"值语义 + 可 Clone"：界面发出去之后不依赖它的生命周期，
/// 队列里的命令即使宿主线程来不及处理也不会悬垂。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlayerCommand {
    /// 暂停 / 恢复。
    SetPaused(bool),
    /// 设置音量（0–100，超界会被夹住）。
    SetVolume(u8),
    /// 设置静音。
    SetMuted(bool),
    /// 换一个视频继续播（复用同一个窗口和 mpv 进程，不重建、不重挂）。
    Load(PathBuf),
    /// 改画面契合度。只是几个运行时属性，不重新 load。
    SetFit(WallpaperFit),
}

impl PlayerCommand {
    /// 给日志用的简短描述。
    ///
    /// 排查"点了暂停但没反应"这类问题时，日志里能看到命令到底有没有送达。
    pub fn label(&self) -> String {
        match self {
            Self::SetPaused(paused) => format!("暂停={paused}"),
            Self::SetVolume(volume) => format!("音量={volume}"),
            Self::SetMuted(muted) => format!("静音={muted}"),
            Self::Load(path) => format!("切换={}", path.display()),
            Self::SetFit(fit) => format!("铺法={}", fit.label()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 命令可以跨线程克隆传递() {
        // 命令要经 mpsc 发到宿主线程。这里用真实的线程验证 `Send`：
        // 编译期就要求它，但运行时跑一遍能同时确认克隆后内容一致。
        let command = PlayerCommand::Load(PathBuf::from(r"D:\v\a.mp4"));
        let copy = command.clone();
        let handle = std::thread::spawn(move || copy);

        assert_eq!(handle.join().expect("线程不应 panic"), command);
    }

    #[test]
    fn 日志描述里带得上关键信息() {
        // 切视频时如果日志只写"切换"，出问题根本不知道切到了哪个文件。
        let label = PlayerCommand::Load(PathBuf::from(r"D:\videos\clip.mp4")).label();
        assert!(label.contains("clip.mp4"), "实际是：{label}");

        assert_eq!(PlayerCommand::SetVolume(40).label(), "音量=40");
    }
}
