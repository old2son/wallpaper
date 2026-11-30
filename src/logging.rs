//! 日志初始化。
//!
//! 阶段 0 只输出到控制台（stderr），方便排查。
//! 阶段 4 会改成 "文件 + 控制台" 双写，因为 release 版是 `windows_subsystem =
//! "windows"`，没有控制台可看。

use env_logger::Env;

/// 初始化日志。
///
/// 默认级别 `info`，可用环境变量 `RUST_LOG` 覆盖，例如：
/// `RUST_LOG=test_wallpaper=debug,mpv=info`
pub fn init() {
    let env = Env::default().default_filter_or("info");
    env_logger::Builder::from_env(env)
        .format_timestamp_millis()
        .init();
}
