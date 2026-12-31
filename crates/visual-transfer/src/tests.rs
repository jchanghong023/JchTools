#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::{
    matrix, packet, Cancellation, Error, Image, Receiver, Sender, Update, MATRIX_SIZE,
    MAX_FILE_BYTES, PAYLOAD_BYTES,
};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fs;
use std::time::{Duration, Instant};

fn fixture(len: usize) -> Vec<u8> {
    (0_u8..251).cycle().take(len).collect()
}

fn gray(pixels: &[u8]) -> Image<'_> {
    Image::gray(MATRIX_SIZE, MATRIX_SIZE, MATRIX_SIZE, pixels).unwrap()
}

#[test]
fn receives_full_frame_after_fractional_nearest_neighbor_scaling() {
    let payload = vec![0x1b; PAYLOAD_BYTES];
    let matrix = Sender::new(b"scaled.bin", payload).unwrap().frame(0).unwrap();
    for (width, height, left, top) in [(241, 241, 0, 0), (237, 241, 9, 13)] {
        let stride = left + width;
        let mut pixels = vec![22; stride * (top + height)];
        for y in 0..height {
            for x in 0..width {
                pixels[(top + y) * stride + left + x] =
                    matrix[(y * MATRIX_SIZE / height) * MATRIX_SIZE + x * MATRIX_SIZE / width];
            }
        }
        let image = Image::gray(stride, top + height, stride, &pixels).unwrap();
        let mut rx = Receiver::new();
        assert_eq!(rx.ingest(image, Instant::now()).unwrap(), Update::Complete);
        rx.verify(&Cancellation::new()).unwrap();
    }
}

#[test]
fn consumes_scaled_tinted_and_blurred_pixels_with_local_corruption() {
    let payload = fixture(PAYLOAD_BYTES);
    let matrix = Sender::new("照片.bin".as_bytes(), payload.clone()).unwrap().frame(0).unwrap();
    // 非整数缩放、宽高比例略有变化，原图之外是深色背景，BGRA 每行有填充。
    let (width, height) = (464, 376);
    let (left, top) = (43, 16);
    let (scaled_x, scaled_y) = (402, 333);
    let stride = width * 4 + 12;
    let mut pixels = vec![22; stride * height];
    let v = |x: usize, y: usize| {
        u16::from(matrix[(y * MATRIX_SIZE / scaled_y) * MATRIX_SIZE + x * MATRIX_SIZE / scaled_x])
    };
    for y in 0..scaled_y {
        for x in 0..scaled_x {
            // 模拟缩放后相邻像素（而不是相邻单元整格）的轻微扩散。
            let lum = (12 * v(x, y) + v(x.saturating_sub(1), y) + v((x + 1).min(scaled_x - 1), y)
                + v(x, y.saturating_sub(1)) + v(x, (y + 1).min(scaled_y - 1))) / 16;
            let lum = u8::try_from(lum * 3 / 4).unwrap();
            let pos = (y + top) * stride + (x + left) * 4;
            pixels[pos..pos + 4].copy_from_slice(&[lum + 30, lum + 16, lum + 8, 0]);
        }
    }
    for y in 154..168 {
        for x in 241..265 {
            let pos = y * stride + x * 4;
            pixels[pos..pos + 4].fill(42);
        }
    }
    let mut rx = Receiver::new();
    let now = Instant::now();
    let frame = Image::bgra(width, height, stride, &pixels).unwrap();
    assert_eq!(rx.ingest(frame, now).unwrap(), Update::Complete);
    assert_eq!(rx.progress(now).unwrap().name, "照片.bin");
    let directory = tempfile::tempdir().unwrap();
    let stop = Cancellation::new();
    let path = rx.verify(&stop).unwrap().save(directory.path(), &stop).unwrap();
    assert_eq!(fs::read(path).unwrap(), payload);
}

#[test]
fn accepts_packed_rgb_and_rgba_but_rejects_a_truncated_capture() {
    let matrix = Sender::new(b"sample.txt", b"RGB pixels".to_vec()).unwrap().frame(0).unwrap();
    let rgb: Vec<u8> = matrix.iter().flat_map(|&gray| [gray; 3]).collect();
    let rgba: Vec<u8> = matrix.iter().flat_map(|&gray| [gray, gray, gray, 0]).collect();
    assert!(Image::rgba(MATRIX_SIZE, MATRIX_SIZE, MATRIX_SIZE * 4, &rgba[..rgba.len() - 1]).is_none());

    let rgb = Image::rgb(MATRIX_SIZE, MATRIX_SIZE, MATRIX_SIZE * 3, &rgb).unwrap();
    let rgba = Image::rgba(MATRIX_SIZE, MATRIX_SIZE, MATRIX_SIZE * 4, &rgba).unwrap();
    let cropped = Image::gray(190, MATRIX_SIZE, MATRIX_SIZE, &matrix).unwrap();
    let now = Instant::now();
    let mut rx = Receiver::new();
    assert_eq!(rx.ingest(cropped, now).unwrap(), Update::Unreadable);
    assert!(rx.progress(now).is_none());
    assert_eq!(rx.ingest(rgb, now).unwrap(), Update::Complete);
    assert_eq!(rx.ingest(rgba, now).unwrap(), Update::Duplicate);
    assert_eq!(rx.progress(now).unwrap().received, b"RGB pixels".len());
}

#[test]
fn resumes_out_of_order_after_duplicates_damage_and_same_name_other_file() {
    let payload = fixture(PAYLOAD_BYTES * 2 + 13);
    let name = b"report.zip";
    let a = Sender::new(name, payload.clone()).unwrap();
    let mut changed = payload.clone();
    changed[0] ^= 1;
    let b = Sender::new(name, changed).unwrap();
    let mut rx = Receiver::new();
    let now = Instant::now();
    let frame2 = a.frame(2).unwrap();
    assert_eq!(rx.ingest(gray(&frame2), now).unwrap(), Update::Received);
    assert!(rx.progress(now).unwrap().remaining.is_none());
    assert_eq!(rx.ingest(gray(&frame2), now).unwrap(), Update::Duplicate);
    assert_eq!(rx.ingest(gray(&b.frame(0).unwrap()), now).unwrap(), Update::OtherFile);
    assert_eq!(rx.ingest(gray(&vec![199; MATRIX_SIZE * MATRIX_SIZE]), now).unwrap(), Update::Unreadable);
    let mut corrupt = a.frame(0).unwrap();
    for row in corrupt.chunks_exact_mut(MATRIX_SIZE).skip(45).take(75) {
        row[25..176].fill(130);
    }
    assert_eq!(rx.ingest(gray(&corrupt), now).unwrap(), Update::Unreadable);
    assert_eq!(rx.progress(now).unwrap().received, 13);
    let later = now + Duration::from_secs(2);
    assert_eq!(rx.ingest(gray(&a.frame(0).unwrap()), later).unwrap(), Update::Received);
    let progress = rx.progress(later).unwrap();
    assert_eq!(progress.received, PAYLOAD_BYTES + 13);
    assert_eq!(progress.total, payload.len());
    assert_eq!(progress.bytes_per_second, Some(4016.0));
    assert_eq!(progress.remaining, Some(Duration::from_secs(2)));
    assert_eq!(rx.ingest(gray(&a.frame(1).unwrap()), later).unwrap(), Update::Complete);
    let directory = tempfile::tempdir().unwrap();
    let stop = Cancellation::new();
    fs::write(directory.path().join("report.zip"), "已有文件".as_bytes()).unwrap();
    fs::create_dir(directory.path().join("report (1).zip")).unwrap();
    let path = rx.verify(&stop).unwrap().save(directory.path(), &stop).unwrap();
    assert_eq!(path.file_name(), Some(OsStr::new("report (2).zip")));
    assert!(!stop.cancel());
    assert_eq!(fs::read(path).unwrap(), payload);
    assert_eq!(fs::read(directory.path().join("report.zip")).unwrap(), "已有文件".as_bytes());
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 3);
}

#[test]
fn validates_packet_identity_and_entire_file_before_publishing() {
    let now = Instant::now();
    let mut bytes = packet::encode(b"valid", b"wrong digest", [0; 32], 0);
    let mut rx = Receiver::new();
    assert_eq!(
        rx.ingest(gray(&matrix::encode(&bytes)), now).unwrap(),
        Update::Complete
    );
    let Err(error @ Error::Integrity) = rx.verify(&Cancellation::new()) else {
        panic!("摘要不匹配必须报告完整性错误");
    };
    assert!(error.to_string().contains("完整性校验"));
    assert!(std::error::Error::source(&error).is_none());
    bytes[4..8].copy_from_slice(&100_000_001_u32.to_le_bytes());
    packet::seal(&mut bytes);
    let mut rx = Receiver::new();
    assert!(matches!(
        rx.ingest(gray(&matrix::encode(&bytes)), now),
        Err(Error::InvalidLength)
    ));
    assert!(rx.progress(now).is_none());
    // 只重编码矩阵的纠错数据，不更新包校验值；长度改成恰好允许的 100 MB。
    bytes[4] ^= 1;
    assert_eq!(
        rx.ingest(gray(&matrix::encode(&bytes)), now).unwrap(),
        Update::Unreadable
    );
    assert!(rx.progress(now).is_none());
    bytes[4..8].copy_from_slice(&0_u32.to_le_bytes());
    bytes[8..12].copy_from_slice(&1_u32.to_le_bytes());
    packet::seal(&mut bytes);
    assert_eq!(
        rx.ingest(gray(&matrix::encode(&bytes)), now).unwrap(),
        Update::Unreadable
    );
    assert!(rx.progress(now).is_none());
    let Err(error @ Error::Incomplete) = rx.verify(&Cancellation::new()) else {
        panic!("越界帧不得占用文件分片");
    };
    assert!(error.to_string().contains("未接收完整"));
}

#[test]
fn preserves_a_long_utf8_name_and_reassembles_its_multiple_frames() {
    // 255 个 UTF-16 单元，每个单元均占 3 个 UTF-8 字节。
    let name = "界".repeat(255);
    let length = PAYLOAD_BYTES + 17;
    let sender = Sender::new(name.as_bytes(), fixture(length)).unwrap();
    let mut rx = Receiver::new();
    let now = Instant::now();
    assert_eq!(sender.frame_count(), 2);
    assert_eq!(
        rx.ingest(gray(&sender.frame(1).unwrap()), now).unwrap(),
        Update::Received
    );
    assert_eq!(rx.progress(now).unwrap().name, name);
    assert_eq!(
        rx.ingest(gray(&sender.frame(0).unwrap()), now).unwrap(),
        Update::Complete
    );
    assert_eq!(rx.progress(now).unwrap().received, length);
    let stop = Cancellation::new();
    let verified = rx.verify(&stop).unwrap();
    if cfg!(windows) {
        let directory = tempfile::tempdir().unwrap();
        let saved = verified.save(directory.path(), &stop).unwrap();
        assert_eq!(saved.file_name(), Some(OsStr::new(&name)));
        assert_eq!(fs::read(saved).unwrap(), fixture(length));
    }

    let too_long = name + "界";
    assert!(matches!(
        Sender::new(too_long.as_bytes(), Vec::new()),
        Err(Error::UnsafeName)
    ));
}

#[test]
fn rejects_unsafe_basename_without_locking_receiver() {
    let now = Instant::now();
    for name in ["../path.bin", "folder\\path.bin", "C:stream", "CoM¹.txt", "NUL .zip", "x. ", ".", "bad\0name"] {
        let mut rx = Receiver::new();
        let bytes = packet::encode(name.as_bytes(), b"", Sha256::digest([]).into(), 0);
        assert!(matches!(rx.ingest_packet(&bytes, now), Err(Error::UnsafeName)), "{name}");
        assert!(rx.progress(now).is_none());
    }
}

#[test]
fn invalid_utf8_filename_does_not_prevent_receiving_and_saving_the_next_valid_file() {
    let now = Instant::now();
    let mut rx = Receiver::new();
    let invalid = Sender::new(b"broken-\xff.bin", b"bad".to_vec()).unwrap();
    assert!(matches!(
        rx.ingest(gray(&invalid.frame(0).unwrap()), now),
        Err(Error::UnsafeName)
    ));
    assert!(rx.progress(now).is_none());

    let sender = Sender::new("完好.bin".as_bytes(), b"valid".to_vec()).unwrap();
    assert_eq!(
        rx.ingest(gray(&sender.frame(0).unwrap()), now).unwrap(),
        Update::Complete
    );
    let stop = Cancellation::new();
    let directory = tempfile::tempdir().unwrap();
    let saved = rx
        .verify(&stop)
        .unwrap()
        .save(directory.path(), &stop)
        .unwrap();
    assert_eq!(saved, directory.path().join("完好.bin"));
    assert_eq!(fs::read(saved).unwrap(), b"valid");
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn cancellation_prevents_publication_and_retains_existing_files() {
    let mut rx = Receiver::new();
    let now = Instant::now();
    let bytes = packet::encode(b"empty", b"", Sha256::digest([]).into(), 0);
    assert_eq!(rx.ingest_packet(&bytes, now).unwrap(), Update::Complete);
    let stop = Cancellation::new();
    let directory = tempfile::tempdir().unwrap();
    let existing = directory.path().join("empty");
    fs::write(&existing, b"keep").unwrap();
    let verified = rx.verify(&stop).unwrap();
    assert!(stop.cancel());
    assert!(stop.is_cancelled());
    let error = verified.save(directory.path(), &stop).unwrap_err();
    assert!(matches!(error, Error::Cancelled));
    assert_eq!(error.to_string(), "已停止");
    assert_eq!(fs::read(existing).unwrap(), b"keep");
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    assert!(matches!(Receiver::new().verify(&stop), Err(Error::Cancelled)));
}

#[test]
fn save_failure_does_not_replace_the_existing_path() {
    let mut rx = Receiver::new();
    let bytes = packet::encode(b"new", b"", Sha256::digest([]).into(), 0);
    assert_eq!(rx.ingest_packet(&bytes, Instant::now()).unwrap(), Update::Complete);
    let stop = Cancellation::new();
    let directory = tempfile::tempdir().unwrap();
    let obstructed = directory.path().join("视觉传输");
    fs::write(&obstructed, b"existing").unwrap();
    let verified = rx.verify(&stop).unwrap();
    let error = verified.save(&obstructed, &stop).unwrap_err();
    assert!(matches!(error, Error::Save(_)));
    assert!(error.to_string().contains("无法保存接收文件"));
    assert!(std::error::Error::source(&error).is_some());
    assert_eq!(fs::read(obstructed).unwrap(), b"existing");
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn collision_suffix_preserves_unicode_boundaries_and_extension() {
    let original_name = format!("{}xx.txt", "界".repeat(83));
    let directory = tempfile::tempdir().unwrap();
    let original = directory.path().join(&original_name);
    fs::write(&original, b"old data").unwrap();

    let data = b"new data";
    let sender = Sender::new(original_name.as_bytes(), data.to_vec()).unwrap();
    let mut rx = Receiver::new();
    assert_eq!(rx.ingest(gray(&sender.frame(0).unwrap()), Instant::now()).unwrap(), Update::Complete);
    let stop = Cancellation::new();
    let published = rx.verify(&stop).unwrap().save(directory.path(), &stop).unwrap();

    let expected = if cfg!(windows) {
        format!("{}xx (1).txt", "界".repeat(83))
    } else {
        format!("{} (1).txt", "界".repeat(82))
    };
    assert_eq!(published.file_name(), Some(OsStr::new(&expected)));
    assert_eq!(fs::read(published).unwrap(), data);
    assert_eq!(fs::read(original).unwrap(), b"old data");
}

#[test]
fn collision_at_the_component_limit_never_splits_a_unicode_scalar() {
    let prefix = "x".repeat(246);
    let original_name = format!("{prefix}𠮷.txt");
    let directory = tempfile::tempdir().unwrap();
    let original = directory.path().join(&original_name);
    fs::write(&original, b"existing").unwrap();
    let sender = Sender::new(original_name.as_bytes(), b"replacement".to_vec()).unwrap();
    let mut receiver = Receiver::new();
    assert_eq!(
        receiver.ingest(gray(&sender.frame(0).unwrap()), Instant::now()).unwrap(),
        Update::Complete
    );
    let stop = Cancellation::new();
    let path = receiver.verify(&stop).unwrap().save(directory.path(), &stop).unwrap();
    let expected = format!("{prefix} (1).txt");
    assert_eq!(path.file_name(), Some(OsStr::new(&expected)));
    assert_eq!(fs::read(path).unwrap(), b"replacement");
    assert_eq!(fs::read(original).unwrap(), b"existing");
}

#[test]
fn cleanup_reports_a_residue_instead_of_claiming_a_clean_stop() {
    use super::save::finish_save;
    use std::io;

    let directory = tempfile::tempdir().unwrap();
    let residue = directory.path().join("12345678.TMP");
    fs::write(&residue, b"partial").unwrap();
    let result: Result<(), Error> = finish_save(Err(Error::Cancelled), &residue, || {
        Err(io::ErrorKind::PermissionDenied.into())
    });
    let error = result.unwrap_err();
    assert!(error.to_string().contains("已停止"));
    assert!(error.to_string().contains("可能残留"));
    let Error::Cleanup { path, error, cause } = error else {
        panic!("清理失败不能当作普通取消");
    };
    assert_eq!(path, residue);
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(matches!(cause.as_deref(), Some(Error::Cancelled)));
    assert_eq!(fs::read(residue).unwrap(), b"partial");
}

#[test]
fn command_input_only_accepts_one_absolute_readable_regular_file_within_limit() {
    assert!(matches!(Sender::from_args([] as [&str; 0]), Err(Error::Arguments)));
    assert!(matches!(Sender::from_args(["a", "b"]), Err(Error::Arguments)));
    let Err(error @ Error::AbsolutePathRequired) = Sender::from_args(["relative"]) else {
        panic!("相对路径不得进入播放");
    };
    assert!(error.to_string().contains("绝对路径"));
    let directory = tempfile::tempdir().unwrap();
    assert!(matches!(Sender::from_args([directory.path()]), Err(Error::NotRegularFile)));
    let path = directory.path().join("empty.bin");
    let Err(error @ Error::Read(_)) = Sender::from_args([&path]) else {
        panic!("不存在的源路径必须报告读取错误");
    };
    assert!(error.to_string().contains("无法读取原文件"));
    let source = std::error::Error::source(&error).unwrap();
    assert_eq!(source.downcast_ref::<std::io::Error>().unwrap().kind(), std::io::ErrorKind::NotFound);
    let file = fs::File::create(&path).unwrap();
    file.set_len(MAX_FILE_BYTES as u64 + 1).unwrap();
    assert!(matches!(Sender::from_args([&path]), Err(Error::InvalidLength)));
    file.set_len(0).unwrap();
    let from_args = Sender::from_args([&path]).unwrap();
    assert_eq!(from_args.frame_count(), 1);
    assert!(from_args.frame(1).is_none());
    let mut rx = Receiver::new();
    let now = Instant::now();
    assert_eq!(rx.ingest(gray(&from_args.frame(0).unwrap()), now).unwrap(), Update::Complete);
    let stop = Cancellation::new();
    let saved = rx.verify(&stop).unwrap().save(&directory.path().join("视觉传输"), &stop).unwrap();
    assert!(fs::read(saved).unwrap().is_empty());
}

#[test]
fn matrix_matches_independent_linux_sender_vectors() {
    // Linux C 发送端独立生成的 VFT1 单元（每格存 0..3）的已知摘要。
    let fixtures: [(&[u8], Vec<u8>, usize, &str); 3] = [
        (b"empty.bin", Vec::new(), 0, "99520d55a25e8e81be973eeac2abb56fea62a58a740d0333df6a02c1562d65b6"),
        ("中文.bin".as_bytes(), fixture(8097), 0, "0f459c609f04ea13f3cd676505241e4eea4ffb6e08b2a888195ac45bd24f734f"),
        ("中文.bin".as_bytes(), fixture(8097), 1, "f8ce5f6ae8e8f2308f5c3abdaca424ac6fb3d787f0e60d1f99cec0af5963c322"),
    ];
    for (name, payload, index, expected) in fixtures {
        let mut matrix = Sender::new(name, payload).unwrap().frame(index).unwrap();
        for value in &mut matrix {
            *value /= 85;
        }
        let digest = Sha256::digest(matrix);
        let expected: Vec<u8> = expected.as_bytes().chunks_exact(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect();
        assert_eq!(digest.as_slice(), expected);
    }
}
