#![allow(clippy::unwrap_used)]

use super::super::{GdiCalls, GdiSource};
use super::{
    cancel_with, null_mut, process_message, select_with, AtomicUsize, Overlay, OverlayCalls,
    Ordering, SelectedImage, BITMAPINFO, BLACKNESS, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP, HBRUSH,
    HCURSOR, HDC, HGDIOBJ, HINSTANCE, HMENU, HMODULE, HWND, IDC_CROSS, MSG, RECT, SRCCOPY, SW_SHOW,
    VK_ESCAPE, WM_CLOSE, WM_DONE, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_PAINT, WM_RBUTTONDOWN, WM_SETCURSOR, WNDCLASSW, WS_EX_TOPMOST, WS_POPUP,
};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::without_provenance_mut as handle;

const SIDE: usize = 24;
const DIM: i32 = 24;
const WINDOW: usize = 42;
const OTHER: usize = 43;
const SCREEN: usize = 1;
const SHADE_DC: usize = 2;
const FRAME_DC: usize = 3;
const PAINT_DC: usize = 4;
const SHADE_BITMAP: usize = 5;
const FRAME_BITMAP: usize = 6;
const OLD_BITMAP: usize = 7;
const BRUSH: usize = 8;
const MODULE: usize = 9;
const CURSOR: usize = 10;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Fault {
    #[default]
    None,
    Screen,
    ShadeBitmap,
    BlackFill,
    FrameDc,
    FrameSelect,
    Create,
    SaveClip,
    Brush,
    RestoreBitmap,
    Post,
    SubmitPost,
    CancelDuringCreate,
    PaintDc,
    Stretch,
    Blend,
    Present,
    Update,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    Screen,
    Memory(usize),
    Bitmap(usize),
    Select(usize, usize),
    DeleteDc(usize),
    DeleteObject(usize),
    ReleaseScreen,
    BlackFill,
    Create,
    Show,
    ForegroundDenied,
    PaintWithoutDc,
    ReleasePaint,
    Validate,
    Cursor,
    Capture,
    ReleaseMouse,
    Invalidate,
    Translate(usize, u32),
    Default(usize, u32, usize, isize),
    Post(usize),
    Quit(i32),
    Destroy,
}

struct NativeGdi;
impl GdiSource for NativeGdi {
    fn calls(&self) -> &GdiCalls {
        &GDI
    }
}

#[allow(clippy::struct_excessive_bools)]
struct Desktop {
    fault: Fault,
    events: Vec<Event>,
    violations: Vec<&'static str>,
    pending: VecDeque<(i32, MSG)>,
    captures: bool,
    redraw: bool,
    no_paint_dc: bool,
    cancel_after_show: bool,
    paint_open: bool,
    offscreen: [u8; SIDE * SIDE],
    frames: Vec<[u8; SIDE * SIDE]>,
    clip: Option<(i32, i32, i32, i32)>,
    clip_saved: bool,
    brush: bool,
    outlines: Vec<(i32, i32, i32, i32)>,
}

impl Default for Desktop {
    fn default() -> Self {
        Self {
            fault: Fault::None,
            events: Vec::new(),
            violations: Vec::new(),
            pending: VecDeque::new(),
            captures: false,
            redraw: false,
            no_paint_dc: true,
            cancel_after_show: false,
            paint_open: false,
            offscreen: [0; SIDE * SIDE],
            frames: Vec::new(),
            clip: None,
            clip_saved: false,
            brush: false,
            outlines: Vec::new(),
        }
    }
}

impl Desktop {
    fn check(&mut self, valid: bool, reason: &'static str) {
        if !valid {
            self.violations.push(reason);
        }
    }
}

thread_local! {
    static DESKTOP: RefCell<Desktop> = RefCell::new(Desktop::default());
    static SLOT: RefCell<Option<Overlay<'static, NativeGdi>>> = const { RefCell::new(None) };
    static ACTIVE: AtomicUsize = const { AtomicUsize::new(0) };
    static CANCEL: std::sync::atomic::AtomicBool = const { std::sync::atomic::AtomicBool::new(false) };
}

fn desktop<T>(f: impl FnOnce(&mut Desktop) -> T) -> T {
    DESKTOP.with(|state| f(&mut state.borrow_mut()))
}

fn route(hwnd: HWND, msg: u32, w: usize, l: isize) -> isize {
    SLOT.with(|state| process_message(state, &CALLS, hwnd, msg, w, l))
}

fn pending(hwnd: usize, message: u32, w_param: usize, l_param: isize) -> (i32, MSG) {
    (
        1,
        MSG {
            hwnd: handle(hwnd),
            message,
            wParam: w_param,
            lParam: l_param,
            ..MSG::default()
        },
    )
}

extern "system" fn get_dc(hwnd: HWND) -> HDC {
    desktop(|d| {
        if hwnd.is_null() {
            d.events.push(Event::Screen);
            return if d.fault == Fault::Screen { null_mut() } else { handle(SCREEN) };
        }
        d.check(hwnd as usize == WINDOW && !d.paint_open, "invalid window DC acquisition");
        if std::mem::take(&mut d.no_paint_dc) || d.fault == Fault::PaintDc {
            d.events.push(Event::PaintWithoutDc);
            null_mut()
        } else {
            d.paint_open = true;
            handle(PAINT_DC)
        }
    })
}

extern "system" fn release_dc(hwnd: HWND, dc: HDC) -> i32 {
    desktop(|d| {
        if hwnd.is_null() {
            d.check(dc as usize == SCREEN, "wrong screen DC released");
            d.events.push(Event::ReleaseScreen);
        } else {
            d.check(hwnd as usize == WINDOW && dc as usize == PAINT_DC && d.paint_open, "wrong or duplicate paint DC release");
            d.paint_open = false;
            d.events.push(Event::ReleasePaint);
        }
    });
    1
}

extern "system" fn memory(screen: HDC) -> HDC {
    desktop(|d| {
        d.check(screen as usize == SCREEN, "compatible DC requires the screen DC");
        let shade = !d.events.contains(&Event::Memory(SHADE_DC));
        let dc = if shade { SHADE_DC } else { FRAME_DC };
        d.events.push(Event::Memory(dc));
        if !shade && d.fault == Fault::FrameDc { null_mut() } else { handle(dc) }
    })
}

extern "system" fn bitmap(screen: HDC, width: i32, height: i32) -> HBITMAP {
    desktop(|d| {
        let shade = !d.events.contains(&Event::Bitmap(SHADE_BITMAP));
        let (dims, bitmap) = if shade { ((1, 1), SHADE_BITMAP) } else { ((DIM, DIM), FRAME_BITMAP) };
        d.check(screen as usize == SCREEN && (width, height) == dims, "wrong compatible bitmap dimensions");
        d.events.push(Event::Bitmap(bitmap));
        if shade && d.fault == Fault::ShadeBitmap { null_mut() } else { handle(bitmap) }
    })
}

extern "system" fn select_object(dc: HDC, bitmap: HGDIOBJ) -> HGDIOBJ {
    desktop(|d| {
        let (dc, bitmap) = (dc as usize, bitmap as usize);
        d.events.push(Event::Select(dc, bitmap));
        match (dc, bitmap) {
            (FRAME_DC, FRAME_BITMAP) if d.fault == Fault::FrameSelect => handle(usize::MAX),
            (SHADE_DC, SHADE_BITMAP) | (FRAME_DC, FRAME_BITMAP) => handle(OLD_BITMAP),
            (SHADE_DC, OLD_BITMAP) | (FRAME_DC, OLD_BITMAP) => {
                if d.fault == Fault::RestoreBitmap { handle(usize::MAX) } else { handle(bitmap) }
            }
            _ => {
                d.violations.push("bitmap selected into the wrong DC");
                null_mut()
            }
        }
    })
}

extern "system" fn delete_dc(dc: HDC) -> i32 {
    desktop(|d| d.events.push(Event::DeleteDc(dc as usize)));
    1
}

extern "system" fn delete_object(bitmap_or_brush: HGDIOBJ) -> i32 {
    desktop(|d| {
        let object = bitmap_or_brush as usize;
        if object == BRUSH {
            d.check(d.brush, "deleting a brush that wasn't acquired");
            d.brush = false;
        } else {
            d.events.push(Event::DeleteObject(object));
        }
    });
    1
}

extern "system" fn black(dc: HDC, x: i32, y: i32, w: i32, h: i32, op: u32) -> i32 {
    desktop(|d| {
        d.check((dc as usize, x, y, w, h, op) == (SHADE_DC, 0, 0, 1, 1, BLACKNESS), "shade bitmap must be a single black pixel");
        d.events.push(Event::BlackFill);
        i32::from(d.fault != Fault::BlackFill)
    })
}

extern "system" fn stretch(
    dc: HDC,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    sx: i32,
    sy: i32,
    sw: i32,
    sh: i32,
    pixels: *const c_void,
    info: *const BITMAPINFO,
    usage: u32,
    op: u32,
) -> i32 {
    // SAFETY: The fixture substitutes StretchDIBits, which receives a live BITMAPINFO.
    let header = unsafe { (*info).bmiHeader };
    desktop(|d| {
        let full_frame = (dc as usize, x, y, w, h, sx, sy, sw, sh)
            == (FRAME_DC, 0, 0, DIM, DIM, 0, 0, DIM, DIM)
            && (header.biWidth, header.biHeight, header.biBitCount) == (DIM, -DIM, 32)
            && (usage, op) == (DIB_RGB_COLORS, SRCCOPY);
        d.check(full_frame, "revealing the selection must preserve full-frame source coordinates");
        if !full_frame || d.fault == Fault::Stretch {
            return 0;
        }
        // SAFETY: The known frame supplies SIDE² 32-bit pixels for the validated full-frame transfer.
        let pixels = unsafe { std::slice::from_raw_parts(pixels.cast::<[u8; 4]>(), SIDE * SIDE) };
        for (index, (dst, src)) in d.offscreen.iter_mut().zip(pixels).enumerate() {
            let x = i32::try_from(index % SIDE).unwrap();
            let y = i32::try_from(index / SIDE).unwrap();
            if d.clip.is_none_or(|(l, t, r, b)| (l..r).contains(&x) && (t..b).contains(&y)) {
                *dst = src[1];
            }
        }
        DIM
    })
}

extern "system" fn blend(
    dc: HDC,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    shade: HDC,
    sx: i32,
    sy: i32,
    sw: i32,
    sh: i32,
    blend: BLENDFUNCTION,
) -> i32 {
    desktop(|d| {
        d.check((dc as usize, x, y, w, h, shade as usize, sx, sy, sw, sh) == (FRAME_DC, 0, 0, DIM, DIM, SHADE_DC, 0, 0, 1, 1) && d.clip.is_none(), "shade must cover the full back buffer");
        if d.fault == Fault::Blend { return; }
        let keep = u16::from(u8::MAX - blend.SourceConstantAlpha);
        for value in &mut d.offscreen {
            *value = u8::try_from(u16::from(*value) * keep / 255).unwrap();
        }
    });
    desktop(|d| i32::from(d.fault != Fault::Blend))
}

extern "system" fn save(dc: HDC) -> i32 {
    desktop(|d| {
        d.check(dc as usize == FRAME_DC && !d.clip_saved, "invalid nested clip save");
        d.clip_saved = d.fault != Fault::SaveClip;
        if d.clip_saved { 91 } else { 0 }
    })
}

extern "system" fn intersect(dc: HDC, l: i32, t: i32, r: i32, b: i32) -> i32 {
    desktop(|d| {
        d.check(dc as usize == FRAME_DC && d.clip_saved, "must save clip state before intersecting");
        d.clip = Some((l, t, r, b));
    });
    2
}

extern "system" fn restore(dc: HDC, saved: i32) -> i32 {
    desktop(|d| {
        d.check(dc as usize == FRAME_DC && d.clip_saved && saved == 91, "must restore the matching clip state");
        d.clip_saved = false;
        d.clip = None;
    });
    1
}

extern "system" fn brush(color: u32) -> HBRUSH {
    desktop(|d| {
        d.check(!d.brush && color == 0x0000_ffff, "wrong or leaked selection brush");
        if d.fault == Fault::Brush { return null_mut(); }
        d.brush = true;
        handle(BRUSH)
    })
}

extern "system" fn outline(dc: HDC, rect: *const RECT, brush: HBRUSH) -> i32 {
    // SAFETY: The substitute for FrameRect receives a pointer to the caller's live rectangle.
    let rect = unsafe { rect.read() };
    desktop(|d| {
        d.check(dc as usize == FRAME_DC && d.clip.is_none() && d.brush && brush as usize == BRUSH, "outline must use the live brush without inheriting selection clipping");
        d.outlines.push((rect.left, rect.top, rect.right, rect.bottom));
    });
    1
}

extern "system" fn present(
    target: HDC,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    source: HDC,
    sx: i32,
    sy: i32,
    op: u32,
) -> i32 {
    desktop(|d| {
        d.check((target as usize, x, y, w, h, source as usize, sx, sy, op) == (PAINT_DC, 0, 0, DIM, DIM, FRAME_DC, 0, 0, SRCCOPY) && d.paint_open && !d.brush && d.clip.is_none(), "present must transfer the composited frame after releasing temporary drawing state");
        if d.fault == Fault::Present { return 0; }
        d.frames.push(d.offscreen);
        1
    })
}

extern "system" fn load_cursor(module: HINSTANCE, name: *const u16) -> HCURSOR {
    desktop(|d| d.check(module.is_null() && name == IDC_CROSS, "the overlay needs the shared crosshair"));
    handle(CURSOR)
}

extern "system" fn set_cursor(cursor: HCURSOR) -> HCURSOR {
    desktop(|d| {
        d.check(cursor as usize == CURSOR, "wrong overlay cursor");
        d.events.push(Event::Cursor);
    });
    null_mut()
}

extern "system" fn validate(hwnd: HWND, rect: *const RECT) -> i32 {
    desktop(|d| {
        d.check(hwnd as usize == WINDOW && rect.is_null() && !d.paint_open, "validate the whole window after releasing the paint DC");
        d.events.push(Event::Validate);
    });
    1
}

extern "system" fn capture(hwnd: HWND) -> HWND {
    desktop(|d| {
        d.check(hwnd as usize == WINDOW, "capturing for the wrong window");
        d.captures = true;
        d.events.push(Event::Capture);
    });
    null_mut()
}

extern "system" fn release_mouse() -> i32 {
    desktop(|d| {
        d.captures = false;
        d.events.push(Event::ReleaseMouse);
    });
    1
}

extern "system" fn invalidate(hwnd: HWND, rect: *const RECT, erase: i32) -> i32 {
    desktop(|d| {
        d.check(hwnd as usize == WINDOW && rect.is_null() && erase == 0 && d.captures, "redraw an active drag without erasing the background");
        d.redraw = true;
        d.events.push(Event::Invalidate);
    });
    1
}

extern "system" fn post(hwnd: HWND, msg: u32, w: usize, l: isize) -> i32 {
    desktop(|d| {
        d.check(hwnd as usize == WINDOW && msg == WM_DONE && w <= 1 && l == 0, "invalid completion message");
        d.check(w == 0 || !d.captures, "submission must release mouse capture first");
        d.events.push(Event::Post(w));
        if d.fault == Fault::Post || (d.fault == Fault::SubmitPost && w == 1) { return 0; }
        d.pending.push_back(pending(hwnd as usize, msg, w, l));
        1
    })
}

extern "system" fn default_proc(hwnd: HWND, msg: u32, w: usize, l: isize) -> isize {
    desktop(|d| d.events.push(Event::Default(hwnd as usize, msg, w, l)));
    71
}

extern "system" fn module(name: *const u16) -> HMODULE {
    desktop(|d| d.check(name.is_null(), "must use the current module"));
    handle(MODULE)
}

extern "system" fn register(class: *const WNDCLASSW) -> u16 {
    // SAFETY: The caller supplies a live WNDCLASSW while registering its window class.
    let class = unsafe { &*class };
    desktop(|d| d.check(class.hInstance as usize == MODULE && class.hbrBackground.is_null(), "overlay class must use the current module without a background brush"));
    // Already registered: a subsequent selection still needs to create a window.
    0
}

extern "system" fn create(
    ex: u32,
    class: *const u16,
    _: *const u16,
    style: u32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    parent: HWND,
    menu: HMENU,
    instance: HINSTANCE,
    data: *const c_void,
) -> HWND {
    // SAFETY: The caller holds a NUL-terminated class name for the entire CreateWindowExW call.
    let class = unsafe { class.read() };
    desktop(|d| {
        d.check((ex, class, style, x, y, w, h, instance as usize) == (WS_EX_TOPMOST, u16::from(b'J'), WS_POPUP, -1200, 160, DIM, DIM, MODULE) && parent.is_null() && menu.is_null() && data.is_null(), "overlay must span the frozen monitor at its physical origin");
        d.events.push(Event::Create);
        if d.fault == Fault::CancelDuringCreate {
            CANCEL.with(|cancel| cancel.store(true, Ordering::Release));
        }
        if d.fault == Fault::Create { null_mut() } else { handle(WINDOW) }
    })
}

extern "system" fn show(hwnd: HWND, command: i32) -> i32 {
    let published = ACTIVE.with(|active| active.load(Ordering::Acquire));
    desktop(|d| {
        d.check(hwnd as usize == WINDOW && command == SW_SHOW && published == WINDOW, "publish the window before showing it");
        d.events.push(Event::Show);
    });
    0
}

extern "system" fn foreground(_: HWND) -> i32 {
    desktop(|d| d.events.push(Event::ForegroundDenied));
    0
}

extern "system" fn update(hwnd: HWND) -> i32 {
    if desktop(|d| d.fault == Fault::Update) {
        return 0;
    }
    let erase = route(hwnd, WM_ERASEBKGND, 0, 0);
    let cursor = route(hwnd, WM_SETCURSOR, 0, 0);
    let key = route(hwnd, WM_KEYDOWN, usize::from(b'A'), 3);
    route(hwnd, WM_PAINT, 0, 0);
    desktop(|d| {
        d.check((erase, cursor, key) == (1, 1, 71), "the overlay must suppress erasing, own the cursor, and forward unrelated keys");
        d.check(d.frames.is_empty(), "a missing window DC cannot present a frame");
    });
    if desktop(|d| d.cancel_after_show) {
        let sent = ACTIVE.with(|active| cancel_with(active, &CALLS));
        desktop(|d| d.check(sent, "could not cancel the active overlay"));
    }
    1
}

extern "system" fn get_message(output: *mut MSG, hwnd: HWND, first: u32, last: u32) -> i32 {
    desktop(|d| {
        d.check(hwnd.is_null() && first == 0 && last == 0, "must pump the entire thread queue");
        let Some((status, message)) = d.pending.pop_front() else {
            d.violations.push("queue drained without closing the overlay");
            return -1;
        };
        // SAFETY: GetMessageW's caller supplies writable storage for one MSG.
        unsafe { output.write(message) };
        status
    })
}

extern "system" fn translate(msg: *const MSG) -> i32 {
    // SAFETY: TranslateMessage receives the populated, live message from the loop.
    let msg = unsafe { &*msg };
    desktop(|d| d.events.push(Event::Translate(msg.hwnd as usize, msg.message)));
    1
}

extern "system" fn dispatch(msg: *const MSG) -> isize {
    // SAFETY: DispatchMessageW receives the populated, live message from the loop.
    let msg = unsafe { &*msg };
    if msg.hwnd as usize != WINDOW {
        return default_proc(msg.hwnd, msg.message, msg.wParam, msg.lParam);
    }
    let result = route(msg.hwnd, msg.message, msg.wParam, msg.lParam);
    if desktop(|d| std::mem::take(&mut d.redraw)) {
        route(msg.hwnd, WM_PAINT, 0, 0);
    }
    result
}

extern "system" fn destroy(hwnd: HWND) -> i32 {
    let published = ACTIVE.with(|active| active.load(Ordering::Acquire));
    let buffers_live = SLOT.with(|slot| slot.borrow().is_some());
    desktop(|d| {
        d.check(hwnd as usize == WINDOW && published == 0 && buffers_live && !d.paint_open, "unpublish before destroying, but keep buffers alive during destruction");
        d.events.push(Event::Destroy);
        d.captures = false;
    });
    1
}

extern "system" fn unexpected_read(
    _: HDC, _: HBITMAP, _: u32, _: u32, _: *mut c_void, _: *mut BITMAPINFO, _: u32,
) -> i32 {
    desktop(|d| d.violations.push("overlay attempted to read the screen again"));
    0
}

const GDI: GdiCalls = GdiCalls {
    get_dc,
    create_dc: memory,
    create_bitmap: bitmap,
    select_object,
    bit_blt: present,
    get_dibits: unexpected_read,
    delete_dc,
    delete_object,
    release_dc,
};

const CALLS: OverlayCalls = OverlayCalls {
    stretch,
    alpha_blend: blend,
    save_dc: save,
    intersect_clip: intersect,
    restore_dc: restore,
    create_brush: brush,
    frame_rect: outline,
    delete_object,
    bit_blt: present,
    load_cursor,
    set_cursor,
    get_dc,
    release_dc,
    validate_rect: validate,
    set_capture: capture,
    release_mouse,
    invalidate_rect: invalidate,
    post_message: post,
    def_window_proc: default_proc,
    pat_blt: black,
    get_module: module,
    register_class: register,
    create_window: create,
    show_window: show,
    foreground,
    update_window: update,
    get_message,
    post_quit: quit,
    translate_message: translate,
    dispatch_message: dispatch,
    destroy_window: destroy,
};

extern "system" fn quit(code: i32) {
    desktop(|d| d.events.push(Event::Quit(code)));
}

fn run(desktop_state: Desktop) -> (Result<SelectedImage, String>, Desktop) {
    desktop(|d| *d = desktop_state);
    let mut frame = super::tests::frame(SIDE, SIDE);
    frame.origin = (-1200, 160);
    frame.work = (-1199, 161, 21, 22);
    let result = SLOT.with(|slot| {
        CANCEL.with(|cancel| {
            cancel.store(false, Ordering::Release);
            ACTIVE.with(|active| select_with(frame, &tracing::Span::none(), slot, active, &NativeGdi, &CALLS, cancel))
        })
    });
    assert!(SLOT.with(|slot| slot.borrow().is_none()));
    ACTIVE.with(|active| assert!(!cancel_with(active, &CALLS)));
    let state = desktop(std::mem::take);
    assert!(state.violations.is_empty(), "{:?}", state.violations);
    assert!(!state.captures);
    (result, state)
}

fn drag() -> VecDeque<(i32, MSG)> {
    [
        pending(OTHER, WM_DONE, 1, 0),
        pending(WINDOW, WM_MOUSEMOVE, 0, 0),
        pending(WINDOW, WM_LBUTTONDOWN, 0, 14 << 16 | 15),
        pending(WINDOW, WM_MOUSEMOVE, 0, 10 << 16 | 11),
        pending(WINDOW, WM_LBUTTONUP, 0, 3 << 16 | 2),
    ]
    .into()
}

const CLEANUP: [Event; 6] = [
    Event::Select(SHADE_DC, OLD_BITMAP), Event::DeleteDc(SHADE_DC), Event::DeleteObject(SHADE_BITMAP),
    Event::Select(FRAME_DC, OLD_BITMAP), Event::DeleteDc(FRAME_DC), Event::DeleteObject(FRAME_BITMAP),
];

#[test]
fn drag_presents_and_crops_the_frozen_frame_even_without_focus_or_optional_paint_resources() {
    for fault in [Fault::None, Fault::SaveClip, Fault::Brush, Fault::RestoreBitmap] {
        let (result, state) = run(Desktop { fault, pending: drag(), ..Desktop::default() });
        let (image, work) = result.unwrap().unwrap();
        assert_eq!((image.width(), image.height(), work), (13, 11, (-1199, 161, 21, 22)));
        let pixels = image.bgr_pixels();
        assert_eq!(&pixels[..3], &[2, 3, 200]);
        assert_eq!(&pixels[pixels.len() - 3..], &[14, 13, 200]);
        assert_eq!(state.frames.len(), 2, "one frozen frame and one active drag preview");
        assert_eq!(state.frames[0][12 * SIDE + 12], 8);
        assert_eq!(state.frames[1][12 * SIDE + 12], if fault == Fault::SaveClip { 8 } else { 12 });
        assert_eq!(state.frames[1][12 * SIDE + 10], 8);
        let outlines: &[_] = if fault == Fault::Brush { &[] } else { &[(11, 10, 15, 14)] };
        assert_eq!(state.outlines.as_slice(), outlines);
        assert!(state.events.windows(2).any(|events| events == [Event::PaintWithoutDc, Event::Validate]));
        assert!(state.events.windows(2).any(|events| events == [Event::ReleasePaint, Event::Validate]));
        assert!(state.events.contains(&Event::Default(OTHER, WM_DONE, 1, 0)));
        assert!(state.events.ends_with(&[&[Event::Destroy], CLEANUP.as_slice()].concat()));
    }
}

#[test]
fn releasing_without_an_area_does_not_submit_the_frozen_image() {
    for click in [false, true] {
        let mut messages = VecDeque::new();
        if click {
            messages.push_back(pending(WINDOW, WM_LBUTTONDOWN, 0, 2 << 16 | 3));
            messages.push_back(pending(WINDOW, WM_PAINT, 0, 0));
        }
        messages.push_back(pending(WINDOW, WM_LBUTTONUP, 0, 2 << 16 | 3));
        let (result, state) = run(Desktop { pending: messages, ..Desktop::default() });
        assert!(result.unwrap().is_none());
        if click {
            assert_eq!(state.outlines, [(3, 2, 3, 2)]);
            assert_eq!(state.frames[0], state.frames[1], "a point must not reveal pixels");
        }
        assert!(state.events.windows(2).any(|events| events == [Event::ReleaseMouse, Event::Post(1)]));
    }
}

#[test]
fn earlier_cancellation_wins_over_a_drag_and_message_loop_failure_still_cleans_up() {
    for (cancel, tray, terminal) in [
        (Some((WM_KEYDOWN, usize::from(VK_ESCAPE))), false, 1),
        (Some((WM_RBUTTONDOWN, 0)), false, 1),
        (Some((WM_CLOSE, 0)), false, 1),
        (None, true, 1),
        (None, false, 0),
        (None, false, -1),
    ] {
        let mut messages = drag();
        if let Some((msg, w)) = cancel {
            messages.insert(messages.len() - 1, pending(WINDOW, msg, w, 0));
        }
        if terminal != 1 {
            messages.push_back((terminal, MSG::default()));
        }
        let (result, state) = run(Desktop { pending: messages, cancel_after_show: tray, ..Desktop::default() });
        if terminal < 0 {
            assert!(result.unwrap_err().ends_with("框选消息循环失败"));
        } else {
            assert!(result.unwrap().is_none());
        }
        assert_eq!(state.pending.len(), 1, "the later submission must remain unconsumed");
        assert_eq!(state.pending[0].1.wParam, 1);
        assert!(state.events.ends_with(&[&[Event::Destroy], CLEANUP.as_slice()].concat()));
    }
}

#[test]
fn cancellation_during_window_creation_never_shows_the_overlay() {
    let (result, state) = run(Desktop {
        fault: Fault::CancelDuringCreate,
        ..Desktop::default()
    });
    assert!(result.unwrap().is_none());
    assert!(!state.events.contains(&Event::Show));
    assert!(state
        .events
        .ends_with(&[&[Event::Destroy], CLEANUP.as_slice()].concat()));
}

#[test]
fn persistent_first_paint_failure_closes_before_accepting_input() {
    for fault in [
        Fault::PaintDc,
        Fault::Stretch,
        Fault::Blend,
        Fault::Present,
        Fault::Update,
    ] {
        let (result, state) = run(Desktop {
            fault,
            pending: drag(),
            ..Desktop::default()
        });
        assert!(result.unwrap_err().contains("绘制"));
        assert!(state.frames.is_empty());
        assert!(!state.events.contains(&Event::Capture));
        assert!(state
            .events
            .ends_with(&[&[Event::Destroy], CLEANUP.as_slice()].concat()));
    }
}

#[test]
fn nested_loop_preserves_tray_quit_code_once() {
    let quit = MSG {
        wParam: 23,
        ..MSG::default()
    };
    let (result, state) = run(Desktop {
        pending: [(0, quit)].into(),
        ..Desktop::default()
    });
    assert!(result.unwrap().is_none());
    assert_eq!(
        state
            .events
            .iter()
            .filter(|event| **event == Event::Quit(23))
            .count(),
        1
    );
    assert!(state.events.contains(&Event::Destroy));
}

#[test]
fn a_failed_submit_post_cannot_overtake_an_earlier_cancel() {
    let mut pending_messages = drag();
    pending_messages.insert(4, pending(WINDOW, WM_CLOSE, 0, 0));
    let (result, state) = run(Desktop {
        pending: pending_messages,
        fault: Fault::SubmitPost,
        ..Desktop::default()
    });
    assert!(result.unwrap().is_none());
    assert!(state.events.contains(&Event::Post(0)));
    assert!(state.events.contains(&Event::Post(1)));
    assert!(state.pending.is_empty());
}

#[test]
fn failed_completion_post_finishes_without_another_message() {
    for submit in [true, false] {
        let pending = if submit {
            drag()
        } else {
            [pending(WINDOW, WM_CLOSE, 0, 0)].into()
        };
        let (result, state) = run(Desktop {
            pending,
            fault: Fault::Post,
            ..Desktop::default()
        });
        assert_eq!(result.unwrap().is_some(), submit);
        assert!(state.events.contains(&Event::Post(usize::from(submit))));
        assert!(state
            .events
            .ends_with(&[&[Event::Destroy], CLEANUP.as_slice()].concat()));
    }
}
#[test]
fn initialization_failures_release_only_the_resources_already_acquired() {
    let shade_cleanup = &CLEANUP[..3];
    for (fault, expected, tail) in [
        (Fault::Screen, "无法创建框选遮罩", vec![Event::Screen]),
        (Fault::ShadeBitmap, "无法创建框选遮罩", vec![Event::Bitmap(SHADE_BITMAP), Event::DeleteDc(SHADE_DC), Event::ReleaseScreen]),
        (Fault::BlackFill, "无法创建框选遮罩", [&[Event::BlackFill, Event::ReleaseScreen], shade_cleanup].concat()),
        (Fault::FrameDc, "无法创建框选遮罩", [&[Event::Memory(FRAME_DC), Event::ReleaseScreen], shade_cleanup].concat()),
        (Fault::FrameSelect, "无法创建框选遮罩", [&[Event::Select(FRAME_DC, FRAME_BITMAP), Event::DeleteDc(FRAME_DC), Event::DeleteObject(FRAME_BITMAP), Event::ReleaseScreen], shade_cleanup].concat()),
        (Fault::Create, "无法创建冻结框选窗口", [&[Event::ReleaseScreen, Event::Create], CLEANUP.as_slice()].concat()),
    ] {
        let (result, state) = run(Desktop { fault, ..Desktop::default() });
        assert!(result.unwrap_err().ends_with(expected));
        assert!(state.events.ends_with(&tail), "{:?}", state.events);
        assert!(!state.events.contains(&Event::Show));
        assert!(!state.events.contains(&Event::Destroy));
    }
}

#[test]
fn cancelling_a_published_overlay_reports_a_failed_post_without_queuing_completion() {
    desktop(|d| *d = Desktop { fault: Fault::Post, ..Desktop::default() });
    let active = AtomicUsize::new(0);
    assert!(!cancel_with(&active, &CALLS));
    active.store(WINDOW, Ordering::Release);
    assert!(!cancel_with(&active, &CALLS));
    let state = desktop(std::mem::take);
    assert!(state.violations.is_empty());
    assert_eq!(state.events, [Event::Post(0)]);
    assert!(state.pending.is_empty());
}
