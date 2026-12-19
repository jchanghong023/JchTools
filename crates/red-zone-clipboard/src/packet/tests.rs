use std::io::Read;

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
