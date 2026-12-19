//! 仅隔离测试编译运行。本地接收参数并写合成确认日志，不连接任何端点。

use std::{env, fs::OpenOptions, io::Write, path::PathBuf, process, time::Duration};

fn main() {
    let clipboard = env::var_os("fixture_clipboard").is_some();
    let name = if clipboard {
        "jchtools_red_clipboard_v1.zip"
    } else {
        "omp_welink_1797327076176_101_103.zip"
    };
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [verb, path, flag] = args.as_slice() else {
        process::exit(11)
    };
    let path = PathBuf::from(path);
    let cwd = env::current_dir().unwrap();
    if verb != "-r"
        || flag != "-h"
        || path.file_name().is_none_or(|basename| basename != name)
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
    match mode.as_str() {
        "late" => write!(log, "226 Transfer complete.\r\n").unwrap(),
        "late_after_stor" => write!(log, "STOR {name}\r\n226 Transfer complete.\r\n").unwrap(),
        "interleaved" => {
            write!(
                log,
                "STOR {name}\r\nSTOR other.zip\r\n226 Transfer complete.\r\n"
            )
            .unwrap();
        }
        "reject" => {
            write!(log, "STOR {name}\r\n550 Overwrite denied.\r\n").unwrap();
        }
        _ => {
            if clipboard {
                let destination = PathBuf::from(env::var_os("fixture_destination").unwrap());
                std::fs::copy(path, destination.join(name)).unwrap();
                let prefix = "<MASK> <MASK> <MASK> ";
                write!(log, "{prefix}STOR {name}\r\n{prefix}150 Opening data connection.\r\n{prefix}226 Transfer complete.\r\n").unwrap();
            } else {
                write!(log, "STOR {name}\r\n226 Transfer complete.\r\n").unwrap();
            }
        }
    }
    log.flush().unwrap();
    if matches!(mode.as_str(), "nonzero" | "reject") {
        process::exit(17);
    }
}
