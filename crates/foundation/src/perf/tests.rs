//! 进程内测试：用 scoped subscriber 验证性能层输出，不安装全局默认。
#![allow(clippy::unwrap_used)]

use super::*;
use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::PathBuf;
use tracing_subscriber::layer::SubscriberExt;

fn log_files(directory: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in std::fs::read_dir(directory).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            files.extend(log_files(&entry.path()));
        } else {
            files.insert(entry.path(), std::fs::read(entry.path()).unwrap());
        }
    }
    files
}

#[test]
fn appender_claims_the_process_namespace_exactly_once() {
    let temp = tempfile::tempdir().unwrap();
    let directory = log_directory(temp.path());
    assert!(!directory.exists());

    let mut rolling = appender(temp.path()).expect("首次构造应创建本次进程目录");
    rolling.write_all(b"first process bytes\n").unwrap();
    drop(rolling);

    assert!(directory.is_dir());
    // 同一进程标识已占用后，后续构造不能打开追加同一命名空间。
    assert!(appender(temp.path()).is_none());
    let files = log_files(&directory);
    assert_eq!(files.len(), 1);
    let (path, bytes) = files.first_key_value().unwrap();
    assert!(path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with(LOG_FILE_PREFIX));
    assert_eq!(bytes, b"first process bytes\n", "历史文件必须逐字节不变");
}

#[test]
fn appender_rejects_preexisting_process_namespace() {
    let temp = tempfile::tempdir().unwrap();
    let directory = log_directory(temp.path());
    std::fs::create_dir_all(&directory).unwrap();
    let previous = directory.join("jchtools-perf.log.2026-10-17");
    std::fs::write(&previous, b"previous process bytes").unwrap();
    assert!(appender(temp.path()).is_none());
    assert_eq!(std::fs::read(&previous).unwrap(), b"previous process bytes");
}

#[test]
fn appender_unavailable_when_perf_dir_is_a_file() {
    let temp = tempfile::tempdir().unwrap();
    let obstruction = temp.path().join(LOG_DIR);
    std::fs::write(&obstruction, b"not a directory").unwrap();
    assert!(appender(temp.path()).is_none());
    assert_eq!(std::fs::read(&obstruction).unwrap(), b"not a directory");
}

#[test]
fn scoped_perf_layer_records_spans_and_done_events() {
    let temp = tempfile::tempdir().unwrap();
    let rolling = appender(temp.path()).unwrap();
    let (writer, worker) = tracing_appender::non_blocking(rolling);
    let subscriber = tracing_subscriber::registry().with(layer(writer));
    tracing::subscriber::with_default(subscriber, || {
        let _span = tracing::info_span!(target: TARGET, "scoped_probe", attempt = 1_u64).entered();
        tracing::info!(target: TARGET, "inside scoped probe");
        analyze_done(3, 1024, 1);
        apply_done(2, 5, 0, 1);
        extract_done(7, 6, 1);
    });
    drop(worker);

    let directory = log_directory(temp.path());
    let files = log_files(&directory);
    assert_eq!(
        files.len(),
        1,
        "性能层应只写当前进程的一个日文件：{files:?}"
    );
    let text = String::from_utf8(files.into_values().next().unwrap()).unwrap();
    assert!(text.contains("scoped_probe"), "{text}");
    assert!(text.contains("time.busy"), "{text}");
    assert!(text.contains("attempt=1"), "{text}");
    assert!(
        text.contains("files=3") && text.contains("bytes=1024") && text.contains("errors=1"),
        "{text}"
    );
    assert!(
        text.contains("deleted=2") && text.contains("moved=5") && text.contains("skipped=0"),
        "{text}"
    );
    assert!(
        text.contains("files=7") && text.contains("ok=6") && text.contains("failed=1"),
        "{text}"
    );
}
