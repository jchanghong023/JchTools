#![allow(clippy::unwrap_used)]

use super::*;
use tempfile::tempdir;

const STAMP: i64 = 1_797_327_076_176;

fn record(ids: &[u64], path: &Path) -> Result<(), String> {
    fs::write(path, serde_json::to_vec(ids).unwrap()).map_err(|error| error.to_string())
}

// WF-03 / WF-04：第 0、3、6 秒发现的记录，最早第 11 秒成为同一包。
#[test]
fn quiet_window_restarts_at_last_message_and_names_do_not_collide() {
    let tmp = tempdir().unwrap();
    let mut queue = Queue::open(tmp.path(), Path::new("account"), "redomp").unwrap();
    for (time, id) in [(0, 101), (3, 102), (6, 103)] {
        queue.append(&[id], || Duration::from_secs(time)).unwrap();
    }
    assert!(queue
        .pack_at(Duration::from_secs(10), STAMP, record)
        .unwrap()
        .is_none());
    let first = queue
        .pack_at(Duration::from_secs(11), STAMP, record)
        .unwrap()
        .unwrap();
    assert_eq!(
        first.file_name().unwrap(),
        "omp_welink_1797327076176_101_103.zip"
    );
    assert_eq!(fs::read_to_string(&first).unwrap(), "[101,102,103]");
    queue.confirm(&first).unwrap();
    queue.append(&[104], || Duration::from_secs(11)).unwrap();
    let second = queue
        .pack_at(Duration::from_secs(16), STAMP, record)
        .unwrap()
        .unwrap();
    assert_eq!(
        second.file_name().unwrap(),
        "omp_welink_1797327076176_104_104.zip"
    );
}

// WF-03 / WF-04 / WF-05：在途与后续待发分别持久化，恢复先确认旧包。
#[test]
fn restart_keeps_original_archive_then_sends_later_records() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let account = Path::new("account");
    let mut queue = Queue::open(root, account, "redomp").unwrap();
    queue.append(&[101], || Duration::ZERO).unwrap();
    let original = queue.pack_at(QUIET, STAMP, record).unwrap().unwrap();
    queue
        .append(&[102, 103], || Duration::from_secs(6))
        .unwrap();
    assert_eq!(Queue::stored_count(root).unwrap(), 3);
    drop(queue);
    assert!(Queue::open(root, account, "different").is_err());
    assert!(Queue::open(root, Path::new("different"), "redomp").is_err());
    let mut resumed = Queue::open(root, account, "redomp").unwrap();
    let retry = resumed
        .pack_at(Duration::ZERO, STAMP + 1, |_, _| {
            Err("不得重建已封包的内容".into())
        })
        .unwrap()
        .unwrap();
    assert_eq!(retry, original);
    assert_eq!(fs::read_to_string(&retry).unwrap(), "[101]");
    assert!(resumed.confirm(&root.join("other.zip")).is_err());
    resumed.confirm(&retry).unwrap();
    assert!(!original.exists());
    assert_eq!(Queue::stored_count(root).unwrap(), 2);
    let later = resumed
        .pack_at(Duration::ZERO, STAMP + 1, record)
        .unwrap()
        .unwrap();
    assert_eq!(fs::read_to_string(&later).unwrap(), "[102,103]");
    resumed.confirm(&later).unwrap();
    assert_eq!(Queue::stored_count(root).unwrap(), 0);
}

// WF-04：已发布原包如果无法取回，不能悄悄替换为新内容。
#[test]
fn missing_published_archive_keeps_pending_state() {
    let tmp = tempdir().unwrap();
    let mut queue = Queue::open(tmp.path(), Path::new("account"), "redomp").unwrap();
    queue.append(&[101], || Duration::ZERO).unwrap();
    let original = queue.pack_at(QUIET, STAMP, record).unwrap().unwrap();
    fs::remove_file(&original).unwrap();
    assert!(queue
        .pack_at(QUIET, STAMP + 1, record)
        .unwrap_err()
        .contains("待发 ZIP 已丢失"));
    assert_eq!(Queue::stored_count(tmp.path()).unwrap(), 1);
    assert!(!original.exists());
}
