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
use std::time::Duration;

use super::model::WallpaperFit;
use super::slideshow::Transition;

/// 一次过渡：演什么效果、演多久。
///
/// 拆成结构体而不是两个 `Option`，是为了让"有效果但没有时长"这种状态根本
/// 构造不出来——时长单独给的话，调用方总有机会只填一个。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fade {
    /// 效果。`Transition::None` 不该出现在这里，调用方用 `Option<Fade>` 表达"不演"。
    pub effect: Transition,
    /// 整段时长。
    pub duration: Duration,
}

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
    /// 换一张壁纸（复用同一个窗口，不重建、不重挂）。
    ///
    /// `fade` 有值就演一段过渡，`None` 直接换。图片在壁纸层内自绘混合；
    /// 视频目标会先定格成截图再演（像素在 mpv 里，拿不到就只能定格）。
    Load {
        /// 目标文件（图片走自绘渲染器，视频/动图走 mpv）。
        path: PathBuf,
        /// 过渡效果与时长；`None` = 直接切换。
        fade: Option<Fade>,
    },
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
            Self::Load { path, fade } => match fade {
                Some(fade) => format!(
                    "切换={}（{} {}ms）",
                    path.display(),
                    fade.effect.label(),
                    fade.duration.as_millis()
                ),
                None => format!("切换={}", path.display()),
            },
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
        let command = PlayerCommand::Load {
            path: PathBuf::from(r"D:\v\a.mp4"),
            fade: Some(Fade {
                effect: Transition::Fade,
                duration: Duration::from_millis(500),
            }),
        };
        let copy = command.clone();
        let handle = std::thread::spawn(move || copy);

        assert_eq!(handle.join().expect("线程不应 panic"), command);
    }

    #[test]
    fn 日志描述里带得上关键信息() {
        // 切视频时如果日志只写"切换"，出问题根本不知道切到了哪个文件。
        let label = PlayerCommand::Load {
            path: PathBuf::from(r"D:\videos\clip.mp4"),
            fade: Some(Fade {
                effect: Transition::Slide,
                duration: Duration::from_millis(500),
            }),
        }
        .label();
        assert!(label.contains("clip.mp4"), "实际是：{label}");
        assert!(label.contains("500ms"), "溶解时长要能一眼看出来：{label}");

        assert_eq!(PlayerCommand::SetVolume(40).label(), "音量=40");
    }
}
