use std::io::{self, Read};

use arboard::ImageData;
use zip::ZipArchive;

use super::*;

const PIXELS: &[u8] = &[1, 23, 45, 67, 89, 101, 123, 255];

fn image_payload() -> Payload {
    Payload::Image(ImageData {
        width: 2,
        height: 1,
        bytes: PIXELS.into(),
    })
}

fn member(packet: &Packet, expected: &str) -> Vec<u8> {
    let mut zip = ZipArchive::new(File::open(packet.path()).unwrap()).unwrap();
    assert_eq!(zip.len(), 1);
    let mut member = zip.by_index(0).unwrap();
    assert_eq!(member.name().unwrap(), expected);
    assert_eq!(member.size(), packet.bytes);
    let mut bytes = Vec::new();
    member.read_to_end(&mut bytes).unwrap();
    bytes
}

#[test]
fn fixed_name_single_member_preserves_text_and_pixels_and_cleans_each_package() {
    let root = tempfile::tempdir().unwrap();
    let text = "  中文与 emoji ☀\r\n尾部空白\t  ";
    let text_packet = Packet::pack(Payload::Text(text.into()), root.path()).unwrap();
    let png_packet = Packet::pack(image_payload(), root.path()).unwrap();
    let text_path = text_packet.path().to_owned();
    let png_path = png_packet.path().to_owned();
    assert_eq!(
        text_path.file_name().unwrap(),
        "jchtools_red_clipboard_v1.zip"
    );
    assert_eq!(
        png_path.file_name().unwrap(),
        text_path.file_name().unwrap()
    );
    assert_ne!(text_path.parent(), png_path.parent());
    assert_eq!(text_packet.kind, ContentKind::Text);
    assert_eq!(png_packet.kind, ContentKind::Image);
    assert_eq!(member(&text_packet, "clipboard.md"), text.as_bytes());
    let png = image::load_from_memory_with_format(
        &member(&png_packet, "clipboard.png"),
        image::ImageFormat::Png,
    )
    .unwrap()
    .into_rgba8();
    assert_eq!(png.dimensions(), (2, 1));
    assert_eq!(png.as_raw().as_slice(), PIXELS);
    drop(text_packet);
    assert!(!text_path.parent().unwrap().exists());
    assert!(png_path.is_file());
    drop(png_packet);
    assert!(!png_path.parent().unwrap().exists());
}

#[test]
fn payload_limit_checks_utf8_and_complete_png_bytes_including_final_chunk() {
    let root = tempfile::tempdir().unwrap();
    let text = || Payload::Text("汉".to_owned());
    let packet = Packet::pack_with_limit(text(), root.path(), 3).unwrap();
    assert_eq!(member(&packet, "clipboard.md"), "汉".as_bytes());
    drop(packet);
    assert_eq!(
        Packet::pack_with_limit(text(), root.path(), 2)
            .err()
            .as_deref(),
        Some(OVERSIZE)
    );

    let packet = Packet::pack(image_payload(), root.path()).unwrap();
    let size = packet.bytes;
    drop(packet);
    let exact = Packet::pack_with_limit(image_payload(), root.path(), size).unwrap();
    assert_eq!(member(&exact, "clipboard.png").len() as u64, size);
    drop(exact);
    assert_eq!(
        Packet::pack_with_limit(image_payload(), root.path(), size - 1)
            .err()
            .as_deref(),
        Some(OVERSIZE)
    );
    assert!(root.path().read_dir().unwrap().next().is_none());
}

#[test]
fn invalid_image_dimensions_are_rejected_without_a_package() {
    let root = tempfile::tempdir().unwrap();
    for image in [
        ImageData {
            width: 0,
            height: 1,
            bytes: Vec::new().into(),
        },
        ImageData {
            width: 1,
            height: 0,
            bytes: Vec::new().into(),
        },
        // 2x1 期望 8 字节。
        ImageData {
            width: 2,
            height: 1,
            bytes: vec![1, 2, 3].into(),
        },
        ImageData {
            width: usize::MAX,
            height: 2,
            bytes: Vec::new().into(),
        },
    ] {
        assert_eq!(
            Packet::pack(Payload::Image(image), root.path())
                .err()
                .as_deref(),
            Some(INVALID_IMAGE)
        );
    }
    assert!(root.path().read_dir().unwrap().next().is_none());
}

#[test]
fn pack_into_a_file_root_reports_tempdir_failure() {
    let root = tempfile::tempdir().unwrap();
    let file_root = root.path().join("not-a-directory");
    std::fs::write(&file_root, b"x").unwrap();
    assert_eq!(
        Packet::pack(Payload::Text("正文".into()), &file_root)
            .err()
            .as_deref(),
        Some("无法创建剪贴板暂存目录")
    );
}

struct FailingWriter {
    kind: io::ErrorKind,
    raw: Option<i32>,
}

impl std::io::Write for FailingWriter {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(match self.raw {
            Some(code) => io::Error::from_raw_os_error(code),
            None => io::Error::new(self.kind, "synthetic writer failure"),
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn limited_writer_counts_bytes_and_remembers_non_interrupted_failures() {
    let mut sink: Vec<u8> = Vec::new();
    let mut writer = LimitedWriter {
        inner: &mut sink,
        limit: 3,
        bytes: 0,
        exceeded: false,
        io_failed: None,
    };
    writer.write_all(b"ab").unwrap();
    assert_eq!(writer.bytes, 2);
    let error = writer.write_all(b"cd").unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
    assert!(writer.exceeded);
    // 超限在写入内层之前被拒绝，不记为底层 I/O 失败。
    assert!(writer.io_failed.is_none());
    writer.flush().unwrap();

    let mut writer = LimitedWriter {
        inner: FailingWriter {
            kind: io::ErrorKind::Interrupted,
            raw: None,
        },
        limit: 64,
        bytes: 0,
        exceeded: false,
        io_failed: None,
    };
    assert_eq!(
        writer.write(b"x").unwrap_err().kind(),
        io::ErrorKind::Interrupted
    );
    assert!(writer.io_failed.is_none());

    let mut writer = LimitedWriter {
        inner: FailingWriter {
            kind: io::ErrorKind::Other,
            raw: Some(5),
        },
        limit: 64,
        bytes: 0,
        exceeded: false,
        io_failed: None,
    };
    assert!(writer.write(b"x").is_err());
    assert_eq!(writer.io_failed.unwrap().raw_os_error(), Some(5));

    let mut writer = LimitedWriter {
        inner: FailingWriter {
            kind: io::ErrorKind::InvalidData,
            raw: None,
        },
        limit: 64,
        bytes: 0,
        exceeded: false,
        io_failed: None,
    };
    assert!(writer.write(b"x").is_err());
    assert_eq!(writer.io_failed.unwrap().kind(), io::ErrorKind::InvalidData);
}

#[test]
fn pack_error_zip_maps_io_codes_and_discards_other_variants() {
    let io_error = PackError::zip(
        "finish_zip",
        "无法完成剪贴板 ZIP",
        ZipError::Io(io::Error::from_raw_os_error(5)),
    );
    assert_eq!(io_error.stage, "finish_zip");
    assert_eq!(io_error.reason, "无法完成剪贴板 ZIP");
    assert_eq!(io_error.code, Some(5));

    let other = PackError::zip(
        "zip_member",
        "无法创建剪贴板 ZIP 成员",
        ZipError::InvalidArchive("synthetic".into()),
    );
    assert_eq!(other.code, None);
}
