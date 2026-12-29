use std::cell::Cell;

use super::*;

pub(super) mod native;

use native::{Desktop, Tick, PNG};

#[test]
fn listener_only_forwards_changes_to_valid_new_sequences_and_stops_before_tail() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let notifications = Arc::clone(&seen);
    let (done, result) = mpsc::channel();
    let watch = Watch::start_with(
       move |event| notifications.lock().unwrap().push(event),
        move |operation, stop, ready, on_change| {
            let ((), desktop) = native::using(
                Desktop {
                    ticks: [
                        Tick::Unrelated,
                        Tick::Empty,
                        Tick::Update(1),
                        Tick::Update(0),
                        Tick::Update(42),
                        Tick::Update(42),
                        Tick::Update(43),
                        Tick::Stop,
                        Tick::Update(44),
                    ]
                    .into(),
                    ..Desktop::default()
                },
                || listen(operation, stop, ready, on_change),
            );
            done.send((desktop.dispatches, desktop.teardown, desktop.ticks.len()))
                .unwrap();
        },
    )
    .unwrap();
    drop(watch);
    let (dispatches, teardown, ignored) = result.try_recv().unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        [Event::Changed(42), Event::Changed(43)]
    );
    assert_eq!(dispatches, 1);
    assert_eq!(teardown, ["unsubscribe", "destroy"]);
    assert_eq!(ignored, 1);
}

#[test]
fn copy_during_subscription_is_not_absorbed_into_the_initial_baseline() {
    let (events, observed) = mpsc::channel();
    let watch = Watch::start_with(
        move |sequence| events.send(sequence).unwrap(),
        |operation, stop, ready, on_change| {
            native::using(
                Desktop {
                    copy_on_subscribe: Some(2),
                    ticks: [Tick::Update(2), Tick::Stop].into(),
                    ..Desktop::default()
                },
                || listen(operation, stop, ready, on_change),
            );
        },
    )
    .unwrap();
    drop(watch);
    assert_eq!(observed.try_iter().collect::<Vec<_>>(), [Event::Changed(2)]);
}

#[test]
fn submission_holds_clipboard_exclusively_until_the_callback_returns() {
    let (result, desktop) = native::using(Desktop::default(), || {
        hold_for_submission(|| {
            assert!(native::clipboard_is_open());
            Ok(17)
        })
    });
    assert_eq!(result.unwrap(), 17);
    assert_eq!((desktop.opens, desktop.closes), (1, 1));
    let (result, desktop) = native::using(
        Desktop { open_ok: false, ..Desktop::default() },
        || hold_for_submission::<()>(|| panic!("must not submit without the clipboard lock")),
    );
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::WouldBlock);
    assert_eq!(desktop.closes, 0);
}

#[test]
fn watch_reports_window_subscription_and_listener_startup_failures() {
    for (desktop, error, teardown) in [
        (
            Desktop {
                window_ok: false,
                ..Desktop::default()
            },
            "无法创建剪贴板监听窗口",
            vec![],
        ),
        (
            Desktop {
                listen_ok: false,
                ..Desktop::default()
            },
            "无法订阅当前会话的剪贴板更新",
            vec!["destroy"],
        ),
    ] {
        let (done, result) = mpsc::channel();
        let result_start = Watch::start_with(
            |_| panic!("startup failed"),
            move |id, stop, ready, on_change| {
                let ((), desktop) = native::using(desktop, || listen(id, stop, ready, on_change));
                done.send(desktop.teardown).unwrap();
            },
        );
        assert_eq!(result_start.err().unwrap(), error);
        assert_eq!(result.try_recv().unwrap(), teardown);
    }

    let result = Watch::start_with(|_| {}, |_, _, _, _| {});
    assert_eq!(result.err().unwrap(), "剪贴板监听线程启动时意外退出");
}

#[test]
fn watch_releases_subscription_on_message_loop_failure_and_quit() {
    for (tick, remove_ok, destroy_ok) in
        [(Tick::Quit, true, true), (Tick::FailedWait, false, false)]
    {
        let (done, result) = mpsc::channel();
        let (events, observed) = mpsc::channel();
        let watch = Watch::start_with(
            move |event| events.send(event).unwrap(),
            move |id, stop, ready, on_change| {
                let ((), desktop) = native::using(
                    Desktop {
                        ticks: [tick, Tick::Update(7)].into(),
                        remove_ok,
                        destroy_ok,
                        ..Desktop::default()
                    },
                    || listen(id, stop, ready, on_change),
                );
                done.send((desktop.teardown, desktop.ticks.len())).unwrap();
            },
        )
        .unwrap();
        drop(watch);
        assert_eq!(observed.try_iter().collect::<Vec<_>>(), [Event::Failed]);
        assert_eq!(
            result.try_recv().unwrap(),
            (vec!["unsubscribe", "destroy"], 1)
        );
    }
}

#[test]
fn native_read_preserves_plain_clipboard_text_and_closes_before_copying() {
    let (read, desktop) = native::using(
        Desktop {
            present_formats: vec![CF_UNICODETEXT],
            text: Ok("  当前正文\r\n尾随  ".into()),
            close_ok: false,
            ..Desktop::default()
        },
        || read_at(1),
    );
    assert!(matches!(read, Read::Payload(Payload::Text(text)) if text == "  当前正文\r\n尾随  "));
    assert_eq!(
        (desktop.opens, desktop.closes, desktop.transfers),
        (1, 1, 1)
    );
}

#[test]
fn native_read_never_transfers_file_lists_or_mixed_formats() {
    for (formats, reason) in [
        (vec![CF_HDROP, CF_UNICODETEXT, CF_DIB], FILE_LIST),
        (vec![PNG + 3, CF_DIBV5], FILE_LIST),
        (vec![CF_UNICODETEXT, CF_BITMAP], MIXED),
        (vec![], EMPTY),
        (vec![0xff], UNSUPPORTED),
    ] {
        let (read, desktop) = native::using(
            Desktop {
                present_formats: formats,
                ..Desktop::default()
            },
            || read_at(1),
        );
        assert!(matches!(read, Read::Skipped(message) if message == reason));
        assert_eq!((desktop.closes, desktop.transfers), (1, 0));
    }
}

#[test]
fn native_read_rejects_superseded_snapshots_at_each_boundary() {
    for (sequences, opens, transfers) in [
        (vec![2], 0, 0),          // Changed before the native clipboard opens.
        (vec![1, 2], 1, 0),       // Changed before the format check.
        (vec![1, 1, 2], 1, 0),    // Changed before the adapter reopens it.
        (vec![1, 1, 1, 2], 1, 1), // Changed after copying.
    ] {
        let (read, desktop) = native::using(
            Desktop {
                sequences: sequences.into(),
                present_formats: vec![CF_UNICODETEXT],
                text: Ok("不可上传的旧正文".into()),
                ..Desktop::default()
            },
            || read_at(1),
        );
        assert!(matches!(read, Read::Stale));
        assert_eq!(
            (desktop.opens, desktop.closes, desktop.transfers),
            (opens, opens, transfers)
        );
    }
}

#[test]
fn native_read_distinguishes_registration_occupied_and_unavailable_adapter() {
    let (read, desktop) = native::using(
        Desktop {
            registered: false,
            ..Desktop::default()
        },
        || {
            let formats = load_formats();
            assert!(formats.is_err());
            read_native_with(1, 1, formats.as_ref().map_err(|&code| code))
        },
    );
    assert!(matches!(read, Read::Skipped(UNREADABLE)));
    assert_eq!(desktop.opens, 0);

    let (read, desktop) = native::using(
        Desktop {
            open_ok: false,
            ..Desktop::default()
        },
        || read_at(1),
    );
    assert!(matches!(read, Read::Busy));
    assert_eq!((desktop.opens, desktop.closes), (1, 0));

    let (read, desktop) = native::using(
        Desktop {
            present_formats: vec![CF_UNICODETEXT],
            reopen: Err(Error::ClipboardOccupied),
            ..Desktop::default()
        },
        || read_at(1),
    );
    assert!(matches!(read, Read::Busy));
    assert_eq!((desktop.closes, desktop.transfers), (1, 0));

    let (read, desktop) = native::using(
        Desktop {
            present_formats: vec![CF_UNICODETEXT],
            text: Err(Error::ContentNotAvailable),
            ..Desktop::default()
        },
        || read_at(1),
    );
    assert!(matches!(read, Read::Skipped(UNREADABLE)));
    assert_eq!((desktop.closes, desktop.transfers), (1, 1));
}

#[test]
fn png_classification_drops_animation_and_releases_memory_even_on_bad_headers() {
    use image::{codecs::png::PngEncoder, ExtendedColorType, ImageEncoder as _};

    let pixels = [1, 2, 3, 4];
    let mut still = Vec::new();
    PngEncoder::new(&mut still)
        .write_image(&pixels, 1, 1, ExtendedColorType::Rgba8)
        .unwrap();
    let mut animated = still.clone();
    // APNG's animation control header (2 frames), immediately after IHDR.
    animated.splice(
        33..33,
        [
            0, 0, 0, 8, b'a', b'c', b'T', b'L', 0, 0, 0, 2, 0, 0, 0, 0, 243, 141, 147, 112,
        ],
    );

    let (read, desktop) = native::using(
        Desktop {
            present_formats: vec![PNG],
            png: Some(still.clone()),
            image: Ok(ImageData {
                width: 1,
                height: 1,
                bytes: pixels.to_vec().into(),
            }),
            ..Desktop::default()
        },
        || read_at(1),
    );
    assert!(matches!(read, Read::Payload(Payload::Image(image)) if image.bytes.as_ref() == pixels));
    assert_eq!(
        (desktop.png_unlocks, desktop.closes, desktop.transfers),
        (1, 1, 1)
    );

    for (png, lock, unlocks, reason) in [
        (Some(animated), true, 1, MULTI_IMAGE),
        (Some(b"invalid PNG".to_vec()), true, 1, UNREADABLE),
        (Some(Vec::new()), true, 0, UNREADABLE),
        (Some(still), false, 0, UNREADABLE),
        (None, true, 0, UNREADABLE),
    ] {
        let (read, desktop) = native::using(
            Desktop {
                present_formats: vec![PNG],
                png,
                png_lock_ok: lock,
                ..Desktop::default()
            },
            || read_at(1),
        );
        assert!(matches!(read, Read::Skipped(message) if message == reason));
        assert_eq!(
            (desktop.png_unlocks, desktop.closes, desktop.transfers),
            (unlocks, 1, 0)
        );
    }
}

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

#[test]
fn format_selection_precedence_covers_every_combination() {
    let name = |formats: &Formats| match formats.select() {
        Ok(Format::Text) => "text",
        Ok(Format::Image) => "image",
        Err(FILE_LIST) => "files",
        Err(MIXED) => "mixed",
        Err(EMPTY) => "empty",
        Err(UNSUPPORTED) => "unsupported",
        Err(other) => other,
    };
    for files in [false, true] {
        for text in [false, true] {
            for image in [false, true] {
                for empty in [false, true] {
                    let formats = Formats {
                        files,
                        text,
                        image,
                        empty,
                    };
                    let expected = if files {
                        "files"
                    } else if text && image {
                        "mixed"
                    } else if text {
                        "text"
                    } else if image {
                        "image"
                    } else if empty {
                        "empty"
                    } else {
                        "unsupported"
                    };
                    assert_eq!(
                        name(&formats),
                        expected,
                        "files={files} text={text} image={image} empty={empty}"
                    );
                }
            }
        }
    }
}

#[test]
fn payload_into_read_rejects_only_truly_empty_content() {
    assert!(matches!(
        Payload::Text(String::new()).into_read(),
        Read::Skipped(EMPTY)
    ));
    assert!(matches!(
        Payload::Text(" \t\r\n".into()).into_read(),
        Read::Payload(Payload::Text(text)) if text == " \t\r\n"
    ));
    for image in [
        ImageData {
            width: 0,
            height: 1,
            bytes: vec![1, 2, 3, 4].into(),
        },
        ImageData {
            width: 1,
            height: 0,
            bytes: vec![1, 2, 3, 4].into(),
        },
        ImageData {
            width: 1,
            height: 1,
            bytes: Vec::new().into(),
        },
    ] {
        assert!(matches!(
            Payload::Image(image).into_read(),
            Read::Skipped(EMPTY)
        ));
    }
    assert!(matches!(
        Payload::Image(ImageData {
            width: 1,
            height: 1,
            bytes: vec![0].into(),
        })
        .into_read(),
        Read::Payload(Payload::Image(_))
    ));
}

#[test]
fn stable_read_never_invokes_the_reader_for_stale_or_zero_sequences() {
    let called = Cell::new(false);
    assert!(matches!(
        stable_read(
            0,
            || 0,
            || {
                called.set(true);
                Read::Busy
            }
        ),
        Read::Stale
    ));
    assert!(!called.get());

    let sequence = Cell::new(9);
    assert!(matches!(
        stable_read(
            8,
            || sequence.get(),
            || {
                called.set(true);
                Read::Busy
            }
        ),
        Read::Stale
    ));
    assert!(!called.get());

    assert!(matches!(
        stable_read(
            9,
            || sequence.get(),
            || {
                called.set(true);
                sequence.set(10);
                Read::Busy
            }
        ),
        Read::Stale
    ));
    assert!(called.get());

    called.set(false);
    sequence.set(10);
    assert!(matches!(
        stable_read(
            10,
            || sequence.get(),
            || {
                called.set(true);
                Read::Busy
            }
        ),
        Read::Busy
    ));
    assert!(called.get());
}

#[test]
fn adapter_errors_map_occupied_to_busy_and_everything_else_to_skipped() {
    assert!(matches!(
        map_adapter_error(&Error::ClipboardOccupied, 1),
        Read::Busy
    ));
    for error in [
        Error::ContentNotAvailable,
        Error::ClipboardNotSupported,
        Error::ConversionFailure,
        Error::Unknown {
            description: "synthetic".into(),
        },
    ] {
        assert!(matches!(
            map_adapter_error(&error, 1),
            Read::Skipped(UNREADABLE)
        ));
    }
}
