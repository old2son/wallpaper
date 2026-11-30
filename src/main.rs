use std::process::ExitCode;

use test_wallpaper::{greet, name_from_args};

fn main() -> ExitCode {
    let name = name_from_args(std::env::args());
    println!("{}", greet(&name));
    ExitCode::SUCCESS
}
