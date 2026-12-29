#![allow(clippy::unwrap_used, clippy::expect_used)] // 夹具失败直接报告测试失败。
use super::*;

fn sample(seconds: i64) -> Sample {
    Sample {
        at: DateTime::from_timestamp(1_800_000_000 + seconds, 0).unwrap(),
        cpu: Some(12.5),
        memory: Some(60.0),
        disks: vec![Disk {
            number: 0,
            busy: Some(25.0),
            read: Some(1.5),
            write: None,
        }],
    }
}

// SPL-03 / SPL-04：缺失值输出、立即可读及20分钟循环淘汰边界。
#[test]
fn csv_is_visible_immediately_and_evicts_only_samples_older_than_twenty_minutes() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("pressure.csv");
    let mut window = Window::new();
    let first = sample(0);
    let first_timestamp = first.at.to_rfc3339_opts(SecondsFormat::Millis, true);
    window.record(Duration::ZERO, &first, &path).unwrap();
    let initial = std::fs::read_to_string(&path).unwrap();
    assert_eq!(initial.lines().count(), 2, "未满窗口已能读到样本");
    assert!(initial.contains("12.500,60.000,0,25.000,1.500,N/A"));
    window
        .record(Duration::from_secs(1200), &sample(1200), &path)
        .unwrap();
    let boundary = std::fs::read_to_string(&path).unwrap();
    assert!(boundary.contains(&first_timestamp), "恰好20分钟仍保留");
    window
        .record(Duration::from_secs(1202), &sample(1202), &path)
        .unwrap();
    let rolled = std::fs::read_to_string(&path).unwrap();
    assert!(!rolled.contains(&first_timestamp), "超出20分钟被淘汰");
    assert_eq!(rolled.lines().count(), 3, "持续写入而非到时停止");
    assert!(rolled.contains(&sample(1202).at.to_rfc3339_opts(SecondsFormat::Millis, true)));
    assert_eq!(
        std::fs::read_dir(directory.path()).unwrap().count(),
        1,
        "只有单个输出文件"
    );
}

#[test]
fn restart_keeps_recent_rows_and_drops_expired_rows_on_the_first_sample() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("pressure.csv");
    let mut window = Window::new();
    window.record(Duration::ZERO, &sample(0), &path).unwrap();
    window.record(Duration::from_secs(2), &sample(2), &path).unwrap();
    let mut restarted = Window::new();
    restarted.record(Duration::ZERO, &sample(1202), &path).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text.lines().count(), 3);
    assert!(!text.contains(&sample(0).at.to_rfc3339_opts(SecondsFormat::Millis, true)));
    assert!(text.contains(&sample(2).at.to_rfc3339_opts(SecondsFormat::Millis, true)));
    assert!(text.contains(&sample(1202).at.to_rfc3339_opts(SecondsFormat::Millis, true)));
}

#[test]
fn restart_rejects_future_rows_and_ages_loaded_rows_even_if_clock_rolls_back_again() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("pressure.csv");
    let mut window = Window::new();
    window.record(Duration::ZERO, &sample(0), &path).unwrap();
    window
        .record(Duration::from_secs(2), &sample(900), &path)
        .unwrap();

    let mut restarted = Window::new();
    let rows = || std::fs::read_to_string(&path).unwrap();
    let timestamp = |seconds| {
        sample(seconds)
            .at
            .to_rfc3339_opts(SecondsFormat::Millis, true)
    };
    restarted
        .record(Duration::from_secs(4), &sample(600), &path)
        .unwrap();
    assert!(!rows().contains(&timestamp(900)));
    restarted
        .record(Duration::from_secs(604), &sample(500), &path)
        .unwrap();
    assert!(rows().contains(&timestamp(0)), "载入前后共20分钟仍保留");
    restarted
        .record(Duration::from_secs(606), &sample(502), &path)
        .unwrap();
    assert!(!rows().contains(&timestamp(0)));
    assert!(rows().contains(&timestamp(600)));
}

#[test]
fn failing_staged_write_does_not_publish_partial_csv() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("pressure.csv");
    let mut window = Window::new();
    window.record(Duration::ZERO, &sample(0), &path).unwrap();
    let initial = std::fs::read(&path).unwrap();
    let result = write_csv(&path, |writer| {
        writer.write_all(b"partial")?;
        Err(io::Error::from(io::ErrorKind::StorageFull))
    });
    assert!(result.is_err());
    assert_eq!(std::fs::read(&path).unwrap(), initial);
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn csv_empty_disks_and_non_finite_metrics_use_na() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("pressure.csv");
    let mut window = Window::new();
    let mut empty = sample(1);
    empty.disks.clear();
    empty.cpu = None;
    empty.memory = Some(f64::NAN);
    window.record(Duration::ZERO, &empty, &path).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    let row = text.lines().nth(1).unwrap();
    assert!(row.ends_with(",N/A,N/A,N/A,N/A,N/A,N/A"), "{row}");

    let mut infinite = sample(2);
    infinite.cpu = Some(f64::INFINITY);
    infinite.disks[0].busy = Some(f64::NEG_INFINITY);
    window.record(Duration::ZERO, &infinite, &path).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains(",N/A,60.000,0,N/A,1.500,N/A"), "{text}");
}

#[test]
fn csv_multiple_disks_and_missing_output_directory() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("pressure.csv");
    let mut window = Window::new();
    let mut multi = sample(3);
    multi.disks.push(Disk {
        number: 2,
        busy: None,
        read: Some(0.0),
        write: Some(9.25),
    });
    window.record(Duration::ZERO, &multi, &path).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text.lines().count(), 3, "每块物理盘一行");
    assert!(text.contains(",2,N/A,0.000,9.250"));

    let missing = directory.path().join("missing").join("pressure.csv");
    assert!(window.record(Duration::ZERO, &multi, &missing).is_err());
}
