//! 通过 Cargo 的工作区 wrapper 按目标插桩；不依赖包目录，不改变第三方库或构建脚本的参数。
use std::{env, process::Command};

fn main() -> std::io::Result<()> {
    let mut args = env::args_os().skip(1);
    let mut rustc = Command::new(args.next().expect("缺少 rustc 路径"));
    let args: Vec<_> = args.collect();
    let build_script = args.windows(2).any(|pair| {
        pair[0] == "--crate-name" && pair[1].to_string_lossy().starts_with("build_script_")
    });
    rustc.args(args);
    if !build_script {
        rustc.arg("-Cinstrument-coverage");
    }
    std::process::exit(rustc.status()?.code().unwrap_or(1));
}
