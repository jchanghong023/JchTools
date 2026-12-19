use std::cell::Cell;

use super::*;

struct ClipboardFixture {
    sequence: Cell<u32>,
    formats: Formats,
    busy: bool,
    text: &'static str,
}

impl ClipboardFixture {
    fn read(&self, expected: u32, after_read: impl FnOnce()) -> Read {
        stable_read(
            expected,
            || self.sequence.get(),
            || {
                let result = if self.busy {
                    Read::Busy
                } else {
                    match self.formats.select() {
                        Ok(Format::Text) => Payload::Text(self.text.to_owned()).into_read(),
                        Ok(Format::Image) => Payload::Image(ImageData {
                            width: 1,
                            height: 1,
                            bytes: (&[1, 2, 3, 4][..]).into(),
                        })
                        .into_read(),
                        Err(reason) => Read::Skipped(reason),
                    }
                };
                after_read();
                result
            },
        )
    }
}

fn text_fixture() -> ClipboardFixture {
    ClipboardFixture {
        sequence: Cell::new(42),
        formats: Formats {
            text: true,
            ..Formats::default()
        },
        busy: false,
        text: " 文本\r\n  ",
    }
}

#[test]
fn only_latest_plain_text_is_eligible_and_whitespace_is_not_empty() {
    let fixture = text_fixture();
    assert!(
        matches!(fixture.read(42, || {}), Read::Payload(Payload::Text(text)) if text == " 文本\r\n  ")
    );
    assert!(matches!(
        fixture.read(41, || panic!("must not read a superseded event")),
        Read::Stale
    ));
}

#[test]
fn last_update_is_rejected_when_it_contains_both_text_and_bitmap_or_file_formats() {
    let mut fixture = text_fixture();
    fixture.formats.image = true;
    assert!(matches!(fixture.read(42, || {}), Read::Skipped(MIXED)));
    fixture.formats.files = true;
    assert!(matches!(fixture.read(42, || {}), Read::Skipped(FILE_LIST)));
    fixture.formats.text = false;
    assert!(matches!(fixture.read(42, || {}), Read::Skipped(FILE_LIST)));
    fixture.formats.files = false;
    assert!(
        matches!(fixture.read(42, || {}), Read::Payload(Payload::Image(image)) if image.bytes.as_ref() == [1, 2, 3, 4])
    );
}

#[test]
fn a_new_update_invalidates_a_read_even_when_the_clipboard_was_busy() {
    let mut fixture = text_fixture();
    assert!(matches!(
        fixture.read(42, || fixture.sequence.set(43)),
        Read::Stale
    ));
    fixture.busy = true;
    assert!(matches!(fixture.read(43, || {}), Read::Busy));
    assert!(matches!(
        fixture.read(43, || fixture.sequence.set(44)),
        Read::Stale
    ));
}

#[test]
fn empty_and_unsupported_contents_do_not_select_a_payload() {
    let mut fixture = text_fixture();
    fixture.formats.text = false;
    assert!(matches!(
        fixture.read(42, || {}),
        Read::Skipped(UNSUPPORTED)
    ));
    fixture.formats.empty = true;
    assert!(matches!(fixture.read(42, || {}), Read::Skipped(EMPTY)));
    fixture.formats.text = true;
    fixture.formats.empty = false;
    fixture.text = "";
    assert!(matches!(fixture.read(42, || {}), Read::Skipped(EMPTY)));
}
