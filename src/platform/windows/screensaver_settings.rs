//! 把本程序装成系统屏保——**只写「用哪个 `.scr」和「启用」两项**。
//!
//! 「空闲多久启动」「恢复时是否登录」不再由这里写：那是系统自己的设置，
//! 用户在 Windows 的屏保对话框里改就行。这里读回来只是为了显示现状，
//! 以及在等待时间为 0 时提醒"装了也不会出来"。
//!
//! # 为什么是注册表而不是纯 API
//!
//! 开关有 `SystemParametersInfo(SPI_SETSCREENSAVEACTIVE)` 可用，但**「用哪个
//! 屏保」没有任何 API**——控制面板那个经典对话框自己也是直接写
//! `HKCU\Control Panel\Desktop`。而且 SPI 有个已知脾气：**没有选中任何屏保时
//! 调用会静默无效**——注册表值改了，屏保却不会启动。
//!
//! 所以顺序固定为：**先写注册表（权威）→ 再调 SPI（让当前会话立刻生效）
//! → 最后广播 `WM_SETTINGCHANGE`**。广播不能用 `SendMessage`：桌面进程里有
//! 卡住不处理消息的窗口，`SendMessage` 会连累自己一起挂住。
//!
//! # 组策略会静默碾压一切
//!
//! `HKCU\Software\Policies\...` 和 `HKLM\SOFTWARE\Policies\...` 下的同名值
//! 优先级高于用户设置，而且**写 HKCU 不会报错、只是不生效**。所以读的时候
//! 要把策略一起读进来，被接管的字段在界面上置灰并说明原因，否则用户会以为
//! 程序坏了。

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{ERROR_SUCCESS, LPARAM, WPARAM};
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE, REG_DWORD, REG_SZ,
    REG_VALUE_TYPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    SendMessageTimeoutW, SystemParametersInfoW, HWND_BROADCAST, SMTO_ABORTIFHUNG, SPIF_SENDCHANGE,
    SPIF_UPDATEINIFILE, SPI_SETSCREENSAVEACTIVE, WM_SETTINGCHANGE,
};

/// 屏保设置的权威位置（当前用户）。
const DESKTOP_KEY: &str = r"Control Panel\Desktop";
/// 组策略位置。HKCU 是「用户策略」，HKLM 是「计算机策略」，后者优先级更高。
const POLICY_KEY: &str = r"Software\Policies\Microsoft\Windows\Control Panel\Desktop";

const VALUE_PROGRAM: &str = "SCRNSAVE.EXE";
const VALUE_TIMEOUT: &str = "ScreenSaveTimeOut";
const VALUE_ACTIVE: &str = "ScreenSaveActive";
const VALUE_SECURE: &str = "ScreenSaverIsSecure";

/// 系统允许的最短等待时间。低于一分钟的话，用户还没离开就已经触发。
pub const MIN_TIMEOUT_SECS: u32 = 60;
/// 上限 24 小时：再长就等于关闭了，没必要允许写一个更离谱的值。
pub const MAX_TIMEOUT_SECS: u32 = 24 * 60 * 60;
/// 读不到 `ScreenSaveTimeOut` 时的兜底显示值——和 Windows 的出厂值一致。
pub const DEFAULT_TIMEOUT_SECS: u32 = 10 * 60;

/// 屏保当前的系统设置。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// `SCRNSAVE.EXE`。`None` = 系统上没选任何屏保。
    pub program: Option<PathBuf>,
    /// `ScreenSaveTimeOut`，单位秒。
    pub timeout_secs: u32,
    /// `ScreenSaveActive`。
    pub active: bool,
    /// `ScreenSaverIsSecure`：恢复时是否要求登录。
    pub secure: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            program: None,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            active: false,
            secure: false,
        }
    }
}

/// 被组策略接管的字段。真值来自策略，我们改不动。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Locked {
    pub program: bool,
    pub timeout: bool,
    pub active: bool,
    pub secure: bool,
}

impl Locked {
    /// 有没有任何一个字段被锁住（界面上要不要显示那条提示）。
    pub fn any(self) -> bool {
        self.program || self.timeout || self.active || self.secure
    }
}

/// 一次读取的结果：既给当前值，也告诉调用方哪些值其实不由我们说了算。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub settings: Settings,
    pub locked: Locked,
}

/// 策略值（内部用）。每项 `Some` 表示"被强制成这个值"。
#[derive(Clone, Debug, Default)]
struct Policy {
    program: Option<PathBuf>,
    timeout: Option<u32>,
    active: Option<bool>,
    secure: Option<bool>,
}

// ---- 对外接口 -------------------------------------------------------- //

/// 读当前用户的屏保设置，叠加策略后返回**真正生效**的值。
pub fn read() -> Result<Snapshot> {
    let program = read_value(HKEY_CURRENT_USER, DESKTOP_KEY, VALUE_PROGRAM)
        .map(|raw| PathBuf::from(raw.trim()))
        .filter(|path| !path.as_os_str().is_empty());

    let user = Settings {
        program,
        timeout_secs: read_value(HKEY_CURRENT_USER, DESKTOP_KEY, VALUE_TIMEOUT)
            .as_deref()
            .and_then(parse_u32)
            // 这里**不做范围修正**：注册表里的 0 是有含义的（从不自动启动），
            // 夹成 1 分钟会让界面显示一个用户从没设过的值。
            .unwrap_or(DEFAULT_TIMEOUT_SECS),
        active: read_value(HKEY_CURRENT_USER, DESKTOP_KEY, VALUE_ACTIVE)
            .as_deref()
            .map(parse_bool)
            .unwrap_or(false),
        secure: read_value(HKEY_CURRENT_USER, DESKTOP_KEY, VALUE_SECURE)
            .as_deref()
            .map(parse_bool)
            .unwrap_or(false),
    };

    let policy = read_policy();
    let (settings, locked) = effective(&user, &policy);
    Ok(Snapshot { settings, locked })
}

/// 把自己装成系统屏保：exe 旁边补一个 `.scr`，把它设成当前屏保并启用。
///
/// **不动等待时间和「恢复时是否登录」**：那两项归 Windows 自带的屏保对话框管，
/// 我们每次覆盖只会把用户自己调过的值冲掉。装完之后系统按原有的空闲时间拉起。
///
/// 返回值刻意是**回读**而不是"我想要的值"：被策略拦下之后，界面应该显示真实
/// 状态，而不是让用户以为自己装成功了。
pub fn install() -> Result<Snapshot> {
    let current = read()?;
    if current.locked.program {
        // 写了也不生效，而且不会报错——不如直接说清楚。
        bail!(
            "屏保程序由组策略指定，不能再改成 {}",
            program_path()?.display()
        );
    }

    let program = program_path()?;
    let path = program.display().to_string();
    write_value(VALUE_PROGRAM, &path).with_context(|| format!("把屏保程序写成 {path} 失败"))?;
    if !current.locked.active {
        write_value(VALUE_ACTIVE, "1")?;
    }

    // 先广播让读注册表的组件（桌面、电源策略）重读，再由 SPI 让当前会话的
    // 屏保开关立刻生效。
    notify_change();
    let snapshot = read()?;
    push_now(&snapshot.settings);
    Ok(snapshot)
}

/// 打开 Windows 自带的屏保设置对话框。
///
/// 等待时间、恢复时是否登录都在那个对话框里改——我们只负责把用户送过去，
/// 不在自己的界面里重新实现一份（两份设置迟早会分叉）。
pub fn open_system_dialog() -> Result<()> {
    std::process::Command::new("control.exe")
        .arg("desk.cpl,,@screensaver")
        .spawn()
        .context("打不开 Windows 屏保设置")?;
    Ok(())
}

/// 从系统移除：清掉 `SCRNSAVE.EXE` 并关掉屏保开关。
///
/// 等待时间保留原值——用户重新装回来时不必再调一次。
pub fn uninstall() -> Result<Snapshot> {
    let locked = read()?.locked;
    if !locked.program {
        remove_value(VALUE_PROGRAM)?;
    }
    if !locked.active {
        write_value(VALUE_ACTIVE, "0")?;
    }
    notify_change();
    read()
}

/// 当前可执行文件对应的 `.scr` 路径，不存在就复制一份。
///
/// `.scr` 必须和 `mpv.exe` 同目录（[`super::super::wallpaper::player::locate_mpv`]
/// 先看 exe 同级目录），所以复制到 exe 旁边是最不容易出错的做法。
/// 已经是 `.scr` 在跑（系统直接拉起屏保）就不再复制，避免自己覆盖自己。
pub fn program_path() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("取不到当前程序路径")?;
    if exe
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("scr"))
    {
        return Ok(exe);
    }

    let scr = exe.with_extension("scr");
    // 目标已经和源一样新就不重复写 16MB：每次点「安装」都拷一遍太浪费。
    let fresh = match (fs::metadata(&exe), fs::metadata(&scr)) {
        (Ok(source), Ok(target)) => {
            target.len() == source.len() && target.modified().ok() >= source.modified().ok()
        }
        _ => false,
    };
    if !fresh {
        fs::copy(&exe, &scr).with_context(|| format!("复制屏保文件失败：{}", scr.display()))?;
    }
    Ok(scr)
}

/// 秒级超时换算成界面用的分钟（向上取整：61 秒显示 2 分钟，不能显示 1）。
///
/// 0 原样返回 0：注册表里 0 表示"从不自动启动"，不是"立即启动"。
pub fn minutes_of(secs: u32) -> u32 {
    if secs == 0 {
        0
    } else {
        clamp_secs(secs).div_ceil(60)
    }
}

// ---- 纯逻辑（可单测） ------------------------------------------------- //

fn clamp_secs(secs: u32) -> u32 {
    secs.clamp(MIN_TIMEOUT_SECS, MAX_TIMEOUT_SECS)
}

fn parse_u32(raw: &str) -> Option<u32> {
    raw.trim().parse().ok()
}

fn parse_bool(raw: &str) -> bool {
    matches!(raw.trim(), "1" | "true" | "TRUE" | "True")
}

/// 策略值叠加到用户值上，并标出哪些字段不再由用户决定。
fn effective(user: &Settings, policy: &Policy) -> (Settings, Locked) {
    let mut settings = user.clone();

    let mut locked = Locked::default();
    if let Some(program) = &policy.program {
        settings.program = Some(program.clone());
        locked.program = true;
    }
    if let Some(secs) = policy.timeout {
        settings.timeout_secs = clamp_secs(secs);
        locked.timeout = true;
    }
    if let Some(active) = policy.active {
        settings.active = active;
        locked.active = true;
    }
    if let Some(secure) = policy.secure {
        settings.secure = secure;
        locked.secure = true;
    }
    (settings, locked)
}

/// 读策略：先用户策略、再计算机策略，后者覆盖前者。
fn read_policy() -> Policy {
    let pick = |name: &str| {
        read_value(HKEY_CURRENT_USER, POLICY_KEY, name)
            .or_else(|| read_value(HKEY_LOCAL_MACHINE, POLICY_KEY, name))
    };

    Policy {
        program: pick(VALUE_PROGRAM)
            .map(|raw| PathBuf::from(raw.trim()))
            .filter(|path| !path.as_os_str().is_empty()),
        timeout: pick(VALUE_TIMEOUT).as_deref().and_then(parse_u32),
        active: pick(VALUE_ACTIVE).as_deref().map(parse_bool),
        secure: pick(VALUE_SECURE).as_deref().map(parse_bool),
    }
}

// ---- 注册表 ---------------------------------------------------------- //

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 打开子键。读模式打不开（键不存在是常态：策略键在干净机器上就没有）
/// 返回 `None`，不当成错误。
fn open_key(root: HKEY, sub: &str, write: bool) -> Option<HKEY> {
    let name = wide(sub);
    let access = if write {
        KEY_READ | KEY_SET_VALUE
    } else {
        KEY_READ
    };
    let mut key = HKEY::default();
    let status = unsafe { RegOpenKeyExW(root, PCWSTR(name.as_ptr()), None, access, &mut key) };
    (status == ERROR_SUCCESS).then_some(key)
}

/// 读一个值并转成字符串：`REG_SZ` 直接取，`REG_DWORD` 转十进制。
///
/// 两种都要认：控制面板写的是字符串，但有些部署脚本用 `reg add /t REG_DWORD`，
/// 只认一种就会把用户设好的时间读成"没设过"。
fn read_value(root: HKEY, sub: &str, name: &str) -> Option<String> {
    let key = open_key(root, sub, false)?;
    let value_name = wide(name);
    let mut kind = REG_VALUE_TYPE::default();
    let mut size = 0u32;

    let status = unsafe {
        RegQueryValueExW(
            key,
            PCWSTR(value_name.as_ptr()),
            None,
            Some(&mut kind),
            None,
            Some(&mut size),
        )
    };
    if status != ERROR_SUCCESS || size == 0 {
        unsafe {
            let _ = RegCloseKey(key);
        }
        return None;
    }

    let mut buffer = vec![0u8; size as usize];
    let status = unsafe {
        RegQueryValueExW(
            key,
            PCWSTR(value_name.as_ptr()),
            None,
            Some(&mut kind),
            Some(buffer.as_mut_ptr()),
            Some(&mut size),
        )
    };
    unsafe {
        let _ = RegCloseKey(key);
    }
    if status != ERROR_SUCCESS {
        return None;
    }
    buffer.truncate(size as usize);
    decode(kind, &buffer)
}

fn decode(kind: REG_VALUE_TYPE, bytes: &[u8]) -> Option<String> {
    if kind == REG_SZ {
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .take_while(|unit| *unit != 0)
            .collect();
        return Some(String::from_utf16_lossy(&units));
    }
    if kind == REG_DWORD {
        let raw = u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?);
        return Some(raw.to_string());
    }
    None
}

/// 写字符串值。统一写 `REG_SZ`：这是控制面板用的类型，SPI 也只认它。
fn write_value(name: &str, value: &str) -> Result<()> {
    let key = open_key(HKEY_CURRENT_USER, DESKTOP_KEY, true)
        .context(r"打不开 HKCU\Control Panel\Desktop")?;
    let value_name = wide(name);
    // REG_SZ 必须带结尾的 NUL，长度按字节算。
    let mut bytes = Vec::with_capacity(value.len() * 2 + 2);
    for unit in wide(value) {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    let status =
        unsafe { RegSetValueExW(key, PCWSTR(value_name.as_ptr()), None, REG_SZ, Some(&bytes)) };
    unsafe {
        let _ = RegCloseKey(key);
    }
    if status != ERROR_SUCCESS {
        bail!("写注册表 {name} 失败（错误码 {}）", status.0);
    }
    Ok(())
}

/// 删值。值本来就不存在不算错误（ERROR_FILE_NOT_FOUND）。
fn remove_value(name: &str) -> Result<()> {
    let Some(key) = open_key(HKEY_CURRENT_USER, DESKTOP_KEY, true) else {
        bail!(r"打不开 HKCU\Control Panel\Desktop");
    };
    let value_name = wide(name);
    let status = unsafe { RegDeleteValueW(key, PCWSTR(value_name.as_ptr())) };
    unsafe {
        let _ = RegCloseKey(key);
    }
    // 2 = ERROR_FILE_NOT_FOUND：本来就没有这个值，目的已经达到。
    if status != ERROR_SUCCESS && status.0 != 2 {
        bail!("删除注册表 {name} 失败（错误码 {}）", status.0);
    }
    Ok(())
}

// ---- 让改动生效 ------------------------------------------------------ //

/// 告诉所有顶层窗口「桌面这组参数变了」。
///
/// 必须用 `SendMessageTimeout`：`HWND_BROADCAST` 会串行发给所有窗口，
/// 只要有一个不处理消息的窗口（explorer 出问题时常见），`SendMessage` 就挂死。
fn notify_change() {
    let label = wide("Desktop");
    unsafe {
        let _ = SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            WPARAM(0),
            LPARAM(label.as_ptr() as isize),
            SMTO_ABORTIFHUNG,
            1000,
            None,
        );
    }
}

/// 让当前会话立刻用上新值。失败也无所谓：注册表已经是权威副本，
/// 下一次登录/系统重读时会生效，这里只是不让用户等那么久。
///
/// 只推「启用」一项：等待时间归用户和系统对话框管，我们不去覆盖。
fn push_now(settings: &Settings) {
    let flags = SPIF_UPDATEINIFILE | SPIF_SENDCHANGE;
    unsafe {
        let _ = SystemParametersInfoW(
            SPI_SETSCREENSAVEACTIVE,
            u32::from(settings.active),
            None,
            flags,
        );
    }
}

/// 这个路径是不是一个存在的屏保文件（界面上判断"装没装"用）。
pub fn is_installed(program: &Path) -> bool {
    program.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 超时被夹在系统允许的范围里() {
        assert_eq!(clamp_secs(0), MIN_TIMEOUT_SECS);
        assert_eq!(clamp_secs(30), MIN_TIMEOUT_SECS);
        assert_eq!(clamp_secs(600), 600);
        assert_eq!(clamp_secs(u32::MAX), MAX_TIMEOUT_SECS);
    }

    #[test]
    fn 秒换算成分钟不会少报一档() {
        assert_eq!(minutes_of(600), 10);
        // 61 秒要显示 2 分钟：显示 1 会让用户以为设的是 60 秒。
        assert_eq!(minutes_of(61), 2);
        assert_eq!(minutes_of(59), MIN_TIMEOUT_SECS.div_ceil(60));
    }

    #[test]
    fn 等待为零表示从不启动要原样保留() {
        // 注册表里的 0 是"从不"，夹成 1 分钟会显示一个用户没设过的值。
        assert_eq!(minutes_of(0), 0);
    }

    #[test]
    fn 策略值覆盖用户值并且标成锁定() {
        let user = Settings {
            program: None,
            active: false,
            timeout_secs: 1200,
            secure: false,
        };
        let policy = Policy {
            program: None,
            active: Some(true),
            timeout: Some(300),
            secure: Some(true),
        };

        let (merged, locked) = effective(&user, &policy);
        assert!(merged.active);
        assert_eq!(merged.timeout_secs, 300);
        assert!(merged.secure);
        assert!(locked.active && locked.timeout && locked.secure);
        // 策略没管程序，就不能说它被锁。
        assert!(!locked.program);
    }

    #[test]
    fn 没有策略时用户值原样保留() {
        let user = Settings {
            program: Some(PathBuf::from(r"C:\x\a.scr")),
            active: true,
            timeout_secs: 600,
            secure: true,
        };
        let (merged, locked) = effective(&user, &Policy::default());
        assert_eq!(merged, user);
        assert_eq!(locked, Locked::default());
    }

    #[test]
    fn 注册表值按类型解释() {
        assert_eq!(parse_u32(" 600 "), Some(600));
        assert_eq!(parse_u32("abc"), None);
        assert!(parse_bool("1"));
        assert!(!parse_bool("0"));
        assert!(!parse_bool(""));

        // 字符串形式（控制面板写的）与 DWORD 形式（脚本写的）都要认得。
        assert_eq!(
            decode(REG_SZ, &[b'6', 0, b'0', 0, b'0', 0, 0, 0]),
            Some("600".to_string())
        );
        assert_eq!(
            decode(REG_DWORD, &600u32.to_le_bytes()),
            Some("600".to_string())
        );
        // 未知类型不当成 0，宁可报告"没读到"。
        assert_eq!(decode(REG_VALUE_TYPE(7), &[1, 2, 3, 4]), None);
    }
}
