use super::{archive_oracle_with, detect_extension, detect_extension_with, zip_extension, Control};
use crate::process::CapturedOutput;
use std::fs;
use std::io::{Cursor, Write as _};
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt as _;
#[cfg(windows)]
use std::os::windows::process::ExitStatusExt as _;
use std::process::ExitStatus;

const RAR5: &[u8] = b"Rar!\x1a\x07\x01\0";

fn rar5_header(archive: &mut Vec<u8>, fields: &[u8]) {
    // The external reader checks CRC; this test supplies the local TLV probe with the
    // same framing but treats the external reader's verdict as a separate boundary.
    archive.extend([0; 4]);
    archive.push(u8::try_from(fields.len()).unwrap());
    archive.extend(fields);
}

#[test]
fn rar5_requires_bounded_header_extra_fields_before_requesting_external_verdict() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("payload.bin");
    let ctl = Control::default();
    let mut valid = RAR5.to_vec();
    rar5_header(&mut valid, &[2, 3, 4, 2, 1, 7, 1, 2]);
    valid.extend([8, 9]); // two bytes of data after the extra area
    rar5_header(&mut valid, &[5, 0]);
    fs::write(&file, valid).unwrap();
    assert_eq!(
        detect_extension_with(&file, &ctl, |_, _, _, _| Ok(true)).unwrap(),
        Some("rar")
    );
    assert_eq!(
        detect_extension_with(&file, &ctl, |_, _, _, _| Ok(false)).unwrap(),
        None
    );
    for fields in [
        &[2, 1, 5, 1, 1][..],   // extra area larger than header
        &[2, 1, 1, 0],          // empty TLV
        &[2, 1, 2, 2, 1],       // TLV extends beyond the extra area
        &[2, 1, 2, 1, 0],       // zero TLV type
        &[2, 1, 3, 1, 0x81, 1], // encoded type crosses its record
        &[2, 2, 127],           // data ends beyond the file
        &[2, 0],                // missing end header
    ] {
        let mut archive = RAR5.to_vec();
        rar5_header(&mut archive, fields);
        fs::write(&file, archive).unwrap();
        assert_eq!(
            detect_extension_with(&file, &ctl, |_, _, _, _| panic!(
                "invalid RAR5 TLV reached external reader: {fields:?}"
            ))
            .unwrap(),
            None
        );
    }
    for size in [&[0x80, 0x80, 0x80, 1][..], &[0xff; 10], &[0x7f], &[0x80]] {
        let archive = [RAR5, &[0; 4], size].concat();
        fs::write(&file, archive).unwrap();
        assert_eq!(
            detect_extension_with(&file, &ctl, |_, _, _, _| panic!(
                "invalid size reached external reader"
            ))
            .unwrap(),
            None
        );
    }
}

#[test]
fn archive_signatures_require_complete_matching_listing() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("archive.bin");
    let executable = directory.path().join("unused-engine.exe");
    let control = Control::default();
    for (magic, extension, reported) in [
        (&b"7z\xbc\xaf\x27\x1c"[..], "7z", "7Z"),
        (&b"Rar!\x1a\x07\0"[..], "rar", "RaR"),
    ] {
        fs::write(&file, magic).unwrap();
        for (success, stdout_truncated, stderr_truncated, text, accepted) in [
            (true, false, false, format!("Banner\r\n--\r\nPath = archive.bin\r\nType = {reported}\r\n----------\r\nType = member"), true),
            (true, false, false, format!("--\nType = {reported}\n\nType = unrelated"), true),
            (true, false, false, format!("--\nType = {reported}\nType = {reported}"), false),
            (true, false, false, format!("Type = {reported}"), false),
            (true, false, false, "--\nType = Zip".into(), false),
            (true, false, false, format!("--\n----------\nType = {reported}"), false),
            (false, false, false, format!("--\nType = {reported}"), false),
            (true, true, false, format!("--\nType = {reported}"), false),
            (true, false, true, format!("--\nType = {reported}"), false),
        ] {
            let status = if success { ExitStatus::from_raw(0) } else { ExitStatus::from_raw(256) };
            let detected = detect_extension_with(&file, &control, |path, ctl, format, expected| {
                archive_oracle_with(path, ctl, format, expected, || Ok(executable.clone()), |_, _, _, _| Ok(CapturedOutput {
                    status,
                    stdout: text.into_bytes(),
                    stderr: Vec::new(),
                    stdout_truncated,
                    stderr_truncated,
                }))
            }).unwrap();
            assert_eq!(detected, accepted.then_some(extension));
        }
    }
    let classify = |capture_result: anyhow::Result<CapturedOutput>, ctl: &Control| {
        archive_oracle_with(
            &file,
            ctl,
            "-t7z",
            "7z",
            || Ok(executable.clone()),
            |_, _, _, _| capture_result,
        )
    };
    assert!(!classify(
        Ok(CapturedOutput {
            status: ExitStatus::from_raw(0),
            stdout: b"--\nType = 7z\n\xff".to_vec(),
            stderr: Vec::new(),
            stdout_truncated: false,
            stderr_truncated: false,
        }),
        &control
    )
    .unwrap());
    assert!(!archive_oracle_with(
        &file,
        &control,
        "-t7z",
        "7z",
        || anyhow::bail!("engine unavailable"),
        |_, _, _, _| panic!("no engine")
    )
    .unwrap());
    assert!(!classify(Err(anyhow::anyhow!("timeout")), &control).unwrap());
    control.cancel();
    assert!(classify(Err(anyhow::anyhow!("interrupted")), &control)
        .unwrap_err()
        .to_string()
        .contains("取消"));
}

fn zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for &(name, data) in entries {
        writer
            .start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(data).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn check_zip(entries: &[(&str, &[u8])], expected: Option<&str>) {
    let encoded = zip_bytes(entries);
    let length = u64::try_from(encoded.len()).unwrap();
    let archive = zip::ZipArchive::new(Cursor::new(encoded)).unwrap();
    assert_eq!(zip_extension(archive, length), expected);
}

#[test]
fn opendocument_requires_matching_mime_content_and_well_formed_xml_encoding() {
    let content = r#"<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"/>"#;
    for (kind, extension, little) in [
        ("text", "odt", true),
        ("spreadsheet", "ods", false),
        ("presentation", "odp", false),
    ] {
        let mime = format!("application/vnd.oasis.opendocument.{kind}");
        let mut encoded = if little {
            vec![0xff, 0xfe]
        } else {
            vec![0xfe, 0xff]
        };
        encoded.extend(content.encode_utf16().flat_map(|word| {
            if little {
                word.to_le_bytes()
            } else {
                word.to_be_bytes()
            }
        }));
        check_zip(
            &[("mimetype", mime.as_bytes()), ("content.xml", &encoded)],
            Some(extension),
        );
        encoded.pop();
        check_zip(
            &[("mimetype", mime.as_bytes()), ("content.xml", &encoded)],
            None,
        );
        check_zip(
            &[
                ("mimetype", mime.as_bytes()),
                ("content.xml", b"<unrelated/>"),
            ],
            None,
        );
    }
    check_zip(
        &[
            ("mimetype", b"application/unknown"),
            ("content.xml", content.as_bytes()),
        ],
        None,
    );
    check_zip(
        &[
            ("mimetype", b"application/vnd.oasis.opendocument.text"),
            ("content.xml", &[0xff, 0xfe, 0, 0xd8]),
        ],
        None,
    );
}

#[test]
fn epub_requires_container_reference_and_package_root() {
    let media = b"application/epub+zip";
    let package = br#"<package xmlns="http://www.idpf.org/2007/opf"/>"#;
    let container = br#"<container xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#;
    for (root, member, body, expected) in [
        (
            &container[..],
            "OEBPS/content.opf",
            &package[..],
            Some("epub"),
        ),
        (container, "OTHER/content.opf", package, None),
        (container, "OEBPS/content.opf", b"<package/>", None),
        (container, "OEBPS/content.opf", b"\xff", None),
        (b"<container/>", "OEBPS/content.opf", package, None),
    ] {
        check_zip(
            &[
                ("mimetype", media),
                ("META-INF/container.xml", root),
                (member, body),
            ],
            expected,
        );
    }
}

#[test]
fn ooxml_content_type_must_describe_the_linked_main_xml() {
    let relations = br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="r1" Type="http://purl.oclc.org/ooxml/officeDocument/relationships/officeDocument" Target="main.xml"/></Relationships>"#;
    for (mime, family, root, extension) in [
        (
            "openxmlformats-officedocument.spreadsheetml.sheet.main+xml",
            "spreadsheetml",
            "workbook",
            "xlsx",
        ),
        (
            "ms-excel.sheet.macroEnabled.main+xml",
            "spreadsheetml",
            "workbook",
            "xlsm",
        ),
        (
            "openxmlformats-officedocument.presentationml.presentation.main+xml",
            "presentationml",
            "presentation",
            "pptx",
        ),
        (
            "ms-powerpoint.presentation.macroEnabled.main+xml",
            "presentationml",
            "presentation",
            "pptm",
        ),
        (
            "ms-word.document.macroEnabled.main+xml",
            "wordprocessingml",
            "document",
            "docm",
        ),
    ] {
        let types = format!(
            r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/irrelevant.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/><Override PartName="/other.xml" ContentType="application/xml"/><Override PartName="/main.xml" ContentType="application/vnd.{mime}"/></Types>"#
        );
        let xml = format!(r#"<{root} xmlns="http://purl.oclc.org/ooxml/{family}/main"/>"#);
        let probe = |types: &[u8], rels: &[u8], body: &[u8], expected| {
            check_zip(
                &[
                    ("[Content_Types].xml", types),
                    ("_rels/.rels", rels),
                    ("main.xml", body),
                ],
                expected,
            )
        };
        probe(types.as_bytes(), relations, xml.as_bytes(), Some(extension));
        let unsupported = types.replace("/other.xml", "/MAIN.xml");
        probe(unsupported.as_bytes(), relations, xml.as_bytes(), None);
        probe(types.as_bytes(), relations, b"<unrelated/>", None);
        probe(types.as_bytes(), b"<Relationships/>", xml.as_bytes(), None);
        probe(b"<Types/>", relations, xml.as_bytes(), None);
        let duplicate_relation = String::from_utf8_lossy(relations).replace("</Relationships>", r#"<Relationship Id="r2" Type="http://purl.oclc.org/ooxml/officeDocument/relationships/officeDocument" Target="other.xml"/></Relationships>"#);
        probe(
            types.as_bytes(),
            duplicate_relation.as_bytes(),
            xml.as_bytes(),
            None,
        );
        let conflict = match extension {
            "xlsx" => "ms-excel.sheet.macroEnabled.main+xml",
            "xlsm" => "openxmlformats-officedocument.spreadsheetml.sheet.main+xml",
            "pptx" => "ms-powerpoint.presentation.macroEnabled.main+xml",
            "pptm" => "openxmlformats-officedocument.presentationml.presentation.main+xml",
            _ => "openxmlformats-officedocument.wordprocessingml.document.main+xml",
        };
        let conflicting_types = types.replace("</Types>", &format!(r#"<Override PartName="/main.xml" ContentType="application/vnd.{conflict}"/></Types>"#));
        probe(
            conflicting_types.as_bytes(),
            relations,
            xml.as_bytes(),
            None,
        );
    }
}

#[test]
fn zip_directory_does_not_override_local_member_bounds() {
    let valid = zip_bytes(&[("payload.bin", b"payload")]);
    let archive = zip::ZipArchive::new(Cursor::new(&valid)).unwrap();
    assert_eq!(
        zip_extension(archive, 16),
        None,
        "member data extends past the observed file boundary"
    );
    let mut invalid = valid;
    invalid[0] ^= 1;
    let length = u64::try_from(invalid.len()).unwrap();
    let detected = zip::ZipArchive::new(Cursor::new(invalid))
        .ok()
        .and_then(|archive| zip_extension(archive, length));
    assert_eq!(
        detected, None,
        "valid central directory cannot replace a corrupt local header"
    );
}

#[test]
fn wav_extensible_requires_compatible_sample_layout_and_complete_chunks() {
    let mut format = vec![
        0xfe, 0xff, // extensible PCM
        2, 0, // channels
        0x40, 0x1f, 0, 0, // sample rate
        0, 0x7d, 0, 0, // byte rate
        4, 0, // alignment
        16, 0, // sample width
        22, 0, // cbSize
        16, 0, // valid bits
        3, 0, 0, 0, // channel mask
    ];
    format.extend([
        1, 0, 0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71,
    ]);
    let wav = |chunks: &[(&[u8; 4], &[u8])]| {
        let mut data = b"RIFF\0\0\0\0WAVE".to_vec();
        for &(name, samples) in chunks {
            data.extend(name);
            data.extend(u32::try_from(samples.len()).unwrap().to_le_bytes());
            data.extend(samples);
            if samples.len() % 2 != 0 {
                data.push(0);
            }
        }
        let size = u32::try_from(data.len() - 8).unwrap();
        data[4..8].copy_from_slice(&size.to_le_bytes());
        data
    };
    let validates = |data: Vec<u8>| {
        let length = u64::try_from(data.len()).unwrap();
        super::valid_wav(&mut Cursor::new(data), length).unwrap()
    };
    assert!(validates(wav(&[
        (b"fmt ", &format),
        (b"JUNK", &[42]),
        (b"data", &[0; 4])
    ])));
    // 单声道 Microsoft ADPCM，每块 256 字节，含 500 个采样和七组预测系数声明。
    let mut adpcm = vec![
        2, 0, 1, 0, 0x40, 0x1f, 0, 0, 0, 0x10, 0, 0, 0, 1, 4, 0, 32, 0, 0xf4, 1, 7, 0,
    ];
    for coefficient in [
        256i16, 0, 512, -256, 0, 0, 192, 64, 240, 0, 460, -208, 392, -232,
    ] {
        adpcm.extend(coefficient.to_le_bytes());
    }
    let check_adpcm = |fmt: &[u8]| {
        validates(wav(&[
            (b"fmt ", fmt),
            (b"fact", &500u32.to_le_bytes()),
            (b"data", &[0; 256]),
        ]))
    };
    assert!(check_adpcm(&adpcm));
    assert!(!check_adpcm(&adpcm[..16]));
    assert!(!check_adpcm(&adpcm[..48]));
    for (offset, byte) in [(14, 16), (18, 0), (20, 8), (23, 0), (0, 0x99)] {
        let mut bad = adpcm.clone();
        bad[offset] = byte;
        assert!(!check_adpcm(&bad));
    }
    assert!(!validates(wav(&[
        (b"fmt ", &format),
        (b"fmt ", &adpcm),
        (b"data", &[0; 256]),
    ])));
    for (offset, byte) in [
        (4, 0),
        (2, 0),
        (12, 0),
        (16, 21),
        (18, 17),
        (20, 1),
        (24, 2),
    ] {
        let mut bad = format.clone();
        bad[offset] = byte;
        assert!(
            !validates(wav(&[(b"fmt ", &bad), (b"data", &[0; 4])])),
            "invalid byte {offset}"
        );
    }
    assert!(!validates(wav(&[
        (b"fmt ", &format[..39]),
        (b"data", &[0; 4])
    ])));
    assert!(!validates(wav(&[
        (b"fmt ", &format[..15]),
        (b"data", &[0; 4])
    ])));
    assert!(!validates(wav(&[(b"data", &[0; 4]), (b"fmt ", &format)])));
    let mut incomplete_tail = wav(&[(b"fmt ", &format), (b"data", &[0; 4])]);
    incomplete_tail.pop();
    assert!(!validates(incomplete_tail));
}

#[test]
fn signature_probe_reports_body_io_failure_not_an_unknown_type() {
    use std::io::{self, Read, Seek, SeekFrom};

    struct BrokenBody(Cursor<Vec<u8>>);
    impl Read for BrokenBody {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let remaining = usize::try_from(32u64.saturating_sub(self.0.position())).unwrap();
            if remaining == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "body unavailable",
                ));
            }
            let len = buf.len().min(remaining);
            self.0.read(&mut buf[..len])
        }
    }
    impl Seek for BrokenBody {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.0.seek(pos)
        }
    }

    let mut png = Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 2)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    let length = png.get_ref().len() as u64;
    png.set_position(0);
    let error = super::probe_signature(BrokenBody(png), length, &Control::default(), |_, _| {
        panic!("PNG should not invoke the archive engine")
    })
    .unwrap_err();
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::PermissionDenied
    );
}

#[test]
fn zip_container_markers_do_not_authorize_generic_zip_renaming() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("unknown.bin");
    for (member, expected) in [
        ("META-INF/MANIFEST.MF", None),
        ("notes/readme.txt", Some("zip")),
    ] {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file(member, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"Manifest-Version: 1.0\r\n\r\n").unwrap();
        fs::write(&file, writer.finish().unwrap().into_inner()).unwrap();
        assert_eq!(
            detect_extension(&file, &Control::default()).unwrap(),
            expected
        );
    }
}

#[test]
fn public_signature_probe_reads_real_small_images_pdf_zip_and_wav() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("wrong.bin");
    let probe = |data: &[u8], expected| {
        fs::write(&file, data).unwrap();
        assert_eq!(
            detect_extension(&file, &Control::default()).unwrap(),
            expected
        );
    };
    let image =
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(2, 3, image::Rgb([1, 2, 3])));
    for (format, extension) in [
        (image::ImageFormat::Png, "png"),
        (image::ImageFormat::Jpeg, "jpg"),
        (image::ImageFormat::Gif, "gif"),
        (image::ImageFormat::Bmp, "bmp"),
        (image::ImageFormat::Tiff, "tif"),
    ] {
        let mut data = Cursor::new(Vec::new());
        image.write_to(&mut data, format).unwrap();
        let data = data.into_inner();
        probe(&data, Some(extension));
        probe(&data[..8], None);
    }
    probe(&zip_bytes(&[("note.txt", b"note")]), Some("zip"));
    probe(b"PK\x03\x04", None);
    probe(b"unrecognized input", None);
    probe(b"RIFF\x26\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\x02\0\0\0\0\0", Some("wav"));
    probe(b"%PDF-1.5\n", None);
    let mut document = lopdf::Document::with_version("1.5");
    let pages = document.add_object(
        lopdf::dictionary! {"Type" => "Pages", "Kids" => Vec::<lopdf::Object>::new(), "Count" => 0},
    );
    let catalog = document.add_object(lopdf::dictionary! {"Type" => "Catalog", "Pages" => pages});
    document.trailer.set("Root", catalog);
    let mut pdf = Vec::new();
    document.save_to(&mut pdf).unwrap();
    probe(&pdf, Some("pdf"));
    document.trailer.remove(b"Root");
    pdf.clear();
    document.save_to(&mut pdf).unwrap();
    probe(&pdf, None);
}
