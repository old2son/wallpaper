//! 项目核心逻辑放在 lib 里，方便单元测试与后续复用。

pub mod greeting;

pub use greeting::greet;

/// 解析命令行参数，返回要问候的名字。
///
/// 规则：取第一个非选项参数；没有则返回 `"World"`。
pub fn name_from_args<I, S>(args: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    args.into_iter()
        .skip(1) // 跳过可执行文件名
        .map(|arg| arg.as_ref().to_string())
        .find(|arg| !arg.starts_with('-'))
        .unwrap_or_else(|| "World".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn falls_back_to_world() {
        assert_eq!(name_from_args(["app"]), "World");
    }

    #[test]
    fn picks_first_positional_arg() {
        assert_eq!(name_from_args(["app", "--verbose", "Rust"]), "Rust");
    }
}
