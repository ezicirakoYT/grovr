//! The media buttons under the taskbar's preview of the window (previous, play/pause, next).
//!
//! Every call here talks to Explorer, which can send messages back to the window while it waits: they are made
//! outside with_app (the app is only read before, never borrowed across a call).
use std::cell::RefCell;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use tiny_skia as ts;
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Registry::*;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub const ID_PREV: u32 = 1;
pub const ID_PLAY: u32 = 2;
pub const ID_NEXT: u32 = 3;

/// "TaskbarButtonCreated": Explorer made (or remade, after it restarted) the window's taskbar button.
static CREATED: AtomicU32 = AtomicU32::new(0);
pub fn register() { CREATED.store(unsafe { RegisterWindowMessageW(w!("TaskbarButtonCreated")) }, Relaxed); }
pub fn is_created(msg: u32) -> bool { msg != 0 && msg == CREATED.load(Relaxed) }

struct Bar { tb: ITaskbarList3, play: HICON, pause: HICON, shown: bool }
thread_local! { static BAR: RefCell<Option<Bar>> = const { RefCell::new(None) }; }

/// The buttons, added once the taskbar button exists.
pub unsafe fn create(hwnd: HWND, playing: bool) {
    let Ok(tb) = CoCreateInstance::<_, ITaskbarList3>(&TaskbarList, None, CLSCTX_INPROC_SERVER) else { return };
    if tb.HrInit().is_err() { return; }
    let n = GetSystemMetricsForDpi(SM_CXSMICON, GetDpiForWindow(hwnd)).max(16) as u32;
    let grey: u8 = if light_theme() { 0x1c } else { 0xf2 };
    let mk = |d: &str| glyph(&crate::icons::fill(d, 24.0), n, grey);
    let (prev, next) = (mk("M6 5.2h2.2v13.6H6zM18.4 5.9v12.2a.7.7 0 0 1-1.1.6l-8.6-6.1a.7.7 0 0 1 0-1.2l8.6-6.1a.7.7 0 0 1 1.1.6z"),
                        mk("M15.8 5.2H18v13.6h-2.2zM5.6 5.9v12.2a.7.7 0 0 0 1.1.6l8.6-6.1a.7.7 0 0 0 0-1.2L6.7 5.3a.7.7 0 0 0-1.1.6z"));
    let (play, pause) = (mk("M7.5 5.2v13.6a.7.7 0 0 0 1.06.6l11.1-6.8a.7.7 0 0 0 0-1.2L8.56 4.6a.7.7 0 0 0-1.06.6z"),
                         mk("M7 4.8h2.6a1 1 0 0 1 1 1v12.4a1 1 0 0 1-1 1H7a1 1 0 0 1-1-1V5.8a1 1 0 0 1 1-1zM14.4 4.8H17a1 1 0 0 1 1 1v12.4a1 1 0 0 1-1 1h-2.6a1 1 0 0 1-1-1V5.8a1 1 0 0 1 1-1z"));
    let buttons = [button(ID_PREV, prev, "Previous"), play_button(playing, play, pause), button(ID_NEXT, next, "Next")];
    // Explorer restarted: the old buttons went with it, add them again
    BAR.with(|b| b.borrow_mut().take());
    let ok = tb.ThumbBarAddButtons(hwnd, &buttons);
    if std::env::var("RT_PERF").is_ok() { eprintln!("taskbar buttons: {ok:?} (icon {n} px)"); } // testing
    if ok.is_ok() { BAR.with(|b| *b.borrow_mut() = Some(Bar { tb, play, pause, shown: playing })); }
}

/// Play or pause on the middle button, whichever playing makes sense of (only when it changed).
pub unsafe fn sync(hwnd: HWND, playing: bool) {
    let todo = BAR.with(|b| b.borrow().as_ref().filter(|b| b.shown != playing).map(|b| (b.tb.clone(), play_button(playing, b.play, b.pause))));
    let Some((tb, btn)) = todo else { return };
    if tb.ThumbBarUpdateButtons(hwnd, &[btn]).is_ok() { BAR.with(|b| if let Some(b) = b.borrow_mut().as_mut() { b.shown = playing; }); }
}

fn play_button(playing: bool, play: HICON, pause: HICON) -> THUMBBUTTON {
    if playing { button(ID_PLAY, pause, "Pause") } else { button(ID_PLAY, play, "Play") }
}

fn button(id: u32, icon: HICON, tip: &str) -> THUMBBUTTON {
    let mut b = THUMBBUTTON { dwMask: THB_ICON | THB_TOOLTIP | THB_FLAGS, iId: id, hIcon: icon, dwFlags: THBF_ENABLED, ..Default::default() };
    for (d, c) in b.szTip.iter_mut().zip(tip.encode_utf16()) { *d = c; }
    b
}

/// A glyph as an n×n icon: one grey, the shape in the alpha channel.
unsafe fn glyph(ic: &crate::icons::Icon, n: u32, grey: u8) -> HICON {
    let Some(mut pm) = ts::Pixmap::new(n, n) else { return HICON::default() };
    let k = n as f32 / ic.vb;
    for p in &ic.parts { pm.fill_path(&p.path, &crate::paint(0xffffff, true), ts::FillRule::Winding, ts::Transform::from_scale(k, k), None); }
    let bgra: Vec<u8> = pm.pixels().iter().flat_map(|px| [grey, grey, grey, px.alpha()]).collect();
    let color = CreateBitmap(n as i32, n as i32, 1, 32, Some(bgra.as_ptr() as *const _));
    let mask_bytes = vec![0u8; (n.div_ceil(16) * 2 * n) as usize];
    let mask = CreateBitmap(n as i32, n as i32, 1, 1, Some(mask_bytes.as_ptr() as *const _));
    let icon = CreateIconIndirect(&ICONINFO { fIcon: TRUE, xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color }).unwrap_or_default();
    let _ = DeleteObject(color);
    let _ = DeleteObject(mask);
    icon
}

/// Windows' own parts (the taskbar, its previews) in the light theme.
fn light_theme() -> bool {
    let (mut v, mut sz) = (0u32, 4u32);
    let r = unsafe { RegGetValueW(HKEY_CURRENT_USER, w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"), w!("SystemUsesLightTheme"), RRF_RT_REG_DWORD, None, Some(&mut v as *mut u32 as *mut _), Some(&mut sz)) };
    r.is_ok() && v == 1
}
