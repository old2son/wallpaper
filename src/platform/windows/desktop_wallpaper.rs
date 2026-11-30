//! 静态壁纸：把一张图片设成当前用户的桌面壁纸。
//!
//! # 为什么用 `SystemParametersInfoW(SPI_SETDESKWALLPAPER)`
//!
//! - 它是 Win95 时代就有的老接口，Win10/11 全部版本都可用，
//!   **不涉及** 24H2 那套 Progman / WorkerW 桌面层级改动；
//! - 壁纸由 Explorer 自己负责绘制，我们不建窗口、不碰桌面图标，
//!   所以"图标可点可拖、其它应用能覆盖"这些是系统保证的，不用自己实现；
//! - 配套的 `SPI_GETDESKWALLPAPER` 可以**回读校验**，
//!   不必"调用返回成功就假定已生效"。
//!
//! # 三个真实的坑
//!
//! 1. **verbatim 路径不被接受**：`fs::canonicalize` 在 Windows 上返回 `\\?\C:\...`，
//!    直接喂给这个 API 会失败。所以下发前要剥掉 `\\?\` 前缀。
//! 2. **路径长度上限 `MAX_PATH`（260）**：超长路径会被静默忽略，
//!    所以提前拦截，给出"把图片放到更浅的目录"这种能照做的提示。
//! 3. **换图不等于换铺法**：这个 API 只换图，怎么铺由注册表里的
//!    `WallpaperStyle` / `TileWallpaper` 决定，必须自己写。

use std::ffi::c_void;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{ERROR_SUCCESS, MAX_PATH};
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ,
};
use windows::Win32::UI::WindowsAndMessaging::{
    SystemParametersInfoW, SPIF_SENDCHANGE, SPIF_UPDATEINIFILE, SPI_GETDESKWALLPAPER,
    SPI_SETDESKWALLPAPER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
};

use crate::wallpaper::model::{ApplyReport, WallpaperFit};

/// 把图片设为桌面壁纸。
///
/// 顺序不能反：先写契合度，再设置壁纸。反过来的话新契合度要等下一次
/// `SPI_SETDESKWALLPAPER` 才生效，用户会看到"点了没变化"。
pub fn set_image_wallpaper(path: &Path, fit: WallpaperFit) -> Result<ApplyReport> {
    let path = normalize(path)?;

    apply_fit(fit).context("写入壁纸契合度失败")?;
    set_system_wallpaper(&path)?;

    // 回读校验。API 返回 TRUE 只代表"请求被接受"，
    // 图片编码不被支持、文件被独占打开等情况下 Explorer 会保持原壁纸不动。
    let actual = current_wallpaper();
    let verified = actual
        .as_deref()
        .map(|current| same_path(current, &path))
        .unwrap_or(false);

    if verified {
        log::info!("桌面壁纸已更新：{}", path.display());
    } else {
        log::warn!(
            "壁纸回读不一致，可能未真正生效：期望 {}，实际 {:?}",
            path.display(),
            actual
        );
    }

    Ok(ApplyReport {
        path,
        verified,
        actual,
    })
}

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

/// 校验并规范化路径。
fn normalize(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() {
        bail!("壁纸路径必须是绝对路径：{}", path.display());
    }

    // 剥掉 `\\?\` 之后再判断文件是否存在，避免两套路径写法混着用。
    let path = strip_verbatim(path);

    if !path.is_file() {
        bail!("壁纸文件不存在或不是文件：{}", path.display());
    }

    let units = path.to_string_lossy().encode_utf16().count();
    if units >= MAX_PATH as usize {
        bail!(
            "图片路径过长（{units} 个字符，上限 {}），系统会忽略。请把图片移到更浅的目录再试",
            MAX_PATH - 1
        );
    }

    Ok(path)
}

/// 调系统接口换图。
fn set_system_wallpaper(path: &Path) -> Result<()> {
    let mut wide = to_wide(&path.to_string_lossy());

    // 这里必须同时带 UPDATEINIFILE 和 SENDCHANGE：
    // 前者把设置写进用户配置，后者广播 WM_SETTINGCHANGE 让 Explorer 立刻重绘。
    // 少了 SENDCHANGE 会出现"配置改了但桌面没变，注销重登才生效"。
    unsafe {
        SystemParametersInfoW(
            SPI_SETDESKWALLPAPER,
            0,
            Some(wide.as_mut_ptr() as *mut c_void),
            SPIF_UPDATEINIFILE | SPIF_SENDCHANGE,
        )
    }
    .context("系统拒绝设置桌面壁纸")?;

    Ok(())
}

/// 写注册表里的契合度。
fn apply_fit(fit: WallpaperFit) -> Result<()> {
    let (style, tile) = registry_values(fit);
    let sub_key = to_wide(r"Control Panel\Desktop");

    let mut key = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(sub_key.as_ptr()),
            Some(0),
            KEY_SET_VALUE,
            &mut key,
        )
    };
    if status != ERROR_SUCCESS {
        bail!(
            "打开注册表 HKCU\\Control Panel\\Desktop 失败（错误码 {}）",
            status.0
        );
    }

    // 句柄交给 RAII 守卫，中途出错返回也不会泄漏。
    let _guard = KeyGuard(key);
    write_reg_string(key, "WallpaperStyle", style)?;
    write_reg_string(key, "TileWallpaper", tile)?;
    Ok(())
}

/// 契合度 → 注册表两个值的映射。
///
/// 这套取值与「设置 - 个性化 - 背景 - 选择契合度」写进去的完全一致，
/// 所以用户改完这里，系统设置界面里的选项也会跟着变。
fn registry_values(fit: WallpaperFit) -> (&'static str, &'static str) {
    match fit {
        WallpaperFit::Fill => ("10", "0"),
        WallpaperFit::Fit => ("6", "0"),
        WallpaperFit::Stretch => ("2", "0"),
        WallpaperFit::Center => ("0", "0"),
        WallpaperFit::Tile => ("0", "1"),
    }
}

/// 写一个 `REG_SZ` 字符串值。
fn write_reg_string(key: HKEY, name: &str, value: &str) -> Result<()> {
    let name = to_wide(name);

    // REG_SZ 的数据必须自带结尾的 NUL（`to_wide` 已包含），否则读出来会粘上脏字符。
    let data: Vec<u8> = to_wide(value)
        .iter()
        .flat_map(|unit| unit.to_ne_bytes())
        .collect();

    let status =
        unsafe { RegSetValueExW(key, PCWSTR(name.as_ptr()), Some(0), REG_SZ, Some(&data)) };
    if status != ERROR_SUCCESS {
        bail!("写入注册表值 {value} 失败（错误码 {}）", status.0);
    }
    Ok(())
}

/// 注册表句柄的 RAII 守卫：离开作用域自动关闭。
struct KeyGuard(HKEY);

impl Drop for KeyGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

/// 把 `\\?\C:\a\b` 还原成 `C:\a\b`；`\\?\UNC\srv\sh` 还原成 `\\srv\sh`。
fn strip_verbatim(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    let Some(rest) = text.strip_prefix(r"\\?\") else {
        return path.to_path_buf();
    };

    match rest.strip_prefix("UNC\\") {
        Some(unc) => PathBuf::from(format!(r"\\{unc}")),
        None => PathBuf::from(rest),
    }
}

/// 路径比较：Windows 文件系统大小写不敏感，回读值的大小写可能与传入值不同。
///
/// 公开给 manager 用于启动时判断"系统壁纸是否已经是上次设置的那张"。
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
    fn 剥掉逐字前缀() {
        assert_eq!(
            strip_verbatim(Path::new(r"\\?\C:\pics\a.png")),
            PathBuf::from(r"C:\pics\a.png")
        );
        assert_eq!(
            strip_verbatim(Path::new(r"\\?\UNC\server\share\a.png")),
            PathBuf::from(r"\\server\share\a.png")
        );
        // 普通路径原样返回。
        assert_eq!(
            strip_verbatim(Path::new(r"D:\pics\a.png")),
            PathBuf::from(r"D:\pics\a.png")
        );
    }

    #[test]
    fn 相对路径直接拒绝() {
        let err = normalize(Path::new(r"pics\a.png")).expect_err("相对路径必须报错");
        assert!(err.to_string().contains("绝对路径"));
    }

    #[test]
    fn 契合度映射与系统设置一致() {
        assert_eq!(registry_values(WallpaperFit::Fill), ("10", "0"));
        assert_eq!(registry_values(WallpaperFit::Fit), ("6", "0"));
        assert_eq!(registry_values(WallpaperFit::Stretch), ("2", "0"));
        assert_eq!(registry_values(WallpaperFit::Center), ("0", "0"));
        assert_eq!(registry_values(WallpaperFit::Tile), ("0", "1"));
    }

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
}
