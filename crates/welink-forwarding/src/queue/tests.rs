#![allow(clippy::unwrap_used)]

use super::*;
use tempfile::tempdir;

const STAMP: i64 = 1_797_327_076_176;

fn record(ids: &[u64], path: &Path) -> Result<(), Failure> {
    fs::write(path, serde_json::to_vec(ids).unwrap()).map_err(|error| Failure::storage(error.to_string()))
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
            panic!("不得重建已封包的内容")
        })
        .unwrap()
        .unwrap();
    assert_eq!(retry, original);
    assert_eq!(fs::read_to_string(&retry).unwrap(), "[101]");
    assert!(resumed.confirm(&root.join("other.zip")).is_err());
    resumed.append(&[105], || Duration::from_secs(1)).unwrap();
    resumed.confirm(&retry).unwrap();
    assert!(!original.exists());
    assert_eq!(Queue::stored_count(root).unwrap(), 3);
    let later = resumed
        .pack_at(Duration::from_secs(1), STAMP + 1, record)
        .unwrap()
        .unwrap();
    assert_eq!(fs::read_to_string(&later).unwrap(), "[102,103]");
    resumed.confirm(&later).unwrap();
    assert!(resumed
        .pack_at(Duration::from_secs(5), STAMP + 2, record)
        .unwrap()
        .is_none());
    let new = resumed
        .pack_at(Duration::from_secs(6), STAMP + 2, record)
        .unwrap()
        .unwrap();
    assert_eq!(fs::read_to_string(&new).unwrap(), "[105]");
    resumed.confirm(&new).unwrap();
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
        .reason.contains("待发 ZIP 已丢失"));
    assert_eq!(Queue::stored_count(tmp.path()).unwrap(), 1);
    assert!(!original.exists());
}

#[test]
fn append_rejects_empty_duplicate_and_out_of_order_without_state_change() {
    let tmp = tempdir().unwrap();
    let mut queue = Queue::open(tmp.path(), Path::new("account"), "redomp").unwrap();
    queue.append(&[], || Duration::ZERO).unwrap();
    assert_eq!(queue.count(), 0);
    assert_eq!(Queue::stored_count(tmp.path()).unwrap(), 0);

    queue.append(&[101, 102], || Duration::ZERO).unwrap();
    for ids in [&[102][..], &[0][..], &[103, 102][..], &[0, 104][..]] {
        assert!(queue.append(ids, || Duration::ZERO).is_err(), "{ids:?}");
    }
    assert_eq!(queue.count(), 2);
    assert_eq!(Queue::stored_count(tmp.path()).unwrap(), 2);
    queue.append(&[103], || Duration::ZERO).unwrap();
    assert_eq!(queue.count(), 3);
}

#[test]
fn append_after_pack_must_follow_the_in_flight_batch() {
    let tmp = tempdir().unwrap();
    let mut queue = Queue::open(tmp.path(), Path::new("account"), "redomp").unwrap();
    queue.append(&[101], || Duration::ZERO).unwrap();
    queue.pack_at(QUIET, STAMP, record).unwrap().unwrap();
    assert!(queue.append(&[101], || Duration::ZERO).is_err());
    queue.append(&[102], || Duration::ZERO).unwrap();
    assert_eq!(queue.count(), 2);
}

#[test]
fn pack_rejects_unusable_timestamps_and_preserves_pending() {
    let tmp = tempdir().unwrap();
    let mut queue = Queue::open(tmp.path(), Path::new("account"), "redomp").unwrap();
    assert!(queue.pack_at(QUIET, STAMP, record).unwrap().is_none());
    queue.append(&[101], || Duration::ZERO).unwrap();
    for timestamp in [0, 999_999_999_999, 10_000_000_000_000] {
        assert!(
            queue.pack_at(QUIET, timestamp, record).is_err(),
            "{timestamp}"
        );
    }
    assert_eq!(Queue::stored_count(tmp.path()).unwrap(), 1);
    let packed = queue.pack_at(QUIET, STAMP, record).unwrap().unwrap();
    assert_eq!(fs::read_to_string(packed).unwrap(), "[101]");
}

#[test]
fn failed_zip_creation_keeps_the_same_batch_identity_for_retry() {
    let tmp = tempdir().unwrap();
    let mut queue = Queue::open(tmp.path(), Path::new("account"), "redomp").unwrap();
    queue.append(&[101, 102], || Duration::ZERO).unwrap();
    let error = queue.pack_at(QUIET, STAMP, |_, _| Err(Failure::storage("disk synthetic failure")));
    assert_eq!(error.err(), Some(Failure::storage("disk synthetic failure")));
    assert_eq!(Queue::stored_count(tmp.path()).unwrap(), 2);
    let retried = queue
        .pack_at(QUIET, STAMP + 60_000, record)
        .unwrap()
        .unwrap();
    assert_eq!(
        retried.file_name().unwrap().to_str().unwrap(),
        "omp_welink_1797327076176_101_102.zip"
    );
    assert_eq!(fs::read_to_string(&retried).unwrap(), "[101,102]");
}

#[test]
fn confirm_requires_the_in_flight_batch_and_tolerates_a_missing_file() {
    let tmp = tempdir().unwrap();
    let mut queue = Queue::open(tmp.path(), Path::new("account"), "redomp").unwrap();
    assert!(queue.confirm(tmp.path()).is_err());
    queue.append(&[101], || Duration::ZERO).unwrap();
    let packed = queue.pack_at(QUIET, STAMP, record).unwrap().unwrap();
    fs::remove_file(&packed).unwrap();
    queue.confirm(&packed).unwrap();
    assert_eq!(queue.count(), 0);
    assert_eq!(Queue::stored_count(tmp.path()).unwrap(), 0);
}

#[test]
fn corrupt_or_disordered_persisted_state_is_refused_unchanged() {
    let tmp = tempdir().unwrap();
    let state = tmp.path().join("pending.json");
    let cases = [
        "not json".to_owned(),
        serde_json::json!({
            "account": "account", "group": "redomp", "current": null, "next": [105, 103]
        })
        .to_string(),
        serde_json::json!({
            "account": "account", "group": "redomp", "current": null, "next": [0]
        })
        .to_string(),
        serde_json::json!({
            "account": "account", "group": "redomp",
            "current": {"ids": [101], "file": "other.zip", "ready": true}, "next": []
        })
        .to_string(),
        serde_json::json!({
            "account": "account", "group": "redomp",
            "current": {"ids": [105], "file": "omp_welink_1797327076176_105_105.zip", "ready": true},
            "next": [103]
        })
        .to_string(),
    ];
    for content in cases {
        fs::write(&state, &content).unwrap();
        assert!(
            Queue::open(tmp.path(), Path::new("account"), "redomp").is_err(),
            "{content}"
        );
        assert!(Queue::stored_count(tmp.path()).is_err());
        assert_eq!(fs::read_to_string(&state).unwrap(), content);
    }
}

#[test]
fn batch_identity_and_json_replacement_helpers() {
    let batch = Batch {
        ids: vec![101, 103],
        file: file_name(STAMP, &[101, 103]),
        ready: true,
    };
    assert!(batch.valid());
    for invalid in [
        Batch {
            ids: vec![],
            file: batch.file.clone(),
            ready: true,
        },
        Batch {
            ids: vec![103, 101],
            file: batch.file.clone(),
            ready: true,
        },
        Batch {
            ids: vec![0],
            file: file_name(STAMP, &[0]),
            ready: true,
        },
        Batch {
            ids: batch.ids.clone(),
            file: "omp_welink_123_101_103.zip".into(),
            ready: true,
        },
        Batch {
            ids: batch.ids.clone(),
            file: "omp_welink_1797327076176_101_104.zip".into(),
            ready: true,
        },
    ] {
        assert!(!invalid.valid());
    }
    assert!(ordered(&[101, 102]));
    assert!(!ordered(&[102, 101]));
    assert!(ordered(&[]));

    let tmp = tempdir().unwrap();
    let path = tmp.path().join("value.json");
    replace_json(&path, &vec![1_u64, 2]).unwrap();
    replace_json(&path, &vec![3_u64]).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "[3]");
    assert!(replace_json(&tmp.path().join("missing").join("value.json"), &vec![1_u64]).is_err());
}

fn deny_removal(path: &Path) -> fs::File {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

    fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(path)
        .unwrap()
}

#[test]
fn failed_state_writes_preserve_records_and_do_not_rebuild_a_published_batch() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let state = root.join("pending.json");
    let mut queue = Queue::open(root, Path::new("account"), "redomp").unwrap();
    queue.append(&[101], || Duration::ZERO).unwrap();

    let held = deny_removal(&state);
    assert!(queue.append(&[102], || Duration::ZERO).is_err());
    assert!(queue.pack_at(QUIET, STAMP, record).is_err());
    assert_eq!(queue.count(), 1);
    assert_eq!(Queue::stored_count(root).unwrap(), 1);
    drop(held);

    let mut lock = None;
    let error = queue.pack_at(QUIET, STAMP + 1, |ids, path| {
        record(ids, path)?;
        lock = Some(deny_removal(&state));
        Ok(())
    });
    assert!(
        error.is_err(),
        "publishing must not succeed without persisting readiness"
    );
    drop(lock);
    let existing = queue
        .pack_at(QUIET, STAMP + 2, |_, _| {
            panic!("must reuse the already published archive");
        })
        .unwrap()
        .unwrap();
    assert_eq!(
        existing.file_name().unwrap(),
        "omp_welink_1797327076177_101_101.zip"
    );
    assert_eq!(fs::read_to_string(&existing).unwrap(), "[101]");

    let held = deny_removal(&state);
    assert!(queue.confirm(&existing).is_err());
    assert_eq!(queue.count(), 1);
    assert!(existing.is_file());
    drop(held);

    let held_archive = deny_removal(&existing);
    queue.confirm(&existing).unwrap();
    assert_eq!(Queue::stored_count(root).unwrap(), 0);
    assert!(
        existing.is_file(),
        "archive cleanup failure must not resurrect the batch"
    );
    drop(held_archive);
}

#[test]
fn unreadable_queue_state_is_not_treated_as_empty() {
    let tmp = tempdir().unwrap();
    fs::create_dir(tmp.path().join("pending.json")).unwrap();
    assert_eq!(
        Queue::stored_count(tmp.path()).unwrap_err(),
        "无法读取 WeLink 待发状态，请检查状态目录权限"
    );
}
