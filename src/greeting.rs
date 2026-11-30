//! 问候语生成模块。

/// 生成一句问候。
///
/// # Examples
///
/// ```
/// assert_eq!(test_wallpaper::greet("Rust"), "Hello, Rust!");
/// ```
pub fn greet(name: &str) -> String {
    let name = name.trim();
    let name = if name.is_empty() { "World" } else { name };
    format!("Hello, {name}!")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn greets_given_name() {
        assert_eq!(greet("Rust"), "Hello, Rust!");
    }

    #[test]
    fn trims_whitespace() {
        assert_eq!(greet("  Rust  "), "Hello, Rust!");
    }

    #[test]
    fn empty_name_falls_back() {
        assert_eq!(greet("   "), "Hello, World!");
    }
}
