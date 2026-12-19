//! 仅隔离测试编译运行。本地接收参数并写合成确认日志，不连接任何端点。

use std::{env, fs::OpenOptions, io::Write, path::PathBuf, process, time::Duration};

fn main() {
    const NAME: &str = "omp_welink_1797327076176_101_103.zip";
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [verb, path, flag] = args.as_slice() else {
        process::exit(11)
    };
    let path = PathBuf::from(path);
    let cwd = env::current_dir().unwrap();
    if verb != "-r"
        || flag != "-h"
        || path.file_name().is_none_or(|name| name != NAME)
        || path.parent() != Some(cwd.as_path())
        || !path.is_file()
        || env::var_os("WELINK_DB_KEY").is_some()
    {
        process::exit(12);
    }
    let mode = env::var("fixture_outcome").unwrap();
    match mode.as_str() {
        "old_only" => return,
        "hang" => std::thread::sleep(Duration::from_secs(10)),
        _ => (),
    }
    let log = PathBuf::from(env::var_os("APPDATA").unwrap()).join("GreeneTrans/log.txt");
    let mut log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .unwrap();
    write!(log, "STOR {NAME}\r\n226 Transfer complete.\r\n").unwrap();
    log.flush().unwrap();
    if mode == "nonzero" {
        process::exit(17);
    }
}
