//! 集成测试：真正拉起编译出的二进制，验证端到端行为。

use std::process::Command;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_test-wallpaper"))
}

#[test]
fn prints_default_greeting() {
    let output = bin().output().expect("binary should run");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim(), "Hello, World!");
}

#[test]
fn uses_name_argument() {
    let output = bin().arg("Rust").output().expect("binary should run");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim(), "Hello, Rust!");
}
