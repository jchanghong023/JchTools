#![allow(non_snake_case)]

use super::super::{
    Error, ImageData, HWND, MSG, WAIT_FAILED, WAIT_OBJECT_0, WM_CLIPBOARDUPDATE, WM_QUIT,
};
use std::{cell::RefCell, collections::VecDeque, ffi::c_void, ptr};

pub(super) const PNG: u32 = 0xc000;
const WINDOW: HWND = ptr::dangling_mut();

pub(super) enum Tick {
    Update(u32),
    Unrelated,
    Quit,
    Empty,
    Stop,
    FailedWait,
}

pub(super) struct Desktop {
    pub window_ok: bool,
    pub listen_ok: bool,
    pub copy_on_subscribe: Option<u32>,
    pub remove_ok: bool,
    pub destroy_ok: bool,
    pub ticks: VecDeque<Tick>,
    pub teardown: Vec<&'static str>,
    pub dispatches: usize,
    pub sequences: VecDeque<u32>,
    pub last_sequence: u32,
    pub registered: bool,
    pub present_formats: Vec<u32>,
    pub opens: usize,
    pub closes: usize,
    pub open_ok: bool,
    pub close_ok: bool,
    pub format_is_open: bool,
    pub png: Option<Vec<u8>>,
    pub png_lock_ok: bool,
    pub png_unlocks: usize,
    pub reopen: Result<(), Error>,
    pub text: Result<String, Error>,
    pub image: Result<ImageData<'static>, Error>,
    pub transfers: usize,
}

impl Default for Desktop {
    fn default() -> Self {
        Self {
            window_ok: true,
            listen_ok: true,
            copy_on_subscribe: None,
            remove_ok: true,
            destroy_ok: true,
            ticks: Default::default(),
            teardown: Vec::new(),
            dispatches: 0,
            sequences: Default::default(),
            last_sequence: 1,
            registered: true,
            present_formats: Vec::new(),
            opens: 0,
            closes: 0,
            open_ok: true,
            close_ok: true,
            format_is_open: false,
            png: None,
            png_lock_ok: true,
            png_unlocks: 0,
            reopen: Ok(()),
            text: Err(Error::ContentNotAvailable),
            image: Err(Error::ContentNotAvailable),
            transfers: 0,
        }
    }
}

thread_local! {
    static DESKTOP: RefCell<Option<Desktop>> = const { RefCell::new(None) };
}

pub(super) fn using<T>(desktop: Desktop, work: impl FnOnce() -> T) -> (T, Desktop) {
    DESKTOP.with_borrow_mut(|slot| assert!(slot.replace(desktop).is_none()));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
    let desktop = DESKTOP.with_borrow_mut(|slot| slot.take()).unwrap();
    (
        result.unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
        desktop,
    )
}

pub(super) fn clipboard_is_open() -> bool {
    access(|desktop| desktop.format_is_open)
}

fn access<T>(f: impl FnOnce(&mut Desktop) -> T) -> T {
    DESKTOP.with_borrow_mut(|slot| f(slot.as_mut().expect("install a clipboard fixture")))
}

pub(in crate::source) unsafe fn CreateWindowExW(
    _: u32,
    _: *const u16,
    _: *const u16,
    _: u32,
    _: i32,
    _: i32,
    _: i32,
    _: i32,
    _: HWND,
    _: *mut c_void,
    _: *mut c_void,
    _: *const c_void,
) -> HWND {
    access(|desktop| {
        if desktop.window_ok {
            WINDOW
        } else {
            ptr::null_mut()
        }
    })
}

pub(in crate::source) unsafe fn AddClipboardFormatListener(_: HWND) -> i32 {
    access(|desktop| {
        if let Some(current) = desktop.copy_on_subscribe {
            desktop.last_sequence = current;
            desktop.ticks.push_front(Tick::Update(current));
        }
        i32::from(desktop.listen_ok)
    })
}

pub(in crate::source) unsafe fn RemoveClipboardFormatListener(_: HWND) -> i32 {
    access(|desktop| {
        desktop.teardown.push("unsubscribe");
        i32::from(desktop.remove_ok)
    })
}

pub(in crate::source) unsafe fn DestroyWindow(_: HWND) -> i32 {
    access(|desktop| {
        desktop.teardown.push("destroy");
        i32::from(desktop.destroy_ok)
    })
}

pub(in crate::source) unsafe fn MsgWaitForMultipleObjectsEx(
    _: u32,
    _: *const *mut c_void,
    _: u32,
    _: u32,
    _: u32,
) -> u32 {
    access(|desktop| match desktop.ticks.front() {
        Some(Tick::Stop) => {
            desktop.ticks.pop_front();
            WAIT_OBJECT_0
        }
        Some(Tick::FailedWait) => {
            desktop.ticks.pop_front();
            WAIT_FAILED
        }
        Some(_) => WAIT_OBJECT_0 + 1,
        None => panic!("missing stop, quit or wait failure"),
    })
}

pub(in crate::source) unsafe fn PeekMessageW(
    message: *mut MSG,
    _: HWND,
    _: u32,
    _: u32,
    _: u32,
) -> i32 {
    access(|desktop| {
        let message_id = match desktop.ticks.pop_front().unwrap() {
            Tick::Update(seq) => {
                desktop.last_sequence = seq;
                WM_CLIPBOARDUPDATE
            }
            Tick::Quit => WM_QUIT,
            Tick::Unrelated => 0x0400,
            Tick::Empty => return 0,
            Tick::Stop | Tick::FailedWait => unreachable!(),
        };
        // SAFETY: the real listener passes its live, writable stack MSG.
        unsafe {
            message.write(MSG {
                hwnd: WINDOW,
                message: message_id,
                ..MSG::default()
            })
        };
        1
    })
}

pub(in crate::source) unsafe fn DispatchMessageW(_: *const MSG) {
    access(|desktop| desktop.dispatches += 1);
}

pub(in crate::source) unsafe fn GetClipboardSequenceNumber() -> u32 {
    access(|desktop| {
        desktop
            .sequences
            .pop_front()
            .unwrap_or(desktop.last_sequence)
    })
}

pub(in crate::source) unsafe fn RegisterClipboardFormatW(name: *const u16) -> u32 {
    // SAFETY: `load_formats` always passes a static, zero-terminated Win32 name.
    let len = (0..)
        .find(|&index| unsafe { *name.add(index) == 0 })
        .unwrap();
    // SAFETY: the scan just checked all len units of the same static name.
    let name = String::from_utf16(unsafe { std::slice::from_raw_parts(name, len) }).unwrap();
    // The DLL gives each known name a stable numeric ID; registration is independent of the clipboard data.
    let registered =
        DESKTOP.with_borrow(|slot| slot.as_ref().is_none_or(|desktop| desktop.registered));
    if !registered {
        return 0;
    }
    PNG + u32::try_from(
        [
            "PNG",
            "FileGroupDescriptor",
            "FileGroupDescriptorW",
            "FileContents",
            "FileName",
            "FileNameW",
        ]
        .iter()
        .position(|&known| known == name)
        .unwrap(),
    )
    .unwrap()
}

pub(in crate::source) unsafe fn OpenClipboard(_: HWND) -> i32 {
    access(|desktop| {
        desktop.opens += 1;
        desktop.format_is_open = desktop.open_ok;
        i32::from(desktop.open_ok)
    })
}

pub(in crate::source) unsafe fn CloseClipboard() -> i32 {
    access(|desktop| {
        assert!(desktop.format_is_open);
        desktop.format_is_open = false;
        desktop.closes += 1;
        i32::from(desktop.close_ok)
    })
}

pub(in crate::source) unsafe fn CountClipboardFormats() -> i32 {
    access(|desktop| i32::try_from(desktop.present_formats.len()).unwrap())
}

pub(in crate::source) unsafe fn IsClipboardFormatAvailable(format: u32) -> i32 {
    access(|desktop| i32::from(desktop.present_formats.contains(&format)))
}

pub(in crate::source) unsafe fn GetClipboardData(format: u32) -> *mut c_void {
    assert_eq!(format, PNG);
    access(|desktop| {
        assert!(desktop.format_is_open);
        if desktop.png.is_some() {
            ptr::dangling_mut()
        } else {
            ptr::null_mut()
        }
    })
}

pub(in crate::source) unsafe fn GlobalSize(_: *mut c_void) -> usize {
    access(|desktop| desktop.png.as_ref().unwrap().len())
}

pub(in crate::source) unsafe fn GlobalLock(_: *mut c_void) -> *mut c_void {
    access(|desktop| {
        if desktop.png_lock_ok {
            // The vec stays alive and immutable until the synchronous decoder returns.
            desktop.png.as_ref().unwrap().as_ptr().cast_mut().cast()
        } else {
            ptr::null_mut()
        }
    })
}

pub(in crate::source) unsafe fn GlobalUnlock(_: *mut c_void) {
    access(|desktop| desktop.png_unlocks += 1);
}

pub(in crate::source) struct Clipboard;

impl Clipboard {
    pub(in crate::source) fn new() -> Result<Self, Error> {
        access(|desktop| {
            assert!(
                !desktop.format_is_open,
                "native format guard must close before arboard reopens"
            );
            std::mem::replace(&mut desktop.reopen, Ok(())).map(|()| Self)
        })
    }

    pub(in crate::source) fn get_text(&mut self) -> Result<String, Error> {
        access(|desktop| {
            desktop.transfers += 1;
            std::mem::replace(&mut desktop.text, Err(Error::ContentNotAvailable))
        })
    }

    pub(in crate::source) fn get_image(&mut self) -> Result<ImageData<'static>, Error> {
        access(|desktop| {
            desktop.transfers += 1;
            std::mem::replace(&mut desktop.image, Err(Error::ContentNotAvailable))
        })
    }
}
