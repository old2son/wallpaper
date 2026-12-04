//! 桌面壁纸的系统接口：**只读回读与重绘**，不再负责"设置"。
//!
//! # 这里为什么只剩两个函数
//!
//! 静态图片以前是交给 `SystemParametersInfoW(SPI_SETDESKWALLPAPER)` 画的，
//! 代价是那条调用**同步到底**：Explorer 要解码、转码成 `TranscodedWallpaper`、
//! 写主题、重绘整块桌面、再广播 `WM_SETTINGCHANGE`，一次两秒左右。
//! 用户点一张图要盯着 loading 看完这段，才改成和 gif / 视频一样交给 mpv 渲染。
//!
//! 现在这里保留的两件事各有不可替代的理由：
//!
//! - [`current_wallpaper`]：停止动态壁纸后要把桌面还原成"用户原本那张"，
//!   得先知道它是哪一张；
//! - [`repaint_desktop`]：`WorkerW` 里腾出矩形后不会自己重画，24H2 上甚至
//!   会留下整块白底，必须让 Explorer 重新铺一次。
//!
//! # 曾经的三个坑（留着，因为还原路径还在用同一个 API）
//!
//! 1. **verbatim 路径不被接受**：`\\?\C:\...` 直接喂给这个 API 会失败。
//! 2. **路径长度上限 `MAX_PATH`（260）**：超长路径会被静默忽略。
//! 3. **`SPIF_UPDATEINIFILE` 不能省**：只带 `SPIF_SENDCHANGE` 时 Explorer
//!    收到广播**不会**重画（实测 build 26300），桌面会一直是白的。

use std::ffi::c_void;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::MAX_PATH;
use windows::Win32::UI::WindowsAndMessaging::{
    SystemParametersInfoW, SPIF_SENDCHANGE, SPIF_UPDATEINIFILE, SPI_GETDESKWALLPAPER,
    SPI_SETDESKWALLPAPER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
};

/// 回读系统当前壁纸。
///
/// 返回值可能是 `TranscodedWallpaper`（系统转码后的副本），
/// 也可能为空（纯色壁纸）。
pub fn current_wallpaper() -> Option<PathBuf> {
    let mut buffer = vec![0u16; MAX_PATH as usize + 1];

    // uiparam 传缓冲区长度（以 WCHAR 计），不是字节数。
    unsafe {
        SystemParametersInfoW(
            SPI_GETDESKWALLPAPER,
            buffer.len() as u32,
            Some(buffer.as_mut_ptr() as *mut c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .ok()?;

    let len = buffer.iter().position(|&unit| unit == 0)?;
    if len == 0 {
        return None;
    }
    Some(PathBuf::from(String::from_utf16_lossy(&buffer[..len])))
}

/// 强制 Explorer 重绘桌面背景，**不改动任何配置**。
///
/// 用途：动态壁纸窗口退出后，`WorkerW` 不会自己重画被腾出的矩形，桌面上可能
/// 留下残影；在 24H2 上更严重——`WorkerW` 是空的时候整块桌面会变成纯白，
/// 必须让 Explorer 重新铺一次壁纸才能恢复。
///
/// # 为什么必须带 `SPIF_UPDATEINIFILE`
///
/// 实测结论（build 26300）：只带 `SPIF_SENDCHANGE` 时，Explorer 收到广播后
/// **不会**重画桌面——桌面就一直是白的。把 `SPIF_UPDATEINIFILE` 一起带上才会
/// 真正重铺。这看起来像"会改写用户配置"，但这里写回的是**当前已经生效的
/// 同一个壁纸路径**，值是幂等的，不会有副作用；真正的配置改动仍然只发生在
/// 用户主动换图的时候。
///
/// 纯色壁纸（读不到路径）时返回 `false`——那种情况下没有可重放的图片。
pub fn repaint_desktop() -> bool {
    let Some(path) = current_wallpaper() else {
        log::warn!("读不到当前壁纸路径（可能是纯色壁纸），无法重放");
        return false;
    };
    let mut wide = to_wide(&path.to_string_lossy());

    // SAFETY: wide 是带结尾 NUL 的合法 UTF-16 缓冲，调用期间一直有效。
    let result = unsafe {
        SystemParametersInfoW(
            SPI_SETDESKWALLPAPER,
            0,
            Some(wide.as_mut_ptr() as *mut c_void),
            SPIF_UPDATEINIFILE | SPIF_SENDCHANGE,
        )
    };
    match result {
        Ok(()) => {
            log::info!("已重放系统壁纸请求（{}），桌面背景将重绘", path.display());
            true
        }
        Err(err) => {
            log::warn!("重放壁纸失败：{err}");
            false
        }
    }
}

/// 路径比较：Windows 文件系统大小写不敏感，配置里存的大小写可能与传入值不同。
///
/// 界面判断"这个文件是不是当前生效的那张"、管理器判断"记录是否还指向同一个文件"
/// 都用它，所以是公开的。
pub fn same_path(a: &Path, b: &Path) -> bool {
    a.to_string_lossy()
        .eq_ignore_ascii_case(&b.to_string_lossy())
}

/// 转成带结尾 NUL 的 UTF-16，供所有 `*W` 接口使用。
fn to_wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 路径比较忽略大小写() {
        assert!(same_path(
            Path::new(r"C:\Pics\A.PNG"),
            Path::new(r"c:\pics\a.png")
        ));
        assert!(!same_path(
            Path::new(r"C:\pics\a.png"),
            Path::new(r"C:\pics\b.png")
        ));
    }

    #[test]
    fn 转成宽字符串时带结尾零() {
        // 少了结尾 NUL，`*W` 接口会把缓冲区后面的脏数据当成路径的一部分。
        let wide = to_wide("abc");
        assert_eq!(wide.len(), 4);
        assert_eq!(wide[3], 0);
    }
}
