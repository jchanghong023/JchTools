#![allow(clippy::unwrap_used)]
use super::*;
use std::cell::RefCell;

struct Snapshot {
    session: Option<(bool, i32)>,
    cursor: Option<(usize, POINT)>,
    owner: Option<u32>,
    parent_owner: u32,
    visibility: (bool, bool),
    disabled: usize,
    title: &'static str,
    image: Option<&'static str>,
    birth: u32,
    dimensions: Option<(i32, i32)>,
    post_error: Option<u32>,
    events: RefCell<Vec<(usize, u32, usize, isize)>>,
}
impl Default for Snapshot {
    fn default() -> Self {
        Self {
            session: Some((true, WTS_SESSIONSTATE_UNLOCK.cast_signed())),
            cursor: Some((2, POINT { x: 10, y: 20 })),
            owner: Some(0x0abc_def0),
            parent_owner: 0x0abc_def0,
            visibility: (true, false),
            disabled: 0,
            title: "Host - Exceed onDeman",
            image: Some(r"C:\App\HDPClient.exe"),
            birth: 15,
            dimensions: Some((80, 60)),
            post_error: None,
            events: RefCell::default(),
        }
    }
}
impl Desktop for Snapshot {
    fn session(&self) -> Option<(bool, i32)> {
        self.session
    }
    fn parent(&self, _: usize) -> usize {
        1
    }
    fn owner(&self, window: usize) -> Option<u32> {
        let owner = if window == 1 {
            Some(self.parent_owner)
        } else {
            self.owner
        };
        owner_from(|pid| {
            *pid = owner.unwrap_or(self.parent_owner);
            u32::from(owner.is_some())
        })
    }
    fn visibility(&self, _: usize, _: usize) -> (bool, bool) {
        self.visibility
    }
    fn enabled(&self, window: usize) -> bool {
        self.disabled != window
    }
    fn title(&self, _: usize, text: &mut [u16; 1024]) -> i32 {
        let count = self
            .title
            .encode_utf16()
            .zip(text)
            .map(|(ch, slot)| *slot = ch)
            .count();
        i32::try_from(count).unwrap()
    }
    fn dimensions(&self, _: usize) -> Option<(i32, i32)> {
        dimensions_from(|rect| {
            (rect.right, rect.bottom) = self.dimensions.unwrap_or((80, 60));
            self.dimensions.is_some()
        })
    }
    fn image(&self, _: u32, path: &mut [u16; 1024]) -> Option<(FILETIME, u32)> {
        let count = self
            .image?
            .encode_utf16()
            .zip(path)
            .map(|(ch, slot)| *slot = ch)
            .count();
        Some((
            FILETIME {
                dwLowDateTime: self.birth,
                dwHighDateTime: 1,
            },
            u32::try_from(count).unwrap(),
        ))
    }
    fn point(&self) -> Option<(usize, POINT)> {
        self.cursor
    }
    fn post(&self, window: usize, event: u32, buttons: usize, pos: isize) -> bool {
        self.events.borrow_mut().push((window, event, buttons, pos));
        self.post_error != Some(event)
    }
}

#[test]
fn captures_only_unlocked_visible_matching_target_with_valid_client_point() {
    let mut desktop = Snapshot::default();
    let captured = capture_with(&desktop).unwrap();
    assert_eq!(captured.label(), "Host - Exceed onDeman  (10, 20)");
    assert_eq!(captured.created, (1_u64 << 32) + 15);
    for session in [
        None,
        Some((false, 1)),
        Some((true, -1)),
        Some((true, 999)),
        Some((true, WTS_SESSIONSTATE_LOCK.cast_signed())),
    ] {
        desktop.session = session;
        assert_eq!(capture_with(&desktop), Err("无法确认桌面已解锁"));
    }
    desktop.session = Snapshot::default().session;
    for point in [
        None,
        Some((0, POINT { x: 1, y: 1 })),
        Some((2, POINT { x: 70000, y: 1 })),
        Some((2, POINT { x: 1, y: 70000 })),
    ] {
        desktop.cursor = point;
        assert_eq!(capture_with(&desktop), Err(INVALID));
    }
    desktop.cursor = Some((2, POINT { x: 80, y: 20 }));
    assert_eq!(capture_with(&desktop), Err("跳过：选点不在窗口客户区内"));
    for snapshot in [
        Snapshot {
            owner: None,
            ..Snapshot::default()
        },
        Snapshot {
            owner: Some(0),
            ..Snapshot::default()
        },
        Snapshot {
            owner: Some(std::process::id()),
            ..Snapshot::default()
        },
        Snapshot {
            parent_owner: 99,
            ..Snapshot::default()
        },
        Snapshot {
            disabled: 1,
            ..Snapshot::default()
        },
        Snapshot {
            disabled: 2,
            ..Snapshot::default()
        },
        Snapshot {
            visibility: (false, false),
            ..Snapshot::default()
        },
        Snapshot {
            visibility: (true, true),
            ..Snapshot::default()
        },
        Snapshot {
            dimensions: None,
            ..Snapshot::default()
        },
        Snapshot {
            title: "",
            ..Snapshot::default()
        },
        Snapshot {
            image: None,
            ..Snapshot::default()
        },
    ] {
        assert_eq!(capture_with(&snapshot), Err(INVALID));
    }
    desktop = Snapshot {
        image: Some(r"C:\Other.exe"),
        ..Snapshot::default()
    };
    assert_eq!(
        capture_with(&desktop),
        Err("跳过：请选择 HDPClient.exe 的 Exceed 会话内的空白位置")
    );
}

#[test]
fn click_rechecks_window_lifetime_and_lock_then_pairs_down_and_up() {
    let mut desktop = Snapshot::default();
    let target = capture_with(&desktop).unwrap();
    assert_eq!(click_with(&desktop, &target), "跳过：未确认仍在锁屏");
    desktop.session = Some((true, WTS_SESSIONSTATE_LOCK.cast_signed()));
    desktop.birth += 1;
    assert_eq!(click_with(&desktop, &target), INVALID, "窗口重用不可点击");
    assert!(desktop.events.borrow().is_empty());
    desktop.birth -= 1;
    let pos = (20 << 16) | 10;
    desktop.post_error = Some(WM_LBUTTONDOWN);
    assert_eq!(click_with(&desktop, &target), "失败：未能投递按下消息");
    assert_eq!(*desktop.events.borrow(), [(2, WM_LBUTTONDOWN, 1, pos)]);
    desktop.events.borrow_mut().clear();
    desktop.post_error = Some(WM_LBUTTONUP);
    assert_eq!(
        click_with(&desktop, &target),
        "失败：按下已投递，松开未投递，请检查鼠标状态"
    );
    assert_eq!(
        *desktop.events.borrow(),
        [(2, WM_LBUTTONDOWN, 1, pos), (2, WM_LBUTTONUP, 0, pos)]
    );
    desktop.events.borrow_mut().clear();
    desktop.post_error = None;
    assert_eq!(click_with(&desktop, &target), "本地已投递，远程效果未知");
    assert_eq!(
        *desktop.events.borrow(),
        [(2, WM_LBUTTONDOWN, 1, pos), (2, WM_LBUTTONUP, 0, pos)]
    );
}

#[test]
fn malformed_session_records_never_claim_lock_and_are_released() {
    use std::cell::Cell;
    let real_size = u32::try_from(size_of::<WTSINFOEXW>()).unwrap();
    for (length, level, wanted) in [
        (real_size - 1, 1, None),
        (real_size, 2, None),
        (
            real_size,
            1,
            Some((true, WTS_SESSIONSTATE_LOCK.cast_signed())),
        ),
    ] {
        let mut info = WTSINFOEXW::default();
        info.Level = level;
        // SAFETY: the default WTS union is all zeroes; this member is a plain FFI data record.
        let mut state = unsafe { info.Data.WTSInfoExLevel1 };
        state.SessionState = WTSActive;
        state.SessionFlags = WTS_SESSIONSTATE_LOCK.cast_signed();
        info.Data.WTSInfoExLevel1 = state;
        let mut allocation = Box::new(info);
        let pointer = (&raw mut *allocation).cast::<u16>();
        let released = Cell::new(false);
        // SAFETY: a fully initialized boxed record is exposed until the release callback drops it;
        // the reported length never exceeds that allocation.
        let actual = unsafe {
            session_info(
                |output, size| {
                    *output = pointer;
                    *size = length;
                    true
                },
                |buffer| {
                    assert_eq!(buffer, pointer);
                    drop(allocation);
                    released.set(true);
                },
            )
        };
        assert_eq!(actual, wanted);
        assert!(released.get());
    }
    for query_ok in [true, false] {
        // SAFETY: no allocation is returned; there may be no release callback.
        let result =
            unsafe { session_info(|_, _| query_ok, |_| panic!("空缓冲区不能释放")) };
        assert_eq!(result, None);
    }
}

#[test]
fn capture_resolves_client_coordinates_or_refuses_unmappable_cursor() {
    for (position_available, window, conversion) in [
        (false, 2, true),
        (true, 0, true),
        (true, 2, false),
        (true, 2, true),
    ] {
        let cursor = client_point(
            |screen| {
                *screen = POINT { x: 250, y: 400 };
                position_available
            },
            |_| window,
            |_, client| {
                *client = POINT { x: 10, y: 20 };
                conversion
            },
        );
        let desktop = Snapshot {
            cursor,
            ..Snapshot::default()
        };
        if position_available && window != 0 && conversion {
            assert_eq!(
                capture_with(&desktop).unwrap().label(),
                "Host - Exceed onDeman  (10, 20)"
            );
        } else {
            assert_eq!(capture_with(&desktop), Err(INVALID));
        }
    }
}

#[test]
fn process_window_identity_requires_both_timestamps_and_executable_on_owned_handle() {
    use std::cell::Cell;
    struct ProcessQuery<'a>(&'a Cell<bool>);
    impl Drop for ProcessQuery<'_> {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }
    for (opened, timed, named) in [
        (false, true, true),
        (true, false, true),
        (true, true, false),
        (true, true, true),
    ] {
        let closed = Cell::new(false);
        let mut path = [0u16; 1024];
        let response = query_image(
            42,
            &mut path,
            |_| opened.then(|| ProcessQuery(&closed)),
            |_, times| {
                times[0] = FILETIME {
                    dwLowDateTime: 11,
                    dwHighDateTime: 13,
                };
                timed
            },
            |_, out, length| {
                let count = "HDPClient.exe"
                    .encode_utf16()
                    .zip(out)
                    .map(|(ch, slot)| *slot = ch)
                    .count();
                *length = u32::try_from(count).unwrap();
                named
            },
        );
        assert_eq!(
            closed.get(),
            opened,
            "已打开的进程查询必须释放，即使元数据读取失败"
        );
        if let Some((birth, length)) = response {
            assert!(opened && timed && named);
            assert_eq!((birth.dwHighDateTime, birth.dwLowDateTime), (13, 11));
            assert_eq!(
                String::from_utf16_lossy(&path[..length as usize]),
                "HDPClient.exe"
            );
        } else {
            assert!(
                !(opened && timed && named),
                "读取失败的进程不能作为有效窗口身份"
            );
        }
    }
}
