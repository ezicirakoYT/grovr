//! Grovr: a music player for Windows, drawn on the CPU (no GPU, no graphics driver in the process).
//! - Frame buffer: the 32-bit DIB of a DirectWrite bitmap render target (CPU memory).
//! - Shapes: tiny-skia rasterizes straight into that DIB. Text: DirectWrite glyphs, cached per string (gamma-exact blend).
//! - Library: SQLite in the "library" folder beside the exe, built by the scanner (scan.rs) from the music folders.
//! - Pages: Albums, Artists, Folders, Tracks; the on-demand side pane (lyrics, queue, settings, equalizer, shortcuts,
//!   about); the app menu; the play bar. Every album opens inline below its row on a calm blurred-cover panel.
//! - WM_PAINT BitBlts the DIB to the window; the frame uses bitsdojo_window's WM_NCCALCSIZE (0% resize jitter).
//! Playback: audio.rs (symphonia decoding, WASAPI output, gapless, ReplayGain, equalizer).
#![windows_subsystem = "windows"]

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::mem::size_of;
use std::time::Instant;
use tiny_skia as ts;
mod icons;
mod library;
mod grid;
mod pages;
mod side;
mod bars;
mod audio;
mod scan;
mod setwin;
mod taskbar;
mod thumb;
mod open;
mod media;
mod playlists;
mod dec;
mod drag;
mod searchbox;
mod watch;
mod tagw;
mod tagedit;
mod discord;
mod share;
mod integrate;
mod tip;
mod net;
mod json;
mod coverfind;
mod card;
mod lyricfind;
mod tagfind;
use library::Library;
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::ProcessStatus::*;
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const TOP: f32 = 36.0; // top bar height
const TY: f32 = TOP / 2.0; // its centre line
const GRID_TOP: f32 = 24.0; // space between the top bar and the first row of covers
const BAR: f32 = 72.0; // play bar height
const PAD: f32 = 32.0;
/// The pages in the order the top bar shows them: (tab, name). Tab numbers stay as they were (0 Albums, 1 Artists,
/// 2 Folders, 3 Tracks, 4 Playlists); Genres came later as 5.
const GENRES: usize = 5;
/// Where the genre page's albums start (under its name and line).
const HEAD_G: f32 = 18.0 + 34.0 + 2.0 + 20.0 + 26.0;
const TABS: [(usize, &str); 6] = [(0, "Albums"), (1, "Artists"), (GENRES, "Genres"), (3, "Tracks"), (2, "Folders"), (playlists::TAB, "Playlists")];
const TILE_MIN: f32 = 168.0;
const GAP_X: f32 = 22.0;
const GAP_Y: f32 = 26.0;
const EDGE: f32 = 6.0;
const SIDE_W: f32 = 340.0; // the on-demand side pane
const LIST_W: f32 = 272.0; // the Artists tab's list
const BAR_TONE: u32 = 0x121212; // both bars: a touch lighter than before, raised by their shadows
const PAGE: u32 = 0x161616; // the page surface under the facets
// Text and icon system: three text tones, one icon tone (plus a brighter one for transport), one line weight.
const T1: u32 = 0xdedede; // primary: titles, the active tab, the time
const T2: u32 = 0x999999; // secondary: artist / album / count / sort value
const T3: u32 = 0x707070; // tertiary: inactive tabs, placeholder, "Sort", Ctrl+F
const ICON: u32 = 0xaaaaaa; // every control icon
const ICON_STRONG: u32 = 0xdedede; // transport (prev / play / next), the panel's play, an active toggle
const LINE: f32 = 1.35; // icon line weight in DIPs, the same whatever the icon's size
const LINE_BIG: f32 = 1.6; // transport icons (22–28 DIPs)
// album panel (the mockup's .exp)
const P_PAD_X: f32 = 26.0;
const P_PAD_TOP: f32 = 18.0;
const P_PAD_BOTTOM: f32 = 20.0;
const P_HEADER: f32 = 45.0; // title line (24) + 2 + artist line (19)
const P_LIST_GAP: f32 = 12.0;
const ROW_H: f32 = 28.0;
const DISC_H: f32 = 26.0;
const COL_W: f32 = 400.0;
const CTX_W: f32 = 210.0;
const TABLE_L: f32 = 40.0; // tables: the left edge of their first column (the playing mark sits before it)
const TABLE_R: f32 = 22.0; // ...and the right margin (the scrollbar)
const SEL_A: u8 = 24; // chosen rows: white at this opacity over whatever surface they're on // the right-click menu's width
const COL_MIN: f32 = 340.0; // the narrowest a track column gets before the panel uses one column fewer
const COL_GAP: f32 = 28.0;
const ROW_MAX: f32 = 560.0; // a track row's widest (a short album's single column shows whole titles)
const SORTS: [&str; 4] = ["Artist", "Title", "Year", "Recently added"];
const REPLAY: [&str; 3] = ["Off", "Track", "Album"];
const BACKGROUNDS: [&str; 3] = ["Faceted", "Plain", "Picture"];
const MENU: [(&str, &str); 4] = [("Equalizer", ""), ("Settings", "Ctrl+,"), ("Keyboard shortcuts", ""), ("About", "")];

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static TEXT_COLOR: Cell<u32> = const { Cell::new(0) }; // COLORREF for the glyph runs being drawn
}
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> { APP.with(|a| a.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f))) }

fn w16(s: &str) -> Vec<u16> { s.encode_utf16().collect() }
/// tiny-skia thinks in RGBA; the DIB is BGRA. Swapping R and B in the colours we hand it makes them agree
/// (decoded cover pixels are already BGRA, so they need no swap).
fn col(hex: u32) -> ts::Color { ts::Color::from_rgba8((hex & 255) as u8, ((hex >> 8) & 255) as u8, ((hex >> 16) & 255) as u8, 255) }
fn cola(hex: u32, a: u8) -> ts::Color { ts::Color::from_rgba8((hex & 255) as u8, ((hex >> 8) & 255) as u8, ((hex >> 16) & 255) as u8, a) }
fn paint(hex: u32, aa: bool) -> ts::Paint<'static> { let mut p = ts::Paint::default(); p.set_color(col(hex)); p.anti_alias = aa; p }
fn painta(hex: u32, a: u8) -> ts::Paint<'static> { let mut p = ts::Paint::default(); p.set_color(cola(hex, a)); p.anti_alias = true; p }
fn colorref(hex: u32) -> u32 { ((hex & 255) << 16) | (hex & 0xff00) | ((hex >> 16) & 255) }
fn fmt_time(s: f32) -> String { let s = s.max(0.0) as u32; if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s % 3600 / 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) } }
/// White at `a` over `base`, as a solid colour (how the mockup's translucent text looks on the panel).
fn tint(base: u32, a: f32) -> u32 {
    let ch = |sh: u32| { let c = ((base >> sh) & 255) as f32; ((c * (1.0 - a) + 255.0 * a).round() as u32) << sh };
    ch(16) | ch(8) | ch(0)
}
/// A readable text colour in the cover's own hue (the panel's artist line, like MusicBee's).
fn hue_text(base: u32) -> u32 {
    let (h, sat, _) = rgb_to_hsl(((base >> 16) & 255) as f32, ((base >> 8) & 255) as f32, (base & 255) as f32);
    let (r, g, b) = hsl_to_rgb(h, (sat * 1.4).clamp(0.18, 0.42), 0.62);
    (r as u32) << 16 | (g as u32) << 8 | b as u32
}

/// RGB (0–255) → HSL (h in 0–1, s and l in 0–1).
fn rgb_to_hsl(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let (r, g, b) = (r / 255.0, g / 255.0, b / 255.0);
    let (mx, mn) = (r.max(g).max(b), r.min(g).min(b));
    let l = (mx + mn) / 2.0;
    if mx - mn < 1e-6 { return (0.0, 0.0, l); }
    let d = mx - mn;
    let s = if l > 0.5 { d / (2.0 - mx - mn) } else { d / (mx + mn) };
    let h = if mx == r { (g - b) / d + if g < b { 6.0 } else { 0.0 } } else if mx == g { (b - r) / d + 2.0 } else { (r - g) / d + 4.0 };
    (h / 6.0, s, l)
}
fn hsl_to_rgb(h: f32, s: f32, l: f32) -> (u8, u8, u8) {
    let q = if l < 0.5 { l * (1.0 + s) } else { l + s - l * s };
    let p = 2.0 * l - q;
    let f = |mut t: f32| { if t < 0.0 { t += 1.0; } if t > 1.0 { t -= 1.0; }
        if t < 1.0 / 6.0 { p + (q - p) * 6.0 * t } else if t < 0.5 { q } else if t < 2.0 / 3.0 { p + (q - p) * (2.0 / 3.0 - t) * 6.0 } else { p } };
    let c = |v: f32| (v * 255.0).round().clamp(0.0, 255.0) as u8;
    (c(f(h + 1.0 / 3.0)), c(f(h)), c(f(h - 1.0 / 3.0)))
}

/// The mockup's --pcd: the cover colour as a deep tone (hsl lightness 16%, saturation ≤ 50%). Unused since the lit row
/// became a faint lift; kept for the dark-text variant.
#[allow(dead_code)]
fn deep(base: u32) -> u32 {
    let (r, g, b) = (((base >> 16) & 255) as f32 / 255.0, ((base >> 8) & 255) as f32 / 255.0, (base & 255) as f32 / 255.0);
    let (mx, mn) = (r.max(g).max(b), r.min(g).min(b));
    let l = (mx + mn) / 2.0;
    let (mut h, mut s) = (0.0, 0.0);
    if mx > mn {
        let d = mx - mn;
        s = if l > 0.5 { d / (2.0 - mx - mn) } else { d / (mx + mn) };
        h = if mx == r { (g - b) / d + if g < b { 6.0 } else { 0.0 } } else if mx == g { (b - r) / d + 2.0 } else { (r - g) / d + 4.0 } / 6.0;
        if mx == r || mx == g { h /= 6.0; }
    }
    let (s, l) = (s.min(0.5), 0.16);
    let q = if l < 0.5 { l * (1.0 + s) } else { l + s - l * s };
    let p = 2.0 * l - q;
    let f = |mut t: f32| { if t < 0.0 { t += 1.0; } if t > 1.0 { t -= 1.0; }
        if t < 1.0 / 6.0 { p + (q - p) * 6.0 * t } else if t < 0.5 { q } else if t < 2.0 / 3.0 { p + (q - p) * (2.0 / 3.0 - t) * 6.0 } else { p } };
    let c = |v: f32| (v * 255.0).round() as u32;
    (c(f(h + 1.0 / 3.0)) << 16) | (c(f(h)) << 8) | c(f(h - 1.0 / 3.0))
}

// ---------- DirectWrite text renderer: forwards glyph runs to the CPU bitmap render target

#[implement(IDWriteTextRenderer)]
struct Renderer { target: IDWriteBitmapRenderTarget, params: IDWriteRenderingParams }

impl IDWritePixelSnapping_Impl for Renderer_Impl {
    fn IsPixelSnappingDisabled(&self, _: *const c_void) -> Result<BOOL> { Ok(FALSE) }
    fn GetCurrentTransform(&self, _: *const c_void, t: *mut DWRITE_MATRIX) -> Result<()> { unsafe { self.target.GetCurrentTransform(t) } }
    fn GetPixelsPerDip(&self, _: *const c_void) -> Result<f32> { unsafe { Ok(self.target.GetPixelsPerDip()) } }
}
impl IDWriteTextRenderer_Impl for Renderer_Impl {
    fn DrawGlyphRun(&self, _: *const c_void, x: f32, y: f32, mode: DWRITE_MEASURING_MODE, run: *const DWRITE_GLYPH_RUN, _: *const DWRITE_GLYPH_RUN_DESCRIPTION, _: Option<&IUnknown>) -> Result<()> {
        unsafe { self.target.DrawGlyphRun(x, y, mode, run, &self.params, COLORREF(TEXT_COLOR.with(|c| c.get())), None) }
    }
    fn DrawUnderline(&self, _: *const c_void, _: f32, _: f32, _: *const DWRITE_UNDERLINE, _: Option<&IUnknown>) -> Result<()> { Ok(()) }
    fn DrawStrikethrough(&self, _: *const c_void, _: f32, _: f32, _: *const DWRITE_STRIKETHROUGH, _: Option<&IUnknown>) -> Result<()> { Ok(()) }
    fn DrawInlineObject(&self, ctx: *const c_void, x: f32, y: f32, obj: Option<&IDWriteInlineObject>, side: BOOL, rtl: BOOL, eff: Option<&IUnknown>) -> Result<()> {
        // the "…" of trimmed text: it draws its glyphs through this same renderer, which we pass along in ctx
        unsafe {
            let raw = ctx as *mut c_void;
            if let (Some(o), Some(me)) = (obj, IDWriteTextRenderer::from_raw_borrowed(&raw)) { o.Draw(Some(ctx), me, x, y, side, rtl, eff)?; }
        }
        Ok(())
    }
}

/// The frame buffer: the DIB behind a DirectWrite bitmap render target, shared by tiny-skia and DirectWrite.
struct Canvas { target: IDWriteBitmapRenderTarget, renderer: IDWriteTextRenderer, dc: HDC, bits: *mut u8, w: u32, h: u32 }
impl Canvas {
    unsafe fn bind(&mut self) {
        self.dc = self.target.GetMemoryDC();
        let hbm = GetCurrentObject(self.dc, OBJ_BITMAP);
        let mut ds = DIBSECTION::default();
        GetObjectW(hbm, size_of::<DIBSECTION>() as i32, Some(&mut ds as *mut _ as *mut c_void));
        assert!(ds.dsBm.bmBitsPixel == 32 && !ds.dsBm.bmBits.is_null(), "unexpected frame buffer");
        self.bits = ds.dsBm.bmBits as *mut u8;
        self.w = ds.dsBm.bmWidth as u32;
        self.h = ds.dsBm.bmHeight as u32;
    }
    fn bytes(&mut self) -> &mut [u8] { unsafe { std::slice::from_raw_parts_mut(self.bits, (self.w * self.h * 4) as usize) } }
}

struct Fmt { left: IDWriteTextFormat, right: IDWriteTextFormat }

/// What makes two drawn strings identical: same text, font, box, alignment, colour and sub-pixel offset.
#[derive(Hash, PartialEq, Eq, Clone)]
struct TextKey { s: Vec<u16>, font: usize, w: u32, h: u32, right: bool, spacing: bool, color: u32, fx: u16, fy: u16 }
/// A string's ClearType coverage (3 bytes per pixel, B G R), cropped to its ink, placed relative to its anchor pixel.
struct Sprite { x0: i32, y0: i32, w: i32, h: i32, a: Vec<u8>, used: u32 }
/// Keeps a cache under `budget` bytes by dropping what was used longest ago (never what `now` drew); trims to 3/4 of
/// the budget so it doesn't run every frame.
fn trim<K: Clone + Eq + std::hash::Hash, V>(m: &mut HashMap<K, V>, used: impl Fn(&V) -> u32, bytes: impl Fn(&V) -> usize, now: u32, budget: usize) {
    let total: usize = m.values().map(&bytes).sum();
    if total <= budget { return; }
    let mut v: Vec<(u32, usize, K)> = m.iter().map(|(k, x)| (now.wrapping_sub(used(x)), bytes(x), k.clone())).collect();
    v.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    let mut left = total;
    for (age, b, k) in v {
        if left <= budget * 3 / 4 || age == 0 { break; }
        m.remove(&k);
        left -= b;
    }
}
/// DirectWrite's blend is linear in gamma space: out = ((1-a)·dst^γ + a·colour^γ)^(1/γ), per channel.
struct Gamma { lin: [u16; 256], inv: Vec<u8> }
impl Gamma {
    fn new(g: f32) -> Gamma {
        let mut lin = [0u16; 256];
        for (i, v) in lin.iter_mut().enumerate() { *v = ((i as f32 / 255.0).powf(g) * 65535.0).round() as u16; }
        let inv = (0..65536u32).map(|i| ((i as f32 / 65535.0).powf(1.0 / g) * 255.0).round() as u8).collect();
        Gamma { lin, inv }
    }
}
unsafe fn text_format(dw: &IDWriteFactory, size: f32, weight: DWRITE_FONT_WEIGHT, align: DWRITE_TEXT_ALIGNMENT) -> Result<IDWriteTextFormat> {
    let f = dw.CreateTextFormat(w!("Segoe UI"), None::<&IDWriteFontCollection>, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("en-us"))?;
    f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
    f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
    f.SetTextAlignment(align)?;
    let sign = dw.CreateEllipsisTrimmingSign(&f)?;
    f.SetTrimming(&DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 }, &sign)?;
    Ok(f)
}
unsafe fn fmt(dw: &IDWriteFactory, size: f32, weight: DWRITE_FONT_WEIGHT) -> Result<Fmt> {
    Ok(Fmt { left: text_format(dw, size, weight, DWRITE_TEXT_ALIGNMENT_LEADING)?, right: text_format(dw, size, weight, DWRITE_TEXT_ALIGNMENT_TRAILING)? })
}
#[derive(Clone)]
struct Text { s: Vec<u16>, font: usize, r: (f32, f32, f32, f32), color: u32, right: bool, spacing: bool }

/// A string's coverage, rendered once: laid out, drawn by DirectWrite into `scratch` over a backdrop that contrasts
/// with it in every channel, and read back through the gamma tables, cropped to its ink. Plain inputs and an owned
/// result, so the UI thread and the text workers make the very same sprite.
unsafe fn make_sprite(dw: &IDWriteFactory, fonts: &[Fmt], scratch: &mut Canvas, gamma: &Gamma, t: &Text, s: f32, gen: u32) -> Option<Sprite> {
    let pad = (6.0 * s).ceil() as i32;
    let (l, tp, r, b) = t.r;
    let (ax, ay) = ((l * s).floor(), (tp * s).floor());
    let lay = layout(dw, fonts, t)?;
    let (pw, ph) = (((r - l) * s).ceil() as i32 + 2 * pad, ((b - tp) * s).ceil() as i32 + 2 * pad);
    if (scratch.w as i32) < pw || (scratch.h as i32) < ph {
        let _ = scratch.target.Resize((scratch.w as i32).max(pw) as u32, (scratch.h as i32).max(ph) as u32);
        scratch.bind();
    }
    // a background that contrasts with the text in every channel keeps the captured coverage precise
    let c = [t.color & 255, t.color >> 8 & 255, t.color >> 16 & 255]; // B G R
    let bgc = c.map(|v| if v >= 128 { 0u8 } else { 255u8 });
    let sw = scratch.w as usize;
    // only where the ink is (DirectWrite's overhang metrics, plus a margin): a short title in a wide column
    // is captured over its own width, not the column's
    let (xa, xb) = match lay.GetOverhangMetrics() {
        Ok(o) => ((((-o.left) * s).floor() as i32 + pad - 3).clamp(0, pw), ((((r - l) + o.right) * s).ceil() as i32 + pad + 3).clamp(0, pw)),
        Err(_) => (0, pw),
    };
    // the backdrop as whole pixels, row by row (the same bytes as setting each channel)
    let px = u32::from_le_bytes([bgc[0], bgc[1], bgc[2], 255]);
    let buf = std::slice::from_raw_parts_mut(scratch.bits as *mut u32, (scratch.w * scratch.h) as usize);
    for y in 0..ph as usize { buf[y * sw + xa as usize..y * sw + xb as usize].fill(px); }
    TEXT_COLOR.with(|cc| cc.set(colorref(t.color)));
    let ctx = scratch.renderer.as_raw() as *const c_void;
    let _ = lay.Draw(Some(ctx), &scratch.renderer, l - (ax - pad as f32) / s, tp - (ay - pad as f32) / s);
    let lin = &gamma.lin;
    let lc = c.map(|v| lin[v as usize] as f32);
    // coverage per channel value: three 256-entry tables instead of float maths per pixel
    let lut: [[u8; 256]; 3] = std::array::from_fn(|k| std::array::from_fn(|v| {
        let lo = lin[v] as f32;
        let a = if bgc[k] == 0 { lo / lc[k].max(1.0) } else { (65535.0 - lo) / (65535.0 - lc[k]).max(1.0) };
        (a.clamp(0.0, 1.0) * 255.0).round() as u8
    }));
    let buf = scratch.bytes();
    let mut cov = vec![0u8; (pw * ph * 3) as usize];
    let (mut x0, mut y0, mut x1, mut y1) = (pw, ph, -1, -1);
    for y in 0..ph { for x in xa..xb {
        let o = (y as usize * sw + x as usize) * 4;
        let (a0, a1, a2) = (lut[0][buf[o] as usize], lut[1][buf[o + 1] as usize], lut[2][buf[o + 2] as usize]);
        if a0 | a1 | a2 == 0 { continue; }
        let ci = ((y * pw + x) * 3) as usize;
        cov[ci] = a0; cov[ci + 1] = a1; cov[ci + 2] = a2;
        x0 = x0.min(x); y0 = y0.min(y); x1 = x1.max(x); y1 = y1.max(y);
    }}
    Some(if x1 < 0 { Sprite { x0: 0, y0: 0, w: 0, h: 0, a: Vec::new(), used: gen } } else {
        let (w, h) = (x1 - x0 + 1, y1 - y0 + 1);
        let mut a = Vec::with_capacity((w * h * 3) as usize);
        for y in y0..=y1 { let o = ((y * pw + x0) * 3) as usize; a.extend_from_slice(&cov[o..o + (w * 3) as usize]); }
        Sprite { x0: x0 - pad, y0: y0 - pad, w, h, a, used: gen }
    })
}
unsafe fn layout(dw: &IDWriteFactory, fonts: &[Fmt], t: &Text) -> Option<IDWriteTextLayout> {
    let f = &fonts[t.font];
    let (l, tp, r, b) = t.r;
    let lay = dw.CreateTextLayout(&t.s, if t.right { &f.right } else { &f.left }, (r - l).max(1.0), (b - tp).max(1.0)).ok()?;
    if t.spacing || t.font == F_TAB || t.font == F_CAPS {
        if let Ok(l1) = lay.cast::<IDWriteTextLayout1>() { let _ = l1.SetCharacterSpacing(0.0, if t.font == F_CAPS { 0.6 } else { 0.75 }, 0.0, DWRITE_TEXT_RANGE { startPosition: 0, length: t.s.len() as u32 }); }
    }
    Some(lay)
}
type TextJob = (usize, Text, f32, u32);
/// Strings rasterized side by side: workers with their own DirectWrite fonts, bitmap target and renderer (made on
/// their own thread; nothing COM crosses threads, only the string's description and its finished sprite). A frame
/// hands over every string it hasn't drawn before, makes its share on the UI thread, and waits.
struct TextPool { jobs: std::sync::Arc<std::sync::Mutex<std::sync::mpsc::Receiver<TextJob>>>, tx: std::sync::mpsc::Sender<TextJob>, done: std::sync::mpsc::Receiver<(usize, Option<Sprite>)> }
impl TextPool {
    fn new() -> TextPool {
        let (tx, rx) = std::sync::mpsc::channel::<TextJob>();
        let (dtx, done) = std::sync::mpsc::channel();
        let jobs = std::sync::Arc::new(std::sync::Mutex::new(rx));
        let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).saturating_sub(1).clamp(1, 4);
        for _ in 0..n {
            let (jobs, dtx) = (jobs.clone(), dtx.clone());
            let _ = std::thread::Builder::new().name("text".into()).stack_size(256 << 10).spawn(move || unsafe {
                let Some((dw, fonts, mut scratch, gamma)) = (|| -> Result<_> {
                    let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
                    let params = dw.CreateRenderingParams()?;
                    let gamma = Gamma::new(params.GetGamma());
                    let st = dw.GetGdiInterop()?.CreateBitmapRenderTarget(HDC::default(), 64, 64)?;
                    let renderer: IDWriteTextRenderer = Renderer { target: st.clone(), params }.into();
                    let mut sc = Canvas { target: st, renderer, dc: HDC::default(), bits: std::ptr::null_mut(), w: 0, h: 0 };
                    sc.bind();
                    Ok((dw.clone(), make_fonts(&dw)?, sc, gamma))
                })().ok() else { return };
                let mut scale = 0.0f32;
                loop {
                    let job = { let Ok(rx) = jobs.lock() else { return }; match rx.recv() { Ok(j) => j, Err(_) => return } };
                    let (i, t, s, gen) = job;
                    if s != scale { let _ = scratch.target.SetPixelsPerDip(s); scale = s; }
                    let sp = make_sprite(&dw, &fonts, &mut scratch, &gamma, &t, s, gen);
                    if dtx.send((i, sp)).is_err() { return; }
                }
            });
        }
        TextPool { jobs, tx, done }
    }
}

/// Draw one of the design's icons with its top-left at (x, y) DIPs and the given size in DIPs.
fn draw_icon(pm: &mut ts::PixmapMut, ic: &icons::Icon, x: f32, y: f32, size: f32, color: u32, s: f32) { draw_icon_dy(pm, ic, x, y, size, color, s, 0.0) }
/// The same, into a pixmap that starts `dy` pixels down the canvas (the rows a glide frame draws).
fn draw_icon_dy(pm: &mut ts::PixmapMut, ic: &icons::Icon, x: f32, y: f32, size: f32, color: u32, s: f32, dy: f32) {
    let k = size * s / ic.vb;
    let t = ts::Transform::from_scale(k, k).post_translate((x * s).round(), (y * s).round() - dy);
    for p in &ic.parts {
        match p.stroke {
            Some(wd) => {
                let _ = wd; // the SVG's own width is replaced by the shared line weight
                let st = ts::Stroke { width: (if size >= 22.0 { LINE_BIG } else { LINE }) * ic.vb / size, line_cap: ts::LineCap::Round, line_join: if p.round_join { ts::LineJoin::Round } else { ts::LineJoin::Miter }, ..Default::default() };
                pm.stroke_path(&p.path, &paint(color, true), &st, t, None);
            }
            None => pm.fill_path(&p.path, &paint(color, true), ts::FillRule::Winding, t, None),
        }
    }
}

/// Rounded rectangle in pixels; corners on a clipped edge are left square (that edge is hidden anyway).
fn rrect_path(l: f32, t: f32, r: f32, b: f32, rad: f32, round_top: bool, round_bottom: bool) -> Option<ts::Path> {
    let (rt, rb) = (if round_top { rad } else { 0.0 }, if round_bottom { rad } else { 0.0 });
    let mut pb = ts::PathBuilder::new();
    pb.move_to(l + rt, t); pb.line_to(r - rt, t); pb.quad_to(r, t, r, t + rt);
    pb.line_to(r, b - rb); pb.quad_to(r, b, r - rb, b); pb.line_to(l + rb, b); pb.quad_to(l, b, l, b - rb);
    pb.line_to(l, t + rt); pb.quad_to(l, t, l + rt, t); pb.close();
    pb.finish()
}

/// Soft shadow under/over a bar edge: a vertical gradient from black (alpha 120) to nothing.
fn shadow(pm: &mut ts::PixmapMut, from_y: f32, to_y: f32, x0: f32, x1: f32) {
    let stops = vec![ts::GradientStop::new(0.0, ts::Color::from_rgba8(0, 0, 0, 120)), ts::GradientStop::new(0.45, ts::Color::from_rgba8(0, 0, 0, 40)), ts::GradientStop::new(1.0, ts::Color::from_rgba8(0, 0, 0, 0))];
    let (y0, y1) = (from_y.min(to_y), from_y.max(to_y));
    if let (Some(sh), Some(r)) = (ts::LinearGradient::new(ts::Point::from_xy(0.0, from_y), ts::Point::from_xy(0.0, to_y), stops, ts::SpreadMode::Pad, ts::Transform::identity()), ts::Rect::from_ltrb(x0, y0, x1, y1)) {
        let mut p = ts::Paint::default(); p.shader = sh; p.anti_alias = false;
        pm.fill_rect(r, &p, ts::Transform::identity(), None);
    }
}

/// The background repeats this often down a list (DIPs, 9 cells): it is anchored to the content and scrolls with it,
/// so it has to tile seamlessly for a list of any length.
const FACET_PERIOD: f32 = 1350.0;
/// The faceted background, baked (examples/bake_art.rs): grey, one period tall and FACET_W DIPs wide, 1 px per DIP.
const FACETS: &[u8] = include_bytes!("../../../assets/facets.png");
const FACET_W: f32 = 2600.0;
/// `row` widened to `w` by reflecting it at its right end (then its left, and so on): a canvas wider than the baked
/// art continues it without a seam.
fn mirror_out(row: &[u8], w: usize, bpp: usize, at_left: bool) -> Vec<u8> {
    let n = row.len() / bpp;
    if n == 0 || n >= w { return row.to_vec(); }
    let mut out = Vec::with_capacity(w * bpp);
    for i in 0..w {
        let (k, r) = (i / n, i % n);
        let mut x = if k % 2 == 0 { r } else { n - 1 - r };
        if at_left { x = n - 1 - x; }
        out.extend_from_slice(&row[x * bpp..x * bpp + bpp]);
    }
    if at_left { let mut o = Vec::with_capacity(out.len()); for px in out.chunks_exact(bpp).rev() { o.extend_from_slice(px); } o } else { out }
}

/// The app's mark at the top left: its icon (a groove cut in smoked glass), the hand-drawn small sizes; the one at or
/// above the size needed is scaled to it.
const MARK: [(u32, &[u8]); 4] = [(24, include_bytes!("../../../assets/mark_24.png")), (32, include_bytes!("../../../assets/mark_32.png")),
    (48, include_bytes!("../../../assets/mark_48.png")), (256, include_bytes!("../../../assets/app_256.png"))];
pub(crate) const MARK_DIP: f32 = 24.0;

fn cpu_time() -> u64 {
    unsafe {
        let (mut c, mut e, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
        let _ = GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u);
        let f = |t: FILETIME| ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64;
        f(k) + f(u)
    }
}


// ---------- images

/// Decode an image (JPEG/PNG bytes) straight to w×h pixels (WIC, high-quality cubic), premultiplied BGRA.
/// A track's own art is ready for the play bar.
const WM_ART: u32 = 0x8000 + 9;
/// playing_px's key while the album's cover stands in for the track's own art.
pub(crate) const ART_WAIT: u64 = 1 << 63;

unsafe fn decode_at(wic: &IWICImagingFactory, bytes: &[u8], w: u32, h: u32) -> Option<ts::Pixmap> {
    let stream = wic.CreateStream().ok()?;
    stream.InitializeFromMemory(bytes).ok()?;
    let dec = wic.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand).ok()?;
    let frame = dec.GetFrame(0).ok()?;
    let scaler = wic.CreateBitmapScaler().ok()?;
    scaler.Initialize(&frame, w, h, WICBitmapInterpolationModeHighQualityCubic).ok()?;
    let conv = wic.CreateFormatConverter().ok()?;
    conv.Initialize(&scaler, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None::<&IWICPalette>, 0.0, WICBitmapPaletteTypeMedianCut).ok()?;
    let mut buf = vec![0u8; (w * h * 4) as usize];
    conv.CopyPixels(std::ptr::null(), w * 4, &mut buf).ok()?;
    ts::Pixmap::from_vec(buf, ts::IntSize::from_wh(w, h)?)
}
/// Decode to cover w×h ("object-fit: cover"), cropped around a vertical focus (0 top … 1 bottom). Only the crop is
/// scaled and converted (WIC pulls just the rows it needs): the same pixels as scaling the whole image and cutting
/// them out, at a fraction of the work for a wide band from a tall picture.
unsafe fn decode_fill(wic: &IWICImagingFactory, bytes: &[u8], w: u32, h: u32, focus_y: f32) -> Option<ts::Pixmap> {
    let stream = wic.CreateStream().ok()?;
    stream.InitializeFromMemory(bytes).ok()?;
    let dec = wic.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand).ok()?;
    let frame = dec.GetFrame(0).ok()?;
    let (mut sw, mut sh) = (0, 0);
    frame.GetSize(&mut sw, &mut sh).ok()?;
    let k = (w as f32 / sw as f32).max(h as f32 / sh as f32);
    let (fw, fh) = (((sw as f32 * k).ceil() as u32).max(w), ((sh as f32 * k).ceil() as u32).max(h));
    let (ox, oy) = ((fw - w) / 2, ((fh - h) as f32 * focus_y) as u32);
    let scaler = wic.CreateBitmapScaler().ok()?;
    scaler.Initialize(&frame, fw, fh, WICBitmapInterpolationModeHighQualityCubic).ok()?;
    let conv = wic.CreateFormatConverter().ok()?;
    conv.Initialize(&scaler, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None::<&IWICPalette>, 0.0, WICBitmapPaletteTypeMedianCut).ok()?;
    let mut buf = vec![0u8; (w * h * 4) as usize];
    let rc = WICRect { X: ox as i32, Y: oy as i32, Width: w as i32, Height: h as i32 };
    conv.CopyPixels(&rc, w * 4, &mut buf).ok()?;
    ts::Pixmap::from_vec(buf, ts::IntSize::from_wh(w, h)?)
}
/// What a pooled decode is for: a grid cover, or a round picture (key, px).
#[derive(Clone, Copy)]
pub(crate) enum Want { Tile(u64), Thumb(u64, u32) }
/// How a pooled job decodes its file: to w×h (decode_at), or cover-fit and cropped (decode_fill).
#[derive(Clone, Copy)]
pub(crate) enum Dec { At(u32, u32), Fill(u32, u32, f32) }
type DecJob = (usize, std::path::PathBuf, Dec);
/// Covers decoded side by side on worker threads (each with its own WIC factory, created once). A frame hands over
/// everything it is missing at once, decodes its share on the UI thread too, and waits: what it draws is unchanged,
/// only sooner (a dozen new covers took ~50 ms one after another).
pub(crate) struct DecodePool { jobs: std::sync::Arc<std::sync::Mutex<std::sync::mpsc::Receiver<DecJob>>>, tx: std::sync::mpsc::Sender<DecJob>, done: std::sync::mpsc::Receiver<(usize, Option<ts::Pixmap>)> }
unsafe fn decode_job(wic: &IWICImagingFactory, path: &std::path::Path, d: Dec) -> Option<ts::Pixmap> {
    let bytes = std::fs::read(path).ok()?;
    match d { Dec::At(w, h) => decode_at(wic, &bytes, w, h), Dec::Fill(w, h, f) => decode_fill(wic, &bytes, w, h, f) }
}
impl DecodePool {
    fn new() -> DecodePool {
        let (tx, rx) = std::sync::mpsc::channel::<DecJob>();
        let (dtx, done) = std::sync::mpsc::channel();
        let jobs = std::sync::Arc::new(std::sync::Mutex::new(rx));
        let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).saturating_sub(1).clamp(1, 4);
        for _ in 0..n {
            let (jobs, dtx) = (jobs.clone(), dtx.clone());
            let _ = std::thread::Builder::new().name("decode".into()).stack_size(256 << 10).spawn(move || unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let Ok(wic) = CoCreateInstance::<_, IWICImagingFactory>(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) else { return };
                loop {
                    let job = { let Ok(rx) = jobs.lock() else { return }; match rx.recv() { Ok(j) => j, Err(_) => return } };
                    let px = decode_job(&wic, &job.1, job.2);
                    if dtx.send((job.0, px)).is_err() { return; }
                }
            });
        }
        DecodePool { jobs, tx, done }
    }
    /// Decodes every job (in order of the results); `wic` is the calling thread's factory.
    unsafe fn run(&self, wic: &IWICImagingFactory, list: Vec<(std::path::PathBuf, Dec)>) -> Vec<Option<ts::Pixmap>> {
        let n = list.len();
        let mut out: Vec<Option<ts::Pixmap>> = (0..n).map(|_| None).collect();
        for (i, (p, d)) in list.into_iter().enumerate() { let _ = self.tx.send((i, p, d)); }
        let mut got = 0;
        // the UI thread takes jobs too, then waits for the rest (try_lock: an idle worker waits for jobs holding the
        // lock, and when it does the queue is empty anyway)
        loop {
            let job = self.jobs.try_lock().ok().and_then(|rx| rx.try_recv().ok());
            let Some((i, p, d)) = job else { break };
            out[i] = decode_job(wic, &p, d); got += 1;
        }
        while got < n { match self.done.recv() { Ok((i, px)) => { out[i] = px; got += 1; } Err(_) => break } }
        out
    }
}

/// `grid` enlarged `g` times (bilinear) into `img`, in bands of rows drawn side by side on a few threads. Each band is
/// the same draw moved up by its first row (a whole number of pixels: every sample lands where it did, to the bit), so
/// the image is the one a single draw makes — the panel's wash is rebuilt at every step of a resize.
fn upscale(grid: &ts::Pixmap, img: &mut ts::Pixmap, g: f32) {
    let paint = ts::PixmapPaint { quality: ts::FilterQuality::Bilinear, blend_mode: ts::BlendMode::Source, ..Default::default() };
    let (iw, ih) = (img.width() as usize, img.height() as usize);
    let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).clamp(1, 8).min(ih / 64).max(1);
    if n == 1 { img.draw_pixmap(0, 0, grid.as_ref(), &paint, ts::Transform::from_scale(g, g), None); return; }
    let band = ih.div_ceil(n);
    let src = grid.as_ref();
    std::thread::scope(|sc| {
        for (k, rows) in img.data_mut().chunks_mut(band * iw * 4).enumerate() {
            sc.spawn(move || {
                let Some(mut pm) = ts::PixmapMut::from_bytes(rows, iw as u32, (rows.len() / (iw * 4)) as u32) else { return };
                let t = if k == 0 { ts::Transform::from_scale(g, g) } else { ts::Transform::from_scale(g, g).post_translate(0.0, -((k * band) as f32)) };
                pm.draw_pixmap(0, 0, src, &paint, t, None);
            });
        }
    });
}

/// Nearest-neighbour scaled copy (only while a window edge is being dragged), clipped vertically to [y0, y1).
fn blit_scaled(dst: &mut [u8], dw: i32, dh: i32, src: &ts::Pixmap, x: i32, y: i32, size: i32, y0: i32, y1: i32) {
    let (sw, sh) = (src.width() as i32, src.height() as i32);
    let (ya, yb) = (y.max(y0).max(0), (y + size).min(y1).min(dh));
    let (xa, xb) = (x.max(0), (x + size).min(dw));
    if xa >= xb || ya >= yb || size <= 0 { return; }
    let d = unsafe { std::slice::from_raw_parts_mut(dst.as_mut_ptr() as *mut u32, dst.len() / 4) };
    let s = unsafe { std::slice::from_raw_parts(src.data().as_ptr() as *const u32, (sw * sh) as usize) };
    let cols: Vec<usize> = (xa..xb).map(|c| ((c - x) * sw / size) as usize).collect();
    for yy in ya..yb {
        let sr = (((yy - y) * sh / size) * sw) as usize;
        let dr = (yy * dw) as usize;
        for (k, &sc) in cols.iter().enumerate() { d[dr + xa as usize + k] = s[sr + sc]; }
    }
}

/// A premultiplied sprite blended over the canvas at (x, y) px, only within rows [y0, y1): one fixed per-pixel formula,
/// so a sprite drawn in pieces (strips of a glide frame) is exactly the sprite drawn whole.
fn composite(dst: &mut [u8], dw: i32, dh: i32, src: &ts::Pixmap, x: i32, y: i32, y0: i32, y1: i32) {
    let (sw, sh) = (src.width() as i32, src.height() as i32);
    let (ya, yb) = (y.max(y0).max(0), (y + sh).min(y1).min(dh));
    let (xa, xb) = (x.max(0), (x + sw).min(dw));
    if xa >= xb || ya >= yb { return; }
    let s = src.data();
    for yy in ya..yb {
        for xx in xa..xb {
            let si = (((yy - y) * sw + (xx - x)) * 4) as usize;
            let sa = s[si + 3] as u32;
            if sa == 0 { continue; }
            let di = ((yy * dw + xx) * 4) as usize;
            for k in 0..3 { dst[di + k] = (s[si + k] as u32 + (dst[di + k] as u32 * (255 - sa) + 127) / 255).min(255) as u8; }
        }
    }
}

/// Row-by-row copy of an opaque, already-sized image, clipped vertically to [y0, y1).
/// Copies `src` at (x, y) stretched to `full` rows tall (nearest row), only rows [y0, y1).
fn blit_rows(dst: &mut [u8], dw: i32, dh: i32, src: &ts::Pixmap, x: i32, y: i32, full: i32, y0: i32, y1: i32) {
    let (sw, sh) = (src.width() as i32, src.height() as i32);
    let (ya, yb) = (y.max(y0).max(0), (y + full).min(y1).min(dh));
    let (xa, xb) = (x.max(0), (x + sw).min(dw));
    if xa >= xb || ya >= yb || full <= 0 { return; }
    let d = unsafe { std::slice::from_raw_parts_mut(dst.as_mut_ptr() as *mut u32, dst.len() / 4) };
    let s = unsafe { std::slice::from_raw_parts(src.data().as_ptr() as *const u32, (sw * sh) as usize) };
    for yy in ya..yb {
        let sr = ((((yy - y) as i64 * sh as i64) / full as i64).min(sh as i64 - 1) * sw as i64) as usize;
        let dr = (yy * dw) as usize;
        d[dr + xa as usize..dr + xb as usize].copy_from_slice(&s[sr + (xa - x) as usize..sr + (xb - x) as usize]);
    }
}
#[allow(dead_code)]
fn blit(dst: &mut [u8], dw: i32, dh: i32, src: &ts::Pixmap, x: i32, y: i32, y0: i32, y1: i32) {
    let (sw, sh) = (src.width() as i32, src.height() as i32);
    let (ya, yb) = (y.max(y0).max(0), (y + sh).min(y1).min(dh));
    let (xa, xb) = (x.max(0), (x + sw).min(dw));
    if xa >= xb || ya >= yb { return; }
    let s = src.data();
    let n = ((xb - xa) * 4) as usize;
    for yy in ya..yb {
        let di = ((yy * dw + xa) * 4) as usize;
        let si = (((yy - y) * sw + (xa - x)) * 4) as usize;
        dst[di..di + n].copy_from_slice(&s[si..si + n]);
    }
}

// ---------- state

#[derive(Clone, Copy, PartialEq)]
enum Hot { None, Min, Max, Close, Menu(usize), Ctx(usize), Sug(usize), Drop(usize) }

/// Areas that scroll on their own.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Region { Main = 0, List = 1, Detail = 2, Side = 3 }

/// Positions inside scrolling content: fixed point, 1/256 of a device pixel, 128-bit. A 64-bit row count times any
/// row height fits with room to spare, so every list scrolls exactly — row 10 or row 874,597,492,462 alike.
type Fx = i128;
const FX: Fx = 256;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Pane { Lyrics, Queue, Eq, Keys, About }

#[derive(Clone, Copy, PartialEq, Debug)]
enum Click {
    Block, // a surface that only swallows the click (the bars, the side pane, the menu)
    AppMenu, MenuItem(usize), Tab(usize), Sort, Search,
    SearchClear, Sug(u8), RecentDel(u8), SugPanel, UseMusic, GenreRow(u64), GenrePlay(u64), AutoDj,
    TagField(u8), TagCover(u8), TagSave, TagCancel,
    CoverTile(u8), CoverSearch, CoverUse, CoverNext, CoverCancel,
    LyrRow(u32), LyrTick(u32), LyrSave, LyrCancel, // the lyrics finder's song, its tick, Save, Cancel
    TagfRel(u8), TagfField(u8), TagfSearch, TagfApply, TagfCancel, // the tag finder's release, kind of change, Search, Apply, Cancel
    // the cover finder's results, Search, Use this cover, Next without a cover, Cancel
    // the tag editor's field, cover buttons (0 change, 1 remove), Save, Cancel // the search box's ×, a suggestion, a recent search's ×, the suggestions' surface
    // Tile: an album and its rank in the grid's list
    Tile(u64, u64), PanelClose, PanelPlay(u64), Track(u64, u64, u8), ArtistRow(u64), ArtistPlay(u64), ArtistShuffle(u64),
    SideClose, Toggle(u8), Pick(u8), DropItem(u8), EqOn, CtxItem(usize), AddFolder, RemoveFolder(u8), RemoveShare(u8), SetPage(u8), Also(u8), Rescan, ChooseBg, EqReset, EqBand(u8), QueueRow(u64), Goto, Folder(u64), Lyric(u32),
    Prev, PlayPause, Next, Heart, Star(u8), Seek, Vol, Mute, Shuffle, Repeat, Lyrics, Queue, EqPane,
    Thumb(Region),
    Pl(playlists::PlClick), // the Playlists tab's list and header
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Drag { Seek, Vol, Eq(u8), Thumb(Region, f32), Rows, Text, Queue }

/// The right-click menu: where it opens, its items, the tracks it acts on, the album they're from, and whether it's a
/// whole album (a cover) rather than chosen rows.
/// qi: the queue row it was opened on (the side pane's Queue), if it was.
struct CtxMenu { x: f32, y: f32, items: Vec<(&'static str, Act)>, tracks: Vec<u64>, album: u64, whole: bool, qi: Option<u64> }
#[derive(Clone, Copy, PartialEq, Debug)]
enum Act { Play, PlayNext, Queue, Album, Artist, Folder, AddTo, Unlist, Rename, Delete, Dj(u8), Tags, Unqueue, FindOnline, FindCover, FindLyrics, FindTags }

/// Where Auto DJ picks from. A genre is kept by name (ids change with a rescan).
#[derive(Clone, PartialEq, Debug)]
enum Dj { Similar, Library, Genre(String), Search(String) }

/// bg: 0 the faceted texture, 1 plain, 2 a picture (bg_path); folders: the music folders the library is scanned from
struct Prefs { gapless: bool, replay: usize, device: Option<String>, exclusive: bool, bg: u8, bg_path: String, folders: Vec<String>, discord: bool, share: Vec<share::App>, also: Vec<String> }

/// What's playing next. A list (an album, an artist), or the whole library shuffled — that one is a seeded
/// permutation computed on demand, so shuffling 10M tracks costs no memory.
enum Queue { List(Vec<u64>), All { n: u64, seed: u64 } }
impl Queue {
    fn len(&self) -> u64 { match self { Queue::List(v) => v.len() as u64, Queue::All { n, .. } => *n } }
    fn get(&self, i: u64) -> Option<u64> {
        match self { Queue::List(v) => v.get(i as usize).copied(), Queue::All { n, seed } => (i < *n).then(|| permute(i, *n, *seed)) }
    }
}
/// A bijection on [0, n): a 4-round Feistel network on the next even power of two, cycle-walked back into range.
fn permute(i: u64, n: u64, seed: u64) -> u64 {
    let bits = 64 - (n.max(2) - 1).leading_zeros();
    let half = bits.div_ceil(2).max(1);
    let mask = (1u64 << half) - 1;
    let mut x = i;
    loop {
        let (mut l, mut r) = (x >> half, x & mask);
        for round in 0..4u64 {
            let mut h = r ^ seed.wrapping_mul(0x9e37_79b9_7f4a_7c15).wrapping_add(round.wrapping_mul(0xbf58_476d_1ce4_e5b9));
            h ^= h >> 30; h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9); h ^= h >> 27; h = h.wrapping_mul(0x94d0_49bb_1331_11eb); h ^= h >> 31;
            let nl = r; r = l ^ (h & mask); l = nl;
        }
        x = (l << half) | r;
        if x < n { return x; }
    }
}

struct PanelBg { album: u64, w: u32, h: u32, img: ts::Pixmap, avg: u32 }
/// The artist page's header band: backdrop (or the artist's colour) fading into the page.
struct Hero { w: u32, h: u32, img: ts::Pixmap }
/// The lyrics pane's motion: every line's top and height (laid out once per track and width), the scroll it glides
/// with, and the change of current line it fades through.
struct LyrAnim { track: u64, width: i32, tops: Vec<f32>, hs: Vec<f32>, off: f32, cur: Option<usize>, prev: Option<usize>, t: Instant, last: Instant }
impl Default for LyrAnim { fn default() -> Self { LyrAnim { track: u64::MAX, width: 0, tops: Vec::new(), hs: Vec::new(), off: f32::NAN, cur: None, prev: None, t: Instant::now(), last: Instant::now() } } }
struct Cover { img: ts::Pixmap, draft: bool, used: u32 }
/// A scrollable area's view rectangle (DIPs) and its content height.
struct Scroller { region: Region, x: f32, y: f32, w: f32, h: f32, content: Fx }

struct App {
    ic: icons::Icons,
    hwnd: HWND,
    s: f32,
    w: f32, h: f32,
    dw: IDWriteFactory,
    wic: IWICImagingFactory,
    canvas: Canvas,
    scratch: Canvas, // small offscreen target where a string is rendered once to capture its coverage
    sprites: HashMap<TextKey, Sprite>,
    sprite_gen: u32,
    gamma: Gamma,
    fonts: Vec<Fmt>,
    mark: Option<ts::Pixmap>, // the top-left mark at this scale (decoded once)
    lib: Library,
    // images
    tiles: HashMap<u64, Cover>,  // grid covers at tile size (album id)
    thumbs: HashMap<(u64, u32), Cover>, // small images by (key, px): album covers (album id), artist pictures (PIC | artist)
    frame: u32,
    prefetch: Vec<u64>, // covers of the rows just outside the view, decoded while the app is idle
    prefetch_px: u32,
    playing_px: Option<(u64, ts::Pixmap)>, // the play bar's picture: (track, or track | ART_WAIT while its own art is read)
    /// The playing track's own art, read and decoded on a thread: (track, size, picture or None when it carries none)
    art_job: std::sync::Arc<std::sync::Mutex<Option<(u64, u32, Option<ts::Pixmap>)>>>,
    art_req: (u64, u32),
    panel_bg: Option<PanelBg>,
    hero: Option<Hero>,
    bg_grey: Option<(u32, u32, f32, Vec<u8>)>, // half-res background, one period tall (width, height, scale, grey bytes)
    strip: Option<(f32, f32)>, // DIPs: while a glide frame draws only the strip that scrolled in
    text_pool: Option<TextPool>, // started the first time a layer has several new strings at once
    pool: Option<DecodePool>, // started the first time a frame needs several covers at once
    small: HashMap<u64, ts::Pixmap>, // an album's cover at 8×8 (its panel's surface is made from it)
    warm: Option<Vec<usize>>, // the tabs the launch warm-up (timer 8) has still to draw, last first
    widths: RefCell<HashMap<(Vec<u16>, usize), f32>>, // text_w's answers (DIPs; the same at any scale)
    caps: RefCell<HashMap<usize, f32>>, // cap_mid's answers, per font
    icon_sprites: RefCell<HashMap<(usize, u32, u32), ts::Pixmap>>,
    shape_sprites: RefCell<HashMap<(u32, u32, u32, u8), ts::Pixmap>>, // row backgrounds (size, colour, alpha) // page icons, rendered once per icon, colour and size
    strip_pad: i32, // pixels shapes may rasterize past the strip (put back afterwards), so its edges cut nothing
    text_clip: Option<(f32, f32)>, // DIPs: the rows page text may cover (it slides under the bars, cut at their edge)
    text_clip_x: Option<(f32, f32)>, // DIPs: the columns a sliding play-bar line is cut to
    marquee: (u64, Instant), // the track whose too-long lines slide, and when it started (they rest first)
    under: Vec<(i32, i32, i32, i32, Vec<u32>)>, // pixels saved under the overlays (thumbs, shadows) of the page
    drawn: Option<(usize, f32, f32, Fx, Fx)>, // what the page pixels show: (tab, content width, scale, Main position, List position)
    // navigation
    tab: usize,
    sort: usize,
    open: Option<u64>,     // the open album (Albums, Folders)
    reveal: bool,          // scroll the open album into view on the next render
    show_panel: bool,      // scroll just enough that a panel opened by a click is in view
    tile_hold: Option<(u64, f32)>, // a clicked cover and the screen row (DIPs) it must stay on as the layout changes
    art_sel: Option<u64>,  // the selected artist
    art_alb: Option<u64>,  // the open album on the artist page (and on the genre page)
    gen_sel: Option<u64>,  // the chosen genre
    folder: u64,           // the folder the Folders tab shows (0: the library's root)
    list_reveal: bool,
    pos: [Fx; 4], target: [Fx; 4], // per Region: where each area is, and where it's gliding to
    anim_t: Instant,
    scrollers: Vec<Scroller>,
    goto: Option<Vec<u16>>, // "Go to" being typed (the row number), shown in place of the count
    goto_row: Option<u64>,  // a row to jump to on the next frame (0-based)
    // search
    query: Vec<u16>, sq: library::Query, caret: usize, focus: bool, caret_on: bool, sb: searchbox::SearchState,
    // panes
    pane: Option<Pane>,
    menu: bool,
    // playback (simulated clock)
    queue: Queue, qi: u64, pos_s: f32, playing: bool,
    scan_again: bool, // a rescan was asked for while one ran
    outside_done: std::sync::Arc<std::sync::Mutex<Vec<(u64, scan::Tags)>>>, // outside songs' tags read off the thread (open.rs)
    burst: Option<(Vec<std::path::PathBuf>, Vec<std::path::PathBuf>)>, // opened just now, and what more launches brought since (open.rs)
    out_drag: Option<drag::Pending>, // a press that may become dragging files out of the window
    card_art: Option<(u64, ts::Pixmap)>, // the taskbar preview card's art: (track, picture)
    win_title: u64, // the track the window title names (the taskbar preview and Alt+Tab show it)
    /// The audio engine; the generation of the last Play sent (0: none); whether it has started sounding; the queue
    /// index handed over as the next track; failures in a row (to stop when nothing opens); what the engine was last told
    tick_ms: u32,
    lyr: LyrAnim, // the lyrics pane's glide and fade
    wheel_dirty: Option<Region>,
    /// The drag in progress, for player.log: (moves, frames, slowest frame ms, when it began)
    drag_log: (u32, u32, f32, Option<Instant>), // the wheel moved this area but the burst isn't over: not drawn yet
    /// The settings page (over the library); the chosen rows, the row a Shift+click extends from (list, index); the
    /// right-click menu
    find: Option<coverfind::CoverFind>, // the cover finder's card
    lyr_find: Option<lyricfind::LyricFind>, tag_find: Option<tagfind::TagFind>, // the lyrics and tag finders' cards
    find_sub: bool, // the right-click menu's Find online submenu is open
    tags: Option<tagedit::TagEdit>, pick_cover: bool, // the tag editor, and its cover picker to open after the click
    quiet_until: Option<Instant>, // the folder watcher's news is let pass until then (Grovr's own tag writes)
    listen: Option<(u64, f32)>, // the track being heard and the furthest point reached in it (plays and skips)
    pick_folder: bool, // a folder picker to open once the click is handled (the welcome screen's button)
    setwin: Option<setwin::SetWin>, scan_prog: Option<std::sync::Arc<scan::Progress>>, scan_msg: String,
    bg_img: Option<(String, u32, u32, Vec<u32>)>, // the background picture at the frame's size, dimmed: (file, w, h, pixels)
    selected: HashSet<u64>, anchor: Option<(u8, u64)>, ctx: Option<CtxMenu>,
    drop: Option<side::DropList>, // an open dropdown (Sort, or one of Settings' choices)
    sel_albums: HashMap<u64, u64>, album_anchor: Option<u64>, album_list: Option<library::List>, dbl_tile: bool, // chosen albums (album → rank), the Shift anchor, the grid's list
    au: audio::Engine, gen: u32, au_started: bool, next_q: Option<u64>, errs: u32, synced: Option<(f32, bool, [i8; 10], usize, bool, Option<String>, bool)>,
    shuffle: bool, repeat: u8, vol: f32, muted: bool,
    unshuffled: Option<Vec<u64>>, // the queue's order before shuffle was turned on (turning it off puts it back)
    dj_choices: (Option<String>, Option<String>), // the genre and search Auto DJ's menu offered
    autodj: bool, dj: Dj,         // Auto DJ keeps the queue topped up from its source
    eq: [i8; 10], eq_on: bool, prefs: Prefs, rng: u64,
    lyrics: Option<(u64, Vec<(f32, String)>)>, // the playing track's synced lyrics
    lyric_line: Option<usize>,
    // pointer
    hits: Vec<((f32, f32, f32, f32), Click)>,      // the bars, the side pane, the menu (on top)
    page_hits: Vec<((f32, f32, f32, f32), Click)>, // the page (under them; redrawn alone while scrolling)
    paging: bool,
    full_gen: u32, // the text-cache generation of the last full frame
    scroll_ms: f32,
    tab_x: Vec<(f32, f32)>,
    head_w: (f32, f32, f32, f32), // top bar labels: count, "Sort", sort value (DIPs; the last is unused)
    hot: Hot,
    tracking: bool,
    live: bool,
    drag: Option<Drag>,
    qdrag: Option<side::QDrag>, // an Up next row held to be moved (Drag::Queue)
    full_ms: f32,
    prof: Vec<(&'static str, f32)>, // per-phase timings of the last full render (benchmark)
    bar_ms: f32,
    stats: Option<Vec<u16>>, // RT_STATS=1 shows memory / CPU / frame times in the top bar (for measuring)
    cpu_last: (u64, Instant),
    pl: playlists::PlState, // the Playlists tab
    tip: Option<tip::Tip>, tip_pt: (f32, f32), tip_gone: Option<Instant>, // the tooltip on show, where the pointer rests, when the last one went
    cuts: Vec<((f32, f32, f32, f32), Vec<u16>)>, page_cuts: Vec<((f32, f32, f32, f32), Vec<u16>)>, // lines drawn cut short (their boxes), for tooltips
    discord: discord::Presence, discord_sent: Option<Option<(u64, i64)>>, // Discord's status, and what it was last told (track, start ms)
}

fn thousands<T: std::fmt::Display>(n: T) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() { if i > 0 && (s.len() - i) % 3 == 0 { out.push(','); } out.push(c); }
    out
}
fn fmt_long(secs: f32) -> String {
    let s = secs.max(0.0) as u32;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s % 3600 / 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

impl App {
    unsafe fn new(hwnd: HWND) -> Result<App> {
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
        let s = GetDpiForWindow(hwnd) as f32 / 96.0;
        let mut r = RECT::default();
        GetClientRect(hwnd, &mut r)?;
        let (pw, ph) = ((r.right - r.left).max(1) as u32, (r.bottom - r.top).max(1) as u32);
        let target = dw.GetGdiInterop()?.CreateBitmapRenderTarget(HDC::default(), pw, ph)?;
        target.SetPixelsPerDip(s)?;
        let params = dw.CreateRenderingParams()?;
        let gamma = Gamma::new(params.GetGamma());
        let st = dw.GetGdiInterop()?.CreateBitmapRenderTarget(HDC::default(), 64, 64)?;
        st.SetPixelsPerDip(s)?;
        let renderer: IDWriteTextRenderer = Renderer { target: target.clone(), params: params.clone() }.into();
        let mut canvas = Canvas { target, renderer, dc: HDC::default(), bits: std::ptr::null_mut(), w: 0, h: 0 };
        canvas.bind();
        let sr: IDWriteTextRenderer = Renderer { target: st.clone(), params }.into();
        let mut scratch = Canvas { target: st, renderer: sr, dc: HDC::default(), bits: std::ptr::null_mut(), w: 0, h: 0 };
        scratch.bind();
        let mut lib = Library::open();
        let fonts = make_fonts(&dw)?;
        // the bench draws the mockup's state (Hazbin Hotel's "Out For Love", its album open); a normal launch picks
        // up the last session in restore_session()
        let start = lib.find_track("outforlove", "Hazbin Hotel (Original").unwrap_or(0);
        let alb = lib.track(start).album;
        let queue = lib.album_tracks(alb);
        let qi = queue.iter().position(|&t| t == start).unwrap_or(0);
        lib.set_view("", 0, 0);
        let bench = std::env::var("RT_BENCH").is_ok(); // the bench draws the mockup's state: playing, 0:45 in
        let env = |k: &str| std::env::var(k).ok();
        let mut app = App {
            ic: icons::icons(), hwnd, s, w: pw as f32 / s, h: ph as f32 / s, dw, wic, canvas, scratch, sprites: HashMap::new(), sprite_gen: 0, gamma, fonts, mark: None,
            lib, tiles: HashMap::new(), thumbs: HashMap::new(), frame: 0, prefetch: Vec::new(), prefetch_px: 0, playing_px: None, art_job: Default::default(), art_req: (u64::MAX, 0), panel_bg: None, hero: None, bg_grey: None, strip: None, warm: None, text_pool: None, widths: RefCell::default(), caps: RefCell::default(), pool: None, small: HashMap::new(), icon_sprites: RefCell::default(), shape_sprites: RefCell::default(), strip_pad: 0, text_clip: None, text_clip_x: None, marquee: (u64::MAX, Instant::now()), under: Vec::new(), drawn: None,
            tab: env("RT_TAB").and_then(|v| v.parse().ok()).unwrap_or(0), sort: 0, open: env("RT_OPEN").and_then(|v| v.parse().ok()).or(if bench { Some(alb) } else { None }), reveal: true, show_panel: false, tile_hold: None,
            art_sel: env("RT_ARTSEL").and_then(|v| v.parse().ok()), gen_sel: env("RT_GENRE").and_then(|v| v.parse().ok()), art_alb: env("RT_ARTALB").and_then(|v| v.parse().ok()), folder: env("RT_FOLDER").and_then(|v| v.parse().ok()).unwrap_or(0), list_reveal: true, pos: [0; 4], target: [0; 4], anim_t: Instant::now(), scrollers: Vec::new(), goto: None, goto_row: None,
            query: Vec::new(), sq: library::Query::default(), caret: 0, focus: false, caret_on: true, sb: searchbox::SearchState::default(),
            pane: match env("RT_PANE").as_deref() { Some("lyrics") => Some(Pane::Lyrics), Some("queue") => Some(Pane::Queue), Some("eq") => Some(Pane::Eq), Some("keys") => Some(Pane::Keys), Some("about") => Some(Pane::About), _ => None },
            menu: env("RT_MENU").is_some(),
            queue: Queue::List(queue), qi: qi as u64, pos_s: if bench { 45.0 } else { 0.0 }, playing: bench, scan_again: false, outside_done: Default::default(), burst: None, out_drag: None, card_art: None, win_title: u64::MAX,
            tick_ms: 250, lyr: LyrAnim::default(), wheel_dirty: None, drag_log: (0, 0, 0.0, None), tags: None, find: None, lyr_find: None, tag_find: None, find_sub: false, pick_cover: false, quiet_until: None, listen: None, pick_folder: false, setwin: None, scan_prog: None, scan_msg: String::new(), bg_img: None, selected: HashSet::new(), anchor: None, ctx: None, drop: None, sel_albums: HashMap::new(), album_anchor: None, album_list: None, dbl_tile: false,
            au: audio::Engine::new(hwnd), gen: 0, au_started: false, next_q: None, errs: 0, synced: None, shuffle: false, repeat: 0, vol: 0.62, muted: false, unshuffled: None, dj_choices: (None, None), autodj: false, dj: Dj::Similar,
            eq: [0; 10], eq_on: false, prefs: Prefs { gapless: true, replay: 2, device: None, exclusive: false, bg: 0, bg_path: String::new(), folders: Vec::new(), discord: false, share: share::default_apps(), also: Vec::new() },
            rng: (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(7)) | 1,
            lyrics: None, lyric_line: None,
            hits: Vec::new(), page_hits: Vec::new(), paging: false, full_gen: 0, scroll_ms: 0.0, tab_x: Vec::new(), head_w: (0.0, 0.0, 0.0, 0.0), hot: Hot::None, tracking: false, live: false, drag: None, qdrag: None,
            full_ms: 0.0, prof: Vec::new(), bar_ms: 0.0, stats: env("RT_STATS").map(|_| Vec::new()), cpu_last: (cpu_time(), Instant::now()),
            pl: playlists::PlState::new(),
            discord: discord::Presence::default(), discord_sent: None,
            tip: None, tip_pt: (-1.0, -1.0), tip_gone: None, cuts: Vec::new(), page_cuts: Vec::new(),
        };
        if let Some(q) = env("RT_QUERY") {
            app.query = w16(&q); app.caret = app.query.len();
            let t = Instant::now(); app.apply_query();
            let shown = t.elapsed().as_secs_f32() * 1000.0;
            let (mut slices, mut worst) = (0, 0.0f32);
            loop { let ts = Instant::now(); let more = app.lib.build_step(app.build_first()); worst = worst.max(ts.elapsed().as_secs_f32() * 1000.0); if !more { break; } slices += 1; }
            println!("  search \"{q}\": first screen {shown:.0} ms, complete {:.0} ms ({slices} idle slices, longest {worst:.0} ms) -> {} albums, {} artists, {} tracks",
                t.elapsed().as_secs_f32() * 1000.0, app.lib.count(library::List::Albums), app.lib.count(library::List::Artists), app.lib.count(library::List::Tracks));
            for t in app.lib.ids(library::List::Tracks, 0, 5) { let r = app.lib.track(t); println!("    track  {} - {}", r.artist, r.title); }
            for a in app.lib.ids(library::List::Albums, 0, 3) { let r = app.lib.album(a); println!("    album  {} - {}", r.artist, r.title); }
            for a in app.lib.ids(library::List::Artists, 0, 3) { println!("    artist {}", app.lib.artist(a).name); }
        }
        // testing: RT_FOCUS (the search box has the focus: its suggestions show), RT_PICK=<n> (the nth is chosen),
        // RT_RECENT=a;b (recent searches)
        if let Some(v) = env("RT_RECENT") { app.sb.recent = v.split(';').map(String::from).collect(); }
        // testing: RT_DRAGIMG=<out> with RT_DRAGTRACKS=<id>,<id>.. writes the drag's picture (w, h, premultiplied BGRA)
        if env("RT_DRAGIMG").is_some() { let t: Vec<u64> = env("RT_DRAGTRACKS").unwrap_or_default().split(',').filter_map(|x| x.parse().ok()).collect(); if let Some(im) = app.drag_image(&t) { let _ = DeleteObject(im.bmp); } }
        // testing: RT_TAGEDIT=<id>,<id>.. opens the tag editor on those tracks
        // testing: RT_FINDLYR=<album> / RT_FINDTAGS=<album> open the lyrics / tag finder on an album and wait for its search
        if let Some(a) = env("RT_FINDLYR").and_then(|v| v.parse().ok()) { let t = app.lib.album_tracks(a); app.lyr_open(t, Some(a)); app.lyr_wait(); }
        if let Some(a) = env("RT_FINDTAGS").and_then(|v| v.parse().ok()) { app.tagf_open(a); app.tagf_wait(); }
        if let Some(v) = env("RT_TAGEDIT") { app.tag_open(v.split(',').filter_map(|x| x.parse().ok()).collect()); if let Some(p) = env("RT_TAGCOVER") { app.tag_cover_file(&p); } }
        // testing: RT_FINDCOVER=<album> opens the cover finder and waits for its search; RT_FINDSEL=<n> chooses the nth result
        if let Some(a) = env("RT_FINDCOVER").and_then(|v| v.parse().ok()) { app.find_open(a, false, Default::default()); app.find_wait(env("RT_FINDSEL").and_then(|v| v.parse().ok())); }
        if env("RT_FOCUS").is_some() { app.focus = true; app.sug_refresh(); app.sb.pick = env("RT_PICK").and_then(|v| v.parse().ok()); }
        if app.open.is_some() && app.tab == 0 { app.reveal = true; }
        if env("RT_CLICKOPEN").is_some() { app.reveal = false; app.show_panel = true; } // as if the cover was just clicked
        // testing: RT_SELALB=<rank>,<rank>.. chooses those albums of the Albums grid
        if let Some(v) = env("RT_SELALB") { for r in v.split(',').filter_map(|x| x.parse::<u64>().ok()) { if let Some(&al) = app.lib.ids(library::List::Albums, r, r + 1).first() { app.sel_albums.insert(al, r); } } app.album_list = Some(library::List::Albums); }
        if !bench { app.restore_session(); app.watch_folders(); }
        // testing: RT_BG=<picture> (the background picture), RT_SETTINGS (open settings), RT_RESCAN (scan at launch)
        if let Some(p) = env("RT_BG") { app.prefs.bg = 2; app.prefs.bg_path = p; }
        if env("RT_SETTINGS").is_some() { app.open_settings(); }
        if env("RT_RESCAN").is_some() { app.start_scan(); }
        // libraries scanned before the current rules (album art, _Unsorted, playlists, the new formats; 9: the search's
        // folded accents, search text and lyrics index) rescan once, on their own
        if !bench && app.lib.version() < scan::VERSION && !app.prefs.folders.is_empty() { app.start_scan(); }
        if !bench { share::tidy(); } // old small copies (songs shared into chats) go
        // files or folders Grovr was opened with (Explorer's "Open with", a double-click on a song)
        if !bench { app.gather(open::launch()); }
        if env("RT_EXCLUSIVE").is_some() { app.prefs.exclusive = true; app.sync_audio(); }
        if let Some(v) = env("RT_PLAY") {
            let (t, at) = v.split_once('@').map(|(t, a)| (t.to_string(), a.parse().unwrap_or(0.0))).unwrap_or((v.clone(), 0.0));
            if let Ok(t) = t.parse::<u64>() {
                let ids = app.lib.album_tracks(app.lib.track(t).album);
                app.qi = ids.iter().position(|&x| x == t).unwrap_or(0) as u64; app.queue = Queue::List(ids);
                app.playing = true; app.start(at);
            }
        }
        Ok(app)
    }

    unsafe fn set_dpi(&mut self, dpi: f32) {
        let k = dpi as f64 / 96.0 / self.s as f64;
        for i in 0..4 { self.pos[i] = ((self.pos[i] as f64 * k) as Fx / FX) * FX; self.target[i] = self.pos[i]; }
        self.s = dpi / 96.0;
        let _ = self.canvas.target.SetPixelsPerDip(self.s);
        let _ = self.scratch.target.SetPixelsPerDip(self.s);
        self.sprites.clear();
        self.tiles.clear();
        self.thumbs.clear();
        self.playing_px = None;
        self.panel_bg = None;
        self.hero = None;
    }

    unsafe fn resize(&mut self, pw: u32, ph: u32) -> Result<()> {
        self.drawn = None; self.under.clear();
        self.canvas.target.Resize(pw, ph)?;
        self.canvas.bind();
        self.w = pw as f32 / self.s;
        self.h = ph as f32 / self.s;
        Ok(())
    }

    fn update_stats(&mut self) {
        if self.stats.is_none() { return; }
        unsafe {
            let mut pmc = PROCESS_MEMORY_COUNTERS_EX2::default();
            pmc.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32;
            let _ = GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc as *mut _ as *mut PROCESS_MEMORY_COUNTERS, pmc.cb);
            let now = (cpu_time(), Instant::now());
            let cpu = (now.0 - self.cpu_last.0) as f32 / 1e7 / now.1.duration_since(self.cpu_last.1).as_secs_f32().max(0.001) * 100.0;
            self.cpu_last = now;
            self.stats = Some(w16(&format!("Memory {:.1} MB · CPU {:.1}% · frame {:.1} ms · bar {:.2} ms",
                pmc.PrivateWorkingSetSize as f32 / 1048576.0, cpu, self.full_ms, self.bar_ms)));
        }
    }

    // ---------- small helpers shared by the pages

    /// A tiny-skia view of the frame buffer. The canvas outlives every frame it is used in.
    unsafe fn pm(&self) -> ts::PixmapMut<'static> {
        let b = std::slice::from_raw_parts_mut(self.canvas.bits, (self.canvas.w * self.canvas.h * 4) as usize);
        ts::PixmapMut::from_bytes(b, self.canvas.w, self.canvas.h).unwrap()
    }
    unsafe fn px(&self) -> &'static mut [u8] { std::slice::from_raw_parts_mut(self.canvas.bits, (self.canvas.w * self.canvas.h * 4) as usize) }
    /// Filled rectangle in DIPs (snapped to pixels).
    unsafe fn rect(&self, l: f32, t: f32, r: f32, b: f32, c: u32) {
        let s = self.s;
        let (t, b) = match self.strip { Some((a, z)) => (t.max(a), b.min(z)), None => (t, b) };
        if b <= t { return; }
        if let Some(rr) = ts::Rect::from_ltrb((l * s).round(), (t * s).round(), (r * s).round(), (b * s).round()) { self.pm().fill_rect(rr, &paint(c, false), ts::Transform::identity(), None); }
    }
    /// Rounded rectangle in DIPs; `a` < 255 blends it.
    unsafe fn rrect(&self, l: f32, t: f32, r: f32, b: f32, rad: f32, c: u32, a: u8) {
        let s = self.s;
        if let Some(p) = rrect_path((l * s).round(), (t * s).round(), (r * s).round(), (b * s).round(), rad * s, true, true) {
            let (mut pm, dy) = self.pm_rows();
            pm.fill_path(&p, &if a == 255 { paint(c, true) } else { painta(c, a) }, ts::FillRule::Winding, ts::Transform::from_translate(0.0, -dy), None);
        }
    }
    /// A rounded rectangle cut (square) by the rows [top, bottom) DIPs, like a row sliding under a header. The shape is
    /// rendered once (per size and colour) and composited, so it comes out the same however a frame cuts it.
    unsafe fn rrect_in(&self, l: f32, t: f32, r: f32, b: f32, rad: f32, c: u32, a: u8, top: f32, bottom: f32) {
        let s = self.s;
        let (x, y) = ((l * s).round() as i32, (t * s).round() as i32);
        let (w, h) = (((r * s).round() as i32 - x).max(1) as u32, ((b * s).round() as i32 - y).max(1) as u32);
        let key = (w, h, c, a);
        let mut cache = self.shape_sprites.borrow_mut();
        if !cache.contains_key(&key) {
            let mut sp = ts::Pixmap::new(w, h).unwrap();
            if let Some(p) = rrect_path(0.0, 0.0, w as f32, h as f32, rad * s, true, true) {
                sp.fill_path(&p, &if a == 255 { paint(c, true) } else { painta(c, a) }, ts::FillRule::Winding, ts::Transform::identity(), None);
            }
            if cache.len() > 32 { cache.clear(); }
            cache.insert(key, sp);
        }
        let (pm, dy) = self.pm_rows();
        let (h0, h1) = (dy as i32, dy as i32 + pm.height() as i32);
        let (y0, y1) = (((top * s).round() as i32).max(h0), ((bottom * s).round() as i32).min(h1));
        composite(self.px(), self.canvas.w as i32, self.canvas.h as i32, &cache[&key], x, y, y0, y1);
    }
    /// The rows a glide frame may draw into: the strip that scrolled in (a pixmap over just those rows, and its top
    /// in pixels), or the whole canvas. Shapes cut by the view's edges are drawn through it.
    unsafe fn pm_rows(&self) -> (ts::PixmapMut<'static>, f32) {
        let Some((a, z)) = self.strip else { return (self.pm(), 0.0) };
        let (cw, ch) = (self.canvas.w as usize, self.canvas.h as i32);
        let (y0, y1) = (((a * self.s).round() as i32 - self.strip_pad).clamp(0, ch), ((z * self.s).round() as i32 + self.strip_pad).clamp(0, ch));
        let rows = (y1 - y0).max(1) as usize;
        let b = std::slice::from_raw_parts_mut(self.canvas.bits.add(y0 as usize * cw * 4), cw * rows * 4);
        (ts::PixmapMut::from_bytes(b, cw as u32, rows as u32).unwrap(), y0 as f32)
    }
    /// A page icon: rendered once into a small sprite, then composited (per pixel, so a glide frame drawing it in two
    /// strips gets exactly what a full frame gets — a stroke cut by a pixmap's edge anti-aliases differently).
    unsafe fn page_icon(&self, ic: &icons::Icon, x: f32, y: f32, size: f32, color: u32) {
        let s = self.s;
        let px = (size * s).ceil() as u32 + 2;
        let key = (ic as *const icons::Icon as usize, color, px);
        let mut cache = self.icon_sprites.borrow_mut();
        if !cache.contains_key(&key) {
            let mut sp = ts::Pixmap::new(px, px).unwrap();
            draw_icon(&mut sp.as_mut(), ic, 1.0 / s, 1.0 / s, size, color, s);
            if cache.len() > 64 { cache.clear(); }
            cache.insert(key, sp);
        }
        let (pm, dy) = self.pm_rows();
        let (r0, r1) = (dy as i32, dy as i32 + pm.height() as i32);
        composite(self.px(), self.canvas.w as i32, self.canvas.h as i32, &cache[&key], (x * s).round() as i32 - 1, (y * s).round() as i32 - 1, r0, r1);
    }
    /// A page icon cut to the rows [top, bottom) DIPs (a mark in a list row sliding under its header).
    unsafe fn page_icon_in(&self, ic: &icons::Icon, x: f32, y: f32, size: f32, color: u32, top: f32, bottom: f32) {
        let s = self.s;
        let px = (size * s).ceil() as u32 + 2;
        let key = (ic as *const icons::Icon as usize, color, px);
        let mut cache = self.icon_sprites.borrow_mut();
        if !cache.contains_key(&key) {
            let mut sp = ts::Pixmap::new(px, px).unwrap();
            draw_icon(&mut sp.as_mut(), ic, 1.0 / s, 1.0 / s, size, color, s);
            if cache.len() > 64 { cache.clear(); }
            cache.insert(key, sp);
        }
        let (pm, dy) = self.pm_rows();
        let (r0, r1) = ((dy as i32).max((top * s).round() as i32), (dy as i32 + pm.height() as i32).min((bottom * s).round() as i32));
        composite(self.px(), self.canvas.w as i32, self.canvas.h as i32, &cache[&key], (x * s).round() as i32 - 1, (y * s).round() as i32 - 1, r0, r1);
    }
    /// Whether something (whole-or-nothing: text, icons, lit rows) is new in this frame: always, unless a glide frame
    /// is drawing a strip and it lies outside it (then it is already on screen, moved there with the pixels).
    fn fresh(&self, t: f32, b: f32) -> bool { self.strip.map_or(true, |(a, z)| b > a && t < z) }
    /// The pixel rows covers and surfaces may be drawn into: the view, cut to the strip in a glide frame.
    fn clip_px(&self, top: f32, bottom: f32) -> (i32, i32) {
        let (a, z) = self.strip.map_or((top, bottom), |(a, z)| (a.max(top), z.min(bottom)));
        ((a * self.s).round() as i32, (z * self.s).round() as i32)
    }
    /// The app's mark (its icon) centred at (cx, cy) DIPs, MARK_DIP across.
    pub(crate) unsafe fn draw_mark(&mut self, cx: f32, cy: f32) {
        let px = (MARK_DIP * self.s).round() as u32;
        if self.mark.as_ref().map_or(true, |m| m.width() != px) {
            let src = MARK.iter().find(|m| m.0 >= px).unwrap_or(&MARK[3]).1;
            self.mark = decode_at(&self.wic, src, px, px);
        }
        let Some(m) = &self.mark else { return };
        let (x, y) = (((cx - MARK_DIP / 2.0) * self.s).round() as i32, ((cy - MARK_DIP / 2.0) * self.s).round() as i32);
        composite(self.px(), self.canvas.w as i32, self.canvas.h as i32, m, x, y, 0, (TOP * self.s).round() as i32);
    }
    unsafe fn icon(&self, ic: &icons::Icon, x: f32, y: f32, size: f32, color: u32) { draw_icon(&mut self.pm(), ic, x, y, size, color, self.s); }
    fn hit(&mut self, r: (f32, f32, f32, f32), c: Click) { if self.paging { self.page_hits.push((r, c)) } else { self.hits.push((r, c)) } }
    fn content_w(&self) -> f32 { self.w - if self.pane.is_some() { SIDE_W } else { 0.0 } }
    fn cur(&self) -> u64 { self.queue.get(self.qi).unwrap_or(0) }
    fn cur_album(&self) -> u64 { self.lib.track(self.cur()).album }
    /// The playing track is on one of a genre's albums (its play button pauses and resumes then).
    fn genre_here(&self, g: u64) -> bool { self.lib.rank(library::List::GenreAlbums(g), self.cur_album()).is_some() }
    /// A dropdown is open in this window (not the settings window's).
    fn main_drop(&self) -> bool { self.drop.as_ref().is_some_and(|d| !d.settings) }
    fn cur_secs(&self) -> f32 { self.lib.track(self.cur()).secs }

    /// Covers in the grid: decoded at the exact tile size (or kept as they are mid-drag, drawn scaled).
    unsafe fn ensure_tile(&mut self, album: u64, px: u32) -> bool {
        let f = self.frame;
        if let Some(c) = self.tiles.get_mut(&album) {
            if (c.img.width() == px && (!c.draft || self.live)) || self.live { c.used = f; return true; }
        }
        let Some(cv) = self.lib.album(album).cover else { return false };
        let Ok(bytes) = std::fs::read(self.lib.cover_path(cv)) else { return false };
        match decode_at(&self.wic, &bytes, px, px) {
            Some(img) => { self.tiles.insert(album, Cover { img, draft: self.live, used: f }); true }
            None => false,
        }
    }
    /// Small images (list covers, artist pictures), decoded once at their size. Key: album id, or PIC | artist.
    unsafe fn ensure_thumb(&mut self, key: u64, px: u32) -> bool {
        let f = self.frame;
        if let Some(c) = self.thumbs.get_mut(&(key, px)) { c.used = f; return true; }
        let path = if key & pages::PIC != 0 { self.lib.pic_path(key & !pages::PIC) } else if let Some(cv) = self.lib.album(key).cover { self.lib.cover_path(cv) } else { return false };
        let Ok(bytes) = std::fs::read(path) else { return false };
        match decode_fill(&self.wic, &bytes, px, px, 0.5) {
            Some(img) => { self.thumbs.insert((key, px), Cover { img, draft: false, used: f }); true }
            None => false,
        }
    }

    /// Decodes on the pool what a frame is about to draw (two or more images; a single one is left to the caller).
    unsafe fn decode_batch(&mut self, jobs: Vec<(std::path::PathBuf, Dec)>) -> Vec<Option<ts::Pixmap>> {
        if self.pool.is_none() { self.pool = Some(DecodePool::new()); }
        self.pool.as_ref().unwrap().run(&self.wic, jobs)
    }
    /// The grid covers a frame will draw that aren't decoded at this size yet: exactly what ensure_tile would decode,
    /// one after another, otherwise.
    pub(crate) fn want_tiles(&self, albums: &[u64], px: u32) -> Vec<(Want, std::path::PathBuf, Dec)> {
        let live = self.live;
        albums.iter().filter(|al| match self.tiles.get(al) { Some(c) => !((c.img.width() == px && (!c.draft || live)) || live), None => true })
            .filter_map(|&al| self.lib.album(al).cover.map(|cv| (Want::Tile(al), self.lib.cover_path(cv), Dec::At(px, px)))).collect()
    }
    /// The same for small round pictures: (key, px) as ensure_thumb takes them.
    pub(crate) fn want_thumbs(&self, keys: &[(u64, u32)]) -> Vec<(Want, std::path::PathBuf, Dec)> {
        let mut seen = HashSet::new();
        keys.iter().filter(|k| !self.thumbs.contains_key(k) && seen.insert(**k)).filter_map(|&(key, px)| {
            let path = if key & pages::PIC != 0 { self.lib.pic_path(key & !pages::PIC) } else { self.lib.cover_path(self.lib.album(key).cover?) };
            Some((Want::Thumb(key, px), path, Dec::Fill(px, px, 0.5)))
        }).collect()
    }
    /// Decodes what a frame is missing side by side (from two images on; a single one is left to the code that
    /// draws it) and files each where the drawing code looks for it.
    pub(crate) unsafe fn fetch(&mut self, wants: Vec<(Want, std::path::PathBuf, Dec)>) {
        if wants.len() < 2 { return; }
        let (tags, jobs): (Vec<Want>, Vec<_>) = wants.into_iter().map(|(w, p, d)| (w, (p, d))).unzip();
        let (f, live) = (self.frame, self.live);
        for (w, img) in tags.into_iter().zip(self.decode_batch(jobs)) {
            match (w, img) {
                (Want::Tile(al), Some(img)) => { self.tiles.insert(al, Cover { img, draft: live, used: f }); }
                (Want::Thumb(key, px), Some(img)) => { self.thumbs.insert((key, px), Cover { img, draft: false, used: f }); }
                _ => {} // unreadable: the drawing code tries once more and draws its placeholder, as before
            }
        }
    }
    pub(crate) unsafe fn prepare_tiles(&mut self, albums: &[u64], px: u32) { let w = self.want_tiles(albums, px); self.fetch(w); }

    /// Decodes one queued cover. Returns false once the queue is empty (or a drag started).
    unsafe fn prefetch_one(&mut self) -> bool {
        if self.live || std::env::var_os("RT_NOPREFETCH").is_some() { return false; }
        let Some(i) = self.prefetch.pop() else { return false };
        self.ensure_tile(i, self.prefetch_px);
        !self.prefetch.is_empty()
    }

    /// The panel's surface: the album's own cover reduced to 8×8 and smoothly enlarged (the blur), coloured on a
    /// coarse grid (1/8 resolution; the wash is smooth, so nothing is lost), then enlarged once to full size.
    /// Colour: the cover's own hue kept, every cover brought to the same dark lightness, a little of its light
    /// variation kept, the olive band (dark yellow) steered toward warm amber, edges darkened.
    unsafe fn ensure_panel_bg(&mut self, album: u64, w: u32, h: u32) {
        if let Some(b) = &self.panel_bg { if b.album == album && b.w == w && b.h == h { return; } }
        // the image is at most 1024 px tall and stretched over taller panels (a soft wash: nothing is lost), so an
        // album of any size costs the same
        let full = h;
        let h = h.min(1024);
        // the 8×8 cover is the same at any panel size: read once per album (a resize rebuilds only the wash)
        if !self.small.contains_key(&album) {
            let small = self.lib.album(album).cover.and_then(|cv| std::fs::read(self.lib.cover_path(cv)).ok()).and_then(|b| decode_at(&self.wic, &b, 8, 8));
            let small = small.unwrap_or_else(|| { let mut p = ts::Pixmap::new(8, 8).unwrap(); p.fill(col(0x3a3f4a)); p });
            if self.small.len() >= 64 { self.small.clear(); }
            self.small.insert(album, small);
        }
        let small = &self.small[&album];
        const G: f32 = 8.0;
        let (gw, gh) = ((w as f32 / G).ceil() as u32 + 1, (h as f32 / G).ceil() as u32 + 1);
        let mut grid = ts::Pixmap::new(gw.max(2), gh.max(2)).unwrap();
        let side = w.max(h) as f32 + 2.0 * 160.0 * self.s;
        let k = side / 8.0 / G;
        let t = ts::Transform::from_scale(k, k).post_translate(-(side - w as f32) / 2.0 / G, -(side - h as f32) / 2.0 / G);
        grid.draw_pixmap(0, 0, small.as_ref(), &ts::PixmapPaint { quality: ts::FilterQuality::Bicubic, blend_mode: ts::BlendMode::Source, ..Default::default() }, t, None);
        let (fw, fh) = (w as f32, h as f32);
        let mean = { let d = grid.data(); let n = (d.len() / 4) as f32;
            let s3 = d.chunks_exact(4).fold([0f32; 3], |a, p| [a[0] + p[2] as f32, a[1] + p[1] as f32, a[2] + p[0] as f32]);
            [s3[0] / n, s3[1] / n, s3[2] / n] };
        let mean_l = rgb_to_hsl(mean[0], mean[1], mean[2]).2.max(0.02);
        let mut sum = [0f64; 3];
        let gw_ = grid.width();
        for (i, px) in grid.data_mut().chunks_exact_mut(4).enumerate() {
            let (x, y) = ((i as u32 % gw_) as f32 * G, (i as u32 / gw_) as f32 * G);
            let d = (((x - fw / 2.0) / (1.2 * fw)).powi(2) + (y / (1.4 * fh)).powi(2)).sqrt();
            let dark = if d < 0.6 { 0.18 * d / 0.6 } else { 0.18 + 0.16 * ((d - 0.6) / 0.4).min(1.0) };
            let f = |v: u8, m: f32| v as f32 * 0.75 + m * 0.25; // a quarter of the way toward the cover's average
            let (h0, s0, l0) = rgb_to_hsl(f(px[2], mean[0]), f(px[1], mean[1]), f(px[0], mean[2]));
            let mut hd = h0 * 360.0;
            if (42.0..85.0).contains(&hd) { hd = 36.0 + (hd - 42.0) / 43.0 * 8.0; }        // yellow -> amber/gold
            else if (85.0..110.0).contains(&hd) { hd = 44.0 + (hd - 85.0) / 25.0 * 66.0; } // ease back into greens
            let s1 = (s0 * 0.9).min(0.55);
            let l1 = (l0 * 0.155 / mean_l).clamp(0.05, 0.26) * (1.0 - dark);
            let (r, g, b) = hsl_to_rgb(hd / 360.0, s1, l1);
            px[0] = b; px[1] = g; px[2] = r; px[3] = 255;
            sum[0] += r as f64; sum[1] += g as f64; sum[2] += b as f64;
        }
        let mut img = ts::Pixmap::new(w.max(1), h.max(1)).unwrap();
        upscale(&grid, &mut img, G);
        let n = (grid.width() * grid.height()).max(1) as f64;
        let avg = ((sum[0] / n) as u32) << 16 | ((sum[1] / n) as u32) << 8 | (sum[2] / n) as u32;
        self.panel_bg = Some(PanelBg { album, w, h: full, img, avg });
    }

    /// The library background as a half-resolution grey image (one byte per pixel), scaled from the baked one once
    /// per screen size and scale; each frame just expands it.
    unsafe fn ensure_bg_cache(&mut self) {
        let need_w = self.canvas.w.max(GetSystemMetrics(SM_CXVIRTUALSCREEN) as u32);
        if let Some((w2, _, sc, _)) = &self.bg_grey { if *sc == self.s && w2 * 2 >= need_w { return; } }
        let w2 = need_w.div_ceil(2);
        let h2 = (self.period_px() / 2) as u32;
        let bw = ((FACET_W * self.s / 2.0).round() as u32).max(1);
        let grey: Vec<u8> = match decode_at(&self.wic, FACETS, bw, h2) {
            Some(pm) => pm.data().chunks_exact(4).map(|p| p[0]).collect::<Vec<u8>>().chunks_exact(bw as usize)
                .flat_map(|row| mirror_out(row, w2 as usize, 1, false).into_iter().take(w2 as usize)).collect(),
            None => vec![(PAGE & 255) as u8; (w2 * h2) as usize],
        };
        self.bg_grey = Some((w2, h2, self.s, grey));
    }

    /// The page background between the bars: the faceted texture (or plain, if turned off in settings).
    /// The background's period in device pixels (even, so the half-resolution image holds it exactly).
    fn period_px(&self) -> i64 { (((FACET_PERIOD * self.s) / 2.0).round() as i64 * 2).max(2) }
    /// How far the page's content is scrolled, in device pixels: the background moves with it.
    fn bg_offset(&self) -> i64 {
        let p = self.pos[if self.tab == 1 || self.tab == GENRES { Region::Detail as usize } else { Region::Main as usize }] / FX;
        (p % self.period_px() as Fx) as i64
    }
    unsafe fn draw_background(&mut self, width: f32) {
        let (ch, s) = (self.canvas.h as i32, self.s);
        self.draw_background_rows(width, (TOP * s).round() as i32, ch - (BAR * s).round() as i32); // the bars paint their own rows
    }
    /// The background picture at the frame's size: covering it, centred, dimmed and calmed to about the faceted
    /// texture's brightness (mean luma 26, saturation ×0.7) so text over it reads the same. False when it can't be read.
    unsafe fn ensure_bg_img(&mut self) -> bool {
        let (w, h) = (self.canvas.w, self.canvas.h);
        if let Some((p, iw, ih, _)) = &self.bg_img {
            // mid-resize the picture keeps its size (decoding it at every step would make the drag stutter)
            if *p == self.prefs.bg_path && ((*iw == w && *ih == h) || self.live) { return true; }
        }
        let Some(img) = std::fs::read(&self.prefs.bg_path).ok().and_then(|b| decode_fill(&self.wic, &b, w, h, 0.5)) else { self.bg_img = None; return false };
        let d = img.data();
        let n = (w * h) as f64;
        let mean = d.chunks_exact(4).map(|p| 0.299 * p[2] as f64 + 0.587 * p[1] as f64 + 0.114 * p[0] as f64).sum::<f64>() / n;
        let k = (26.0 / mean.max(1.0)).min(1.0) as f32;
        let px: Vec<u32> = d.chunks_exact(4).map(|p| {
            let (b, g, r) = (p[0] as f32, p[1] as f32, p[2] as f32);
            let l = 0.299 * r + 0.587 * g + 0.114 * b;
            let c = |v: f32| ((l + (v - l) * 0.7) * k).round().clamp(0.0, 255.0) as u32;
            0xFF00_0000 | c(r) << 16 | c(g) << 8 | c(b)
        }).collect();
        self.bg_img = Some((self.prefs.bg_path.clone(), w, h, px));
        true
    }
    /// The background for pixel rows [y0, y1) across `width` DIPs: the faceted texture, anchored to the content (or
    /// plain, if turned off in settings).
    unsafe fn draw_background_rows(&mut self, width: f32, y0: i32, y1: i32) {
        let (cw, ch) = (self.canvas.w as i32, self.canvas.h as i32);
        let s = self.s;
        let (y0, y1) = (y0.clamp(0, ch), y1.clamp(0, ch));
        let wx = ((width * s).round() as i32).clamp(0, cw) as usize;
        let (top, off, period) = ((TOP * s).round() as i64, self.bg_offset(), self.period_px());
        let dst = std::slice::from_raw_parts_mut(self.canvas.bits as *mut u32, (cw * ch) as usize);
        if self.prefs.bg == 2 && self.ensure_bg_img() {
            let (_, iw, ih, img) = self.bg_img.as_ref().unwrap();
            let (iw, ih) = (*iw as usize, *ih as i32);
            for y in y0..y1 {
                let o = (y * cw) as usize;
                let n = wx.min(iw);
                if y < ih { let so = y as usize * iw; dst[o..o + n].copy_from_slice(&img[so..so + n]); } else { dst[o..o + n].fill(0xFF00_0000 | PAGE); }
                if n < wx { dst[o + n..o + wx].fill(0xFF00_0000 | PAGE); }
            }
            return;
        }
        if self.prefs.bg == 1 || self.prefs.bg == 2 {
            for y in y0..y1 { dst[(y * cw) as usize..(y * cw) as usize + wx].fill(0xFF00_0000 | PAGE); }
            return;
        }
        self.ensure_bg_cache();
        let (w2, _, _, grey) = self.bg_grey.as_ref().unwrap();
        let mut row = vec![0u32; cw as usize];
        let mut last = usize::MAX;
        for y in y0..y1 {
            let src_y = ((y as i64 - top + off).rem_euclid(period) / 2) as usize;
            if src_y != last {
                let src = &grey[src_y * *w2 as usize..];
                for (x, d) in row.iter_mut().enumerate() { *d = 0xFF00_0000 | (src[x / 2] as u32) * 0x0001_0101; }
                last = src_y;
            }
            dst[(y * cw) as usize..(y * cw) as usize + wx].copy_from_slice(&row[..wx]);
        }
    }

    // ---------- text

    unsafe fn text_w(&self, s: &[u16], font: usize) -> f32 {
        let key = (s.to_vec(), font);
        if let Some(&w) = self.widths.borrow().get(&key) { return w; }
        let w = self.measure(s, font);
        let mut c = self.widths.borrow_mut();
        if c.len() >= 4096 { c.clear(); }
        c.insert(key, w);
        w
    }
    unsafe fn measure(&self, s: &[u16], font: usize) -> f32 {
        let Ok(lay) = self.dw.CreateTextLayout(s, &self.fonts[font].left, 4000.0, 40.0) else { return 0.0 };
        if font == F_TAB || font == F_CAPS {
            if let Ok(l1) = lay.cast::<IDWriteTextLayout1>() { let _ = l1.SetCharacterSpacing(0.0, if font == F_TAB { 0.75 } else { 0.6 }, 0.0, DWRITE_TEXT_RANGE { startPosition: 0, length: s.len() as u32 }); }
        }
        let mut m = DWRITE_TEXT_METRICS::default();
        let _ = lay.GetMetrics(&mut m);
        m.widthIncludingTrailingWhitespace
    }
    /// How far below a single line's box centre the middle of its capitals sits (DIPs): where an icon beside the text
    /// centres (the box's own centre is the line's, ascent and descent included, so a little above the letters).
    unsafe fn cap_mid(&self, font: usize) -> f32 {
        if let Some(&v) = self.caps.borrow().get(&font) { return v; }
        // the ink of an "H" against its box: how far it stops short of the top and of the bottom
        let v = self.dw.CreateTextLayout(&w16("H"), &self.fonts[font].left, 400.0, 100.0).ok().and_then(|l| l.GetOverhangMetrics().ok()).map_or(0.0, |o| (o.bottom - o.top) / 2.0);
        self.caps.borrow_mut().insert(font, v);
        v
    }
    /// Height of wrapped text (lyrics, the artist's bio) laid out in `width`.
    unsafe fn text_h(&self, s: &[u16], font: usize, width: f32) -> f32 {
        let Ok(lay) = self.dw.CreateTextLayout(s, &self.fonts[font].left, width.max(1.0), 4000.0) else { return 0.0 };
        let mut m = DWRITE_TEXT_METRICS::default();
        let _ = lay.GetMetrics(&mut m);
        m.height
    }

    unsafe fn layout_of(&self, t: &Text) -> Option<IDWriteTextLayout> { layout(&self.dw, &self.fonts, t) }

    /// Straight DirectWrite drawing (the play bar, whose clock changes every second, and frames mid-drag).
    unsafe fn draw_texts(&self, texts: &[Text]) {
        let ctx = self.canvas.renderer.as_raw() as *const c_void;
        for t in texts {
            if !self.fresh(t.r.1, t.r.3) { continue; }
            let Some(lay) = self.layout_of(t) else { continue };
            TEXT_COLOR.with(|c| c.set(colorref(t.color)));
            let _ = lay.Draw(Some(ctx), &self.canvas.renderer, t.r.0, t.r.1);
        }
    }
    /// Draw a layer's text (cached, or straight mid-drag) and empty the list.
    unsafe fn flush(&mut self, texts: &mut Vec<Text>) {
        self.note_cuts(texts);
        if self.live { self.draw_texts(texts); } else { self.draw_texts_cached(texts); }
        texts.clear();
    }

    /// Cached drawing: identical pixels to draw_texts (within rounding), but each string is rasterized only once.
    unsafe fn draw_texts_cached(&mut self, texts: &[Text]) {
        let (s, gen) = (self.s, self.sprite_gen);
        // the rows text may touch: its clip, cut to the strip in a glide frame (ink may overhang a box by a few pixels,
        // so text near the strip is drawn too, clipped to it)
        let (ca, cz) = { let (a, z) = self.text_clip.unwrap_or((-1e9, 1e9)); self.strip.map_or((a, z), |(sa, sz)| (a.max(sa), z.min(sz))) };
        let (clip0, clip1) = ((ca * s).round().max(0.0) as i32, (cz * s).round().min(self.canvas.h as f32) as i32);
        let key_of = |t: &Text| {
            let (l, tp, r, b) = t.r;
            let (px, py) = (l * s, tp * s);
            let (fx, fy) = (((px - px.floor()) * 256.0).round() as u16, ((py - py.floor()) * 256.0).round() as u16);
            TextKey { s: t.s.clone(), font: t.font, w: (r - l).to_bits(), h: (b - tp).to_bits(), right: t.right, spacing: t.spacing, color: t.color, fx, fy }
        };
        // each string's key, once (None: outside the rows this layer may touch)
        let keys: Vec<Option<TextKey>> = texts.iter().map(|t| (!(t.r.3 + 6.0 <= ca || t.r.1 - 6.0 >= cz)).then(|| key_of(t))).collect();
        {
            // the strings this layer hasn't drawn before, made side by side (a first visit to a page, a resize)
            let mut seen = HashSet::new();
            let new: Vec<(TextKey, &Text)> = keys.iter().zip(texts).filter_map(|(k, t)| k.as_ref().map(|k| (k, t)))
                .filter(|(k, _)| !self.sprites.contains_key(*k) && seen.insert((*k).clone())).map(|(k, t)| (k.clone(), t)).collect();
            if new.len() >= 4 {
                if self.text_pool.is_none() { self.text_pool = Some(TextPool::new()); }
                let pool = self.text_pool.as_ref().unwrap();
                let n = new.len();
                for (i, (_, t)) in new.iter().enumerate() { let _ = pool.tx.send((i, (*t).clone(), s, gen)); }
                let mut out: Vec<Option<Sprite>> = (0..n).map(|_| None).collect();
                let mut got = 0;
                loop {
                    let job = pool.jobs.try_lock().ok().and_then(|rx| rx.try_recv().ok());
                    let Some((i, t, _, _)) = job else { break };
                    out[i] = make_sprite(&self.dw, &self.fonts, &mut self.scratch, &self.gamma, &t, s, gen); got += 1;
                }
                while got < n { match pool.done.recv() { Ok((i, sp)) => { out[i] = sp; got += 1; } Err(_) => break } }
                for ((k, _), sp) in new.into_iter().zip(out) { if let Some(sp) = sp { self.sprites.insert(k, sp); } }
            }
        }
        for (t, key) in texts.iter().zip(keys) {
            let Some(key) = key else { continue };
            let (ax, ay) = ((t.r.0 * s).floor(), (t.r.1 * s).floor());
            if !self.sprites.contains_key(&key) {
                let Some(sp) = make_sprite(&self.dw, &self.fonts, &mut self.scratch, &self.gamma, t, s, gen) else { continue };
                self.sprites.insert(key.clone(), sp);
            }
            let (cw, ch) = (self.canvas.w as i32, self.canvas.h as i32);
            let dst = std::slice::from_raw_parts_mut(self.canvas.bits, (cw * ch * 4) as usize);
            let Some(sp) = self.sprites.get_mut(&key) else { continue };
            sp.used = gen;
            let (lin, inv) = (&self.gamma.lin, &self.gamma.inv);
            let lc = [lin[(t.color & 255) as usize] as u32, lin[(t.color >> 8 & 255) as usize] as u32, lin[(t.color >> 16 & 255) as usize] as u32];
            let (gx, gy) = (ax as i32 + sp.x0, ay as i32 + sp.y0);
            for y in gy.max(0).max(clip0)..(gy + sp.h).min(ch).min(clip1) {
                let srow = ((y - gy) * sp.w * 3) as usize;
                let drow = (y * cw) as usize * 4;
                let (cx0, cx1) = self.text_clip_x.map_or((0, cw), |(a, z)| (((a * s).round() as i32).max(0), ((z * s).round() as i32).min(cw)));
                for x in gx.max(0).max(cx0)..(gx + sp.w).min(cw).min(cx1) {
                    let si = srow + ((x - gx) * 3) as usize;
                    let a = &sp.a[si..si + 3];
                    if a[0] | a[1] | a[2] == 0 { continue; }
                    let di = drow + x as usize * 4;
                    for k in 0..3 {
                        let ak = a[k] as u32;
                        let v = (lin[dst[di + k] as usize] as u32 * (255 - ak) + lc[k] * ak + 127) / 255;
                        dst[di + k] = inv[v as usize];
                    }
                }
            }
        }
    }

    // ---------- the frame

    /// Full frame, in layers so nothing bleeds across: page, side pane, top bar, play bar, menu.
    unsafe fn render(&mut self) -> Result<()> {
        if IsIconic(self.hwnd).as_bool() { return Ok(()); } // nothing to show while minimized
        self.sync_audio();
        self.presence_sync();
        let t0 = Instant::now();
        self.frame = self.frame.wrapping_add(1);
        self.sprite_gen = self.sprite_gen.wrapping_add(1);
        self.full_gen = self.sprite_gen;
        self.hits.clear();
        self.cuts.clear();
        self.measure_top();
        let mut prof: Vec<(&'static str, f32)> = Vec::new();
        let mut tk = Instant::now();
        self.draw_background(self.w);
        prof.push(("background", tk.elapsed().as_secs_f32() * 1000.0)); tk = Instant::now();
        self.draw_page();
        self.overlay();
        self.drawn = (self.tab != 1 && self.tab != GENRES && !self.menu && self.prefs.bg != 2).then_some((self.tab, self.content_w(), self.s, self.pos[0], self.pos[1]));
        prof.push(("page", tk.elapsed().as_secs_f32() * 1000.0)); tk = Instant::now();
        let mut texts: Vec<Text> = Vec::new();
        if self.pane.is_some() { self.draw_side(&mut texts); self.flush(&mut texts); self.draw_scrollbars(true); }
        prof.push(("side pane", tk.elapsed().as_secs_f32() * 1000.0)); tk = Instant::now();
        self.draw_top(&mut texts);
        self.flush(&mut texts);
        prof.push(("top bar", tk.elapsed().as_secs_f32() * 1000.0)); tk = Instant::now();
        self.render_bar();
        self.bar_hits();
        prof.push(("play bar", tk.elapsed().as_secs_f32() * 1000.0)); tk = Instant::now();
        self.draw_suggest(&mut texts); self.flush(&mut texts);
        if self.menu { self.draw_menu(&mut texts); self.flush(&mut texts); }
        if self.ctx.is_some() { self.draw_ctx(&mut texts); self.flush(&mut texts); }
        if self.main_drop() { self.draw_drop(&mut texts); self.flush(&mut texts); }
        if self.tags.is_some() { self.draw_tags(&mut texts); self.flush(&mut texts); }
        if self.find.is_some() { self.draw_find(&mut texts); self.flush(&mut texts); }
        if self.lyr_find.is_some() { self.draw_lyr(&mut texts); self.flush(&mut texts); }
        if self.tag_find.is_some() { self.draw_tagf(&mut texts); self.flush(&mut texts); }
        if self.tip.is_some() { self.draw_tip(0.0); }
        self.forget(false);
        prof.push(("rest", tk.elapsed().as_secs_f32() * 1000.0));
        self.prof = prof;
        self.full_ms = t0.elapsed().as_secs_f32() * 1000.0;
        if std::env::var("RT_PERF").is_ok() { eprintln!("full {:.1} ms tab {} tabs {:?} scale {}", self.full_ms, self.tab, self.tab_x.iter().map(|t| ((t.0 + t.1) / 2.0) as i32).collect::<Vec<_>>(), self.s); }
        if self.full_ms > 60.0 && self.frame > 3 { stall_log(format!("slow full frame {:.1} ms on tab {}", self.full_ms, self.tab)); }
        Ok(())
    }

    /// The page layer alone (its hits are kept apart, so a scroll can redraw just this): content, scrollbars.
    unsafe fn draw_page(&mut self) {
        self.page_hits.clear();
        self.page_cuts.clear();
        self.scrollers.retain(|s| s.region == Region::Side);
        self.prefetch.clear();
        self.paging = true;
        let mut texts: Vec<Text> = Vec::new();
        self.text_clip = Some((TOP, self.h - BAR));
        match self.tab { 0 => self.page_albums(&mut texts), 1 => self.page_artists(&mut texts), 2 => self.page_folders(&mut texts), 3 => self.page_tracks(&mut texts), GENRES => self.page_genres(&mut texts), _ => self.page_playlists(&mut texts) }
        self.text_clip = Some((TOP, self.h - BAR));
        self.flush(&mut texts);
        self.text_clip = None;
        self.paging = false;
    }

    /// A scroll step. On Albums, Folders, Tracks and Playlists (its table; the list beside it stays) the page's pixels
    /// are moved by the distance scrolled (the background is anchored to the content, so everything on the page moves
    /// together) and only the strip that scrolled in is drawn; the Artists page (two areas scrolling apart) redraws its
    /// page. The bars, the side pane and the menu are
    /// untouched either way. Returns the pixels to repaint.
    unsafe fn render_scroll(&mut self) -> RECT {
        if IsIconic(self.hwnd).as_bool() { return RECT::default(); }
        // a tooltip or an open dropdown would move with the page: a tooltip goes, and the frame is drawn whole
        let had_tip = self.tip.take().is_some();
        if had_tip || self.sug_visible() || self.tags.is_some() || self.find.is_some() || self.lyr_find.is_some() || self.tag_find.is_some() || self.main_drop() { let _ = self.render(); return RECT { left: 0, top: 0, right: self.canvas.w as i32, bottom: self.canvas.h as i32 }; }
        let t0 = Instant::now();
        self.frame = self.frame.wrapping_add(1);
        self.sprite_gen = self.sprite_gen.wrapping_add(1);
        let (s, h, cw) = (self.s, self.h, self.content_w());
        let vt = match self.tab { 3 => pages::TRK_HEAD, 2 => pages::FOLD_HEAD, playlists::TAB => playlists::PL_HEAD, _ => TOP };
        let (ry0, ry1) = ((vt * s).round() as i32, ((h - BAR) * s).round() as i32);
        let rect = RECT { left: 0, top: (TOP * s).round() as i32, right: (cw * s).round() as i32, bottom: ry1 };
        let shift = match self.drawn {
            Some((tab, w, sc, p, p1)) if tab == self.tab && w == cw && sc == s && p1 == self.pos[1] && !self.menu && !self.live && self.prefs.bg != 2 => {
                let dy = (self.pos[0] - p) / FX;
                (dy.abs() < (ry1 - ry0) as Fx / 2).then_some(dy as i32)
            }
            _ => None,
        };
        self.restore_under();
        match shift {
            Some(dy) => {
                // move the page's pixels (the view, full content width) and draw what came into view: the strip at the
                // bottom (scrolling down) or top (up), plus the Tracks table's header band (its texture moved)
                let (cpx, stride) = ((cw * s).round() as usize, self.canvas.w as usize);
                let x0 = if self.tab == playlists::TAB { (LIST_W * s).round() as usize } else { 0 }; // the Playlists list stays
                let buf = std::slice::from_raw_parts_mut(self.canvas.bits as *mut u32, stride * self.canvas.h as usize);
                if dy > 0 { for y in ry0..ry1 - dy { let (d, src) = (y as usize * stride, (y + dy) as usize * stride); buf.copy_within(src + x0..src + cpx, d + x0); } }
                if dy < 0 { for y in (ry0 - dy..ry1).rev() { let (d, src) = (y as usize * stride, (y + dy) as usize * stride); buf.copy_within(src + x0..src + cpx, d + x0); } }
                let mut strips = Vec::new();
                if dy > 0 { strips.push((ry1 - dy, ry1)); }
                if dy < 0 { strips.push((ry0, ry0 - dy)); }
                if ry0 > rect.top { strips.push((rect.top, ry0)); }
                // shapes draw a few pixels past each strip (an edge through a rounded corner or a stroke would
                // anti-alias differently from a whole shape); those rows are put back right after
                let pad = (8.0 * s).ceil() as i32;
                let ch = self.canvas.h as i32;
                for (a, z) in strips {
                    let (ma, mz) = ((a - pad).max(0), (z + pad).min(ch));
                    let keep: Vec<u32> = buf[ma as usize * stride..a as usize * stride].iter().chain(&buf[z as usize * stride..mz as usize * stride]).copied().collect();
                    self.strip = Some((a as f32 / s, z as f32 / s));
                    self.strip_pad = pad;
                    self.draw_background_rows(cw, a, z);
                    self.draw_page();
                    self.strip_pad = 0;
                    let top = (a - ma) as usize * stride;
                    buf[ma as usize * stride..a as usize * stride].copy_from_slice(&keep[..top]);
                    buf[z as usize * stride..mz as usize * stride].copy_from_slice(&keep[top..]);
                }
                self.strip = None;
            }
            None => {
                // the whole page, kept inside the view's rows (the bars around it aren't redrawn)
                self.draw_background(cw);
                self.strip = Some((TOP, h - BAR));
                self.draw_page();
                self.strip = None;
            }
        }
        self.overlay();
        self.drawn = (self.tab != 1 && self.tab != GENRES && !self.menu).then_some((self.tab, cw, s, self.pos[0], self.pos[1]));
        self.forget(true);
        self.scroll_ms = t0.elapsed().as_secs_f32() * 1000.0;
        if std::env::var("RT_PERF").is_ok() { eprintln!("scroll {:.1} ms", self.scroll_ms); }
        if self.scroll_ms > 30.0 { stall_log(format!("slow scroll frame {:.1} ms on tab {}", self.scroll_ms, self.tab)); }
        rect
    }

    /// What sits on top of the page — its scrollbar thumbs and the bars' soft shadows over it — drawn with the pixels
    /// under them saved, so a glide frame can put the page back before moving it (nothing ghosts along with it).
    unsafe fn overlay(&mut self) {
        let (s, h, cw) = (self.s, self.h, self.content_w());
        let px = |v: f32| (v * s).round() as i32;
        self.under.clear();
        let thumbs: Vec<(Region, f32, f32, f32)> = self.scrollers.iter().filter(|sc| sc.region != Region::Side)
            .filter_map(|sc| self.thumb(sc.region).map(|(ty, th)| (sc.region, sc.x + sc.w - 12.0, ty, th))).collect();
        for &(_, x, y, th) in &thumbs { self.save_under(px(x), px(y), px(x + 12.0) + 1, px(y + th) + 1); }
        self.save_under(0, px(TOP), px(cw), px(TOP + 12.0));
        self.save_under(0, px(h - BAR - 12.0), px(cw), px(h - BAR));
        self.paging = true;
        for (r, x, y, th) in thumbs {
            self.rrect(x + 3.0, y + 3.0, x + 9.0, y + th - 3.0, 3.0, 0x2a2a2a, 255);
            self.hit((x, y, 12.0, th), Click::Thumb(r));
        }
        self.paging = false;
        let mut pm = self.pm();
        shadow(&mut pm, (TOP * s).round(), ((TOP + 12.0) * s).round(), 0.0, (cw * s).round());
        shadow(&mut pm, ((h - BAR) * s).round(), ((h - BAR - 12.0) * s).round(), 0.0, (cw * s).round());
    }
    unsafe fn save_under(&mut self, x0: i32, y0: i32, x1: i32, y1: i32) {
        let (cw, ch) = (self.canvas.w as i32, self.canvas.h as i32);
        let (x0, y0, x1, y1) = (x0.clamp(0, cw), y0.clamp(0, ch), x1.clamp(0, cw), y1.clamp(0, ch));
        if x1 <= x0 || y1 <= y0 { return; }
        let buf = std::slice::from_raw_parts(self.canvas.bits as *const u32, (cw * ch) as usize);
        let mut v = Vec::with_capacity(((x1 - x0) * (y1 - y0)) as usize);
        for y in y0..y1 { v.extend_from_slice(&buf[(y * cw + x0) as usize..(y * cw + x1) as usize]); }
        self.under.push((x0, y0, x1 - x0, y1 - y0, v));
    }
    unsafe fn restore_under(&mut self) {
        let cw = self.canvas.w as i32;
        let buf = std::slice::from_raw_parts_mut(self.canvas.bits as *mut u32, (self.canvas.w * self.canvas.h) as usize);
        for (x0, y0, w, h, v) in self.under.drain(..).rev() {
            if (y0 + h) * cw > buf.len() as i32 { continue; }
            for y in 0..h { let d = ((y0 + y) * cw + x0) as usize; buf[d..d + w as usize].copy_from_slice(&v[(y * w) as usize..((y + 1) * w) as usize]); }
        }
    }

    /// The launch warm-up's step: tab `i` drawn offscreen (its covers decoded, its strings cached), then the frame and
    /// everything it set up put back, so the window shows and answers exactly what it did before.
    unsafe fn warm_tab(&mut self, i: usize) {
        use std::mem::take;
        let px = self.canvas.bytes().to_vec();
        let keep = (self.tab, self.pos, self.target, take(&mut self.hits), take(&mut self.page_hits), take(&mut self.scrollers), take(&mut self.prefetch), self.prefetch_px,
            self.drawn, take(&mut self.under), take(&mut self.tab_x), self.head_w, self.hero.take(), self.panel_bg.take());
        self.tab = i;
        let cuts = (take(&mut self.cuts), take(&mut self.page_cuts));
        let _ = self.render();
        (self.cuts, self.page_cuts) = cuts;
        (self.tab, self.pos, self.target, self.hits, self.page_hits, self.scrollers, self.prefetch, self.prefetch_px, self.drawn, self.under, self.tab_x, self.head_w) =
            (keep.0, keep.1, keep.2, keep.3, keep.4, keep.5, keep.6, keep.7, keep.8, keep.9, keep.10, keep.11);
        // the page on show keeps its own header band and panel surface (single slots: the warmed tab's are dropped)
        self.hero = keep.12; self.panel_bg = keep.13;
        self.canvas.bytes().copy_from_slice(&px);
    }

    /// Forget what wasn't drawn: strings and covers outside the view (the next rows stay for the prefetch). A scroll
    /// step keeps the strings of the last full frame too (the bars' and side pane's, which it didn't redraw).
    unsafe fn forget(&mut self, _partial: bool) {
        let gen = self.sprite_gen;
        trim(&mut self.sprites, |v| v.used, |v| v.a.len() + 64, gen, 8 << 20);
        let f = self.frame;
        let keep: HashSet<u64> = self.prefetch.iter().copied().collect();
        for k in &keep { if let Some(c) = self.tiles.get_mut(k) { c.used = f; } }
        trim(&mut self.tiles, |v| v.used, |v| v.img.data().len(), f, 28 << 20);
        trim(&mut self.thumbs, |v| v.used, |v| v.img.data().len(), f, 4 << 20);
        // the album panel's surface (up to w x 1024 px) is only needed while a panel is open
        if self.open.is_none() && self.art_alb.is_none() { self.panel_bg = None; }
        self.prefetch.retain(|k| !self.tiles.contains_key(k));
        if !self.live && !self.prefetch.is_empty() { SetTimer(self.hwnd, 3, 1, None); }
    }

    // ---------- scrolling: positions are Fx (1/256 device pixel, 128-bit), exact at any length

    fn fx(&self, dip: f32) -> Fx { (dip as f64 * self.s as f64 * FX as f64).round() as Fx }
    fn max_of(&self, r: Region) -> Fx {
        self.scrollers.iter().find(|s| s.region == r).map(|s| (s.content - self.fx(s.h)).max(0)).unwrap_or(0)
    }
    /// Snap to whole device pixels (cached strings keep their sub-pixel phase) and keep inside the content.
    fn snap(&self, r: Region, v: Fx) -> Fx { (v.clamp(0, self.max_of(r)) / FX) * FX }
    /// Jump straight to a position (no animation).
    fn jump(&mut self, r: Region, v: Fx) { let i = r as usize; self.pos[i] = v.max(0); self.target[i] = self.pos[i]; }
    fn set_scroll(&mut self, r: Region, v: Fx) { let v = self.snap(r, v); self.jump(r, v); }
    /// Register a scrolling area (its view rectangle in DIPs, its content height) and clamp its position.
    fn scroller(&mut self, region: Region, x: f32, y: f32, w: f32, h: f32, content: Fx) {
        self.scrollers.retain(|s| s.region != region);
        self.scrollers.push(Scroller { region, x, y, w, h, content });
        let i = region as usize;
        self.pos[i] = self.snap(region, self.pos[i]);
        self.target[i] = self.snap(region, self.target[i]);
    }
    fn region_at(&self, x: f32, y: f32) -> Option<Region> {
        self.scrollers.iter().rev().find(|s| x >= s.x && x < s.x + s.w && y >= s.y && y < s.y + s.h).map(|s| s.region)
    }
    /// The thumb of a scrollbar: its top and height (DIPs). Its place is a fraction, so f64 is plenty (a pixel of
    /// thumb is millions of rows in a huge list anyway: that's what "go to row" is for).
    fn thumb(&self, r: Region) -> Option<(f32, f32)> {
        let sc = self.scrollers.iter().find(|s| s.region == r)?;
        let view = self.fx(sc.h);
        if sc.content <= view + FX { return None; }
        let th = ((sc.h as f64 * view as f64 / sc.content as f64) as f32).max(32.0).min(sc.h);
        let frac = (self.pos[r as usize] as f64 / (sc.content - view) as f64).clamp(0.0, 1.0) as f32;
        Some((sc.y + (sc.h - th) * frac, th))
    }
    /// Thin scrollbar thumbs (the mockup's dark 12px scrollbars) for every area whose content is taller than its view.
    unsafe fn draw_scrollbars(&mut self, side: bool) {
        let bars: Vec<(Region, f32, f32, f32)> = self.scrollers.iter().filter(|s| (s.region == Region::Side) == side)
            .filter_map(|s| self.thumb(s.region).map(|(ty, th)| (s.region, s.x + s.w - 12.0, ty, th))).collect();
        for (r, x, y, th) in bars {
            self.rrect(x + 3.0, y + 3.0, x + 9.0, y + th - 3.0, 3.0, 0x2a2a2a, 255);
            self.hit((x, y, 12.0, th), Click::Thumb(r));
        }
    }
    /// The wheel moves the target; the view glides there (timer 7) in short eased steps.
    fn wheel(&mut self, r: Region, notches: f32) {
        let i = r as usize;
        let t = self.target[i] - (notches as f64 * 90.0 * self.s as f64 * FX as f64) as Fx;
        self.target[i] = self.snap(r, t);
        self.pos[i] = self.target[i];
    }
    /// One animation step for every area still moving: a fixed fraction of the remaining distance per elapsed time
    /// (about 90% in 120 ms), at least one device pixel. Returns (something moved, the side pane moved).
    fn anim_step(&mut self) -> (bool, bool) {
        let now = Instant::now();
        let dt = now.duration_since(self.anim_t).as_secs_f64().clamp(0.001, 0.05);
        self.anim_t = now;
        let k = 1.0 - (-dt / 0.052).exp();
        let (mut moved, mut side) = (false, false);
        for i in 0..4 {
            let d = self.target[i] - self.pos[i];
            if d == 0 { continue; }
            let mut step = ((d as f64 * k) / FX as f64).round() as Fx * FX;
            if step == 0 { step = d.signum() * FX; }
            if step.abs() > d.abs() { step = d; }
            self.pos[i] += step;
            moved = true;
            side |= i == Region::Side as usize;
        }
        (moved, side)
    }

    // ---------- search

    /// Re-filter every view with the current query (as the mockup does 150 ms after typing stops).
    fn apply_query(&mut self) {
        self.sel_albums.clear(); self.album_anchor = None; // the grid's ranks change with the view
        let raw = String::from_utf16_lossy(&self.query);
        self.sq = library::Query::parse(&raw);
        let first = self.build_first();
        self.lib.set_view(&raw, self.sort, first);
        if self.lib.building(None) { unsafe { SetTimer(self.hwnd, 6, 1, None); } }
        if let Some(a) = self.art_sel { if self.lib.rank(library::List::Artists, a).is_none() { self.art_sel = None; self.art_alb = None; } }
        if self.focus { self.sug_refresh(); }
    }

    /// The list a broad search writes first: the one the page shows.
    fn build_first(&self) -> usize { match self.tab { 1 => 1, 3 => 2, _ => 0 } }

    // ---------- playback: the queue lives here; the engine plays what it's told (audio.rs)

    fn play_list(&mut self, ids: Vec<u64>, i: usize) {
        if ids.is_empty() { return; }
        let i = i.min(ids.len() - 1);
        self.unshuffled = None;
        if self.shuffle && ids.len() > 1 {
            // shuffle on: the chosen track first, the rest spread out after it
            let mut rest = ids.clone();
            let first = rest.remove(i);
            let mut v = vec![first];
            v.extend(self.spread(rest, Some(first)));
            self.unshuffled = Some(ids);
            self.qi = 0; self.queue = Queue::List(v);
        } else { self.qi = i as u64; self.queue = Queue::List(ids); }
        self.jump(Region::Side, 0);
        self.playing = true; self.start(0.0);
        self.dj_fill();
    }
    /// Tracks in a random order that keeps an artist's songs apart (the same artist twice in a row only when nothing
    /// else is left): at each step a random artist, weighted by how many songs they have left, other than the last one.
    fn spread(&mut self, ids: Vec<u64>, before: Option<u64>) -> Vec<u64> {
        let mut by: Vec<(String, Vec<u64>)> = Vec::new();
        let mut at: HashMap<String, usize> = HashMap::new();
        let keys = self.lib.artist_keys(&ids);
        for t in ids {
            let a = keys.get(&t).cloned().unwrap_or_default();
            let k = *at.entry(a.clone()).or_insert_with(|| { by.push((a, Vec::new())); by.len() - 1 });
            by[k].1.push(t);
        }
        let mut rnd = |n: usize| { self.rng ^= self.rng << 13; self.rng ^= self.rng >> 7; self.rng ^= self.rng << 17; (self.rng % n.max(1) as u64) as usize };
        for g in by.iter_mut() { for i in (1..g.1.len()).rev() { let j = rnd(i + 1); g.1.swap(i, j); } }
        let mut out = Vec::new();
        // the track before them (the one playing) counts as the last artist
        let mut last: Option<usize> = before.and_then(|t| at.get(&library::norm(&self.lib.track(t).artist)).copied());
        loop {
            let total: usize = by.iter().enumerate().filter(|(k, _)| Some(*k) != last).map(|(_, g)| g.1.len()).sum();
            // an artist with more songs left than all the others together would end up back to back: theirs next
            let (big, big_n) = by.iter().enumerate().map(|(k, g)| (k, g.1.len())).max_by_key(|x| x.1).unwrap_or((0, 0));
            let left: usize = by.iter().map(|g| g.1.len()).sum();
            let k = if Some(big) != last && big_n > 0 && big_n * 2 >= left { big } else if total == 0 { match last { Some(k) if !by[k].1.is_empty() => k, _ => break } } else {
                let mut r = rnd(total);
                by.iter().enumerate().filter(|(k, _)| Some(*k) != last).find(|(_, g)| { if r < g.1.len() { true } else { r -= g.1.len(); false } }).map(|(k, _)| k).unwrap_or(0)
            };
            let Some(t) = by[k].1.pop() else { break };
            out.push(t);
            last = Some(k);
        }
        out
    }
    /// Auto DJ: two or three songs always queued ahead, picked from its source (similar to what's playing by
    /// default), none heard in the last two days or already in the queue, the same artist not twice running,
    /// loved and well-rated songs more often, often-skipped ones less.
    fn dj_fill(&mut self) {
        if !self.autodj { return; }
        let Queue::List(v) = &self.queue else { return }; // the shuffled library goes on for ever already
        let ahead = v.len().saturating_sub(self.qi as usize + 1);
        if ahead >= 2 { return; }
        let mut v = v.clone();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
        for _ in ahead..3 {
            let seed = v.last().copied().unwrap_or(self.cur());
            let from = match &self.dj { Dj::Similar => library::DjFrom::Similar(seed), Dj::Library => library::DjFrom::Library, Dj::Genre(g) => library::DjFrom::Genre(g), Dj::Search(q) => library::DjFrom::Search(q) };
            let mut c = self.lib.dj_candidates(from, 300);
            if c.len() < 5 { c.extend(self.lib.dj_candidates(library::DjFrom::Library, 300)); }
            let recent: HashSet<u64> = v.iter().rev().take(500).copied().collect();
            let last_artists: Vec<String> = v.iter().rev().take(2).map(|&t| library::norm(&self.lib.track(t).artist)).collect();
            let pick = |strict: bool| -> Vec<(u64, f64)> {
                c.iter().filter(|x| !recent.contains(&x.id) && (!strict || (now - x.last > 2 * 86400 && !last_artists.contains(&x.artist)))).map(|x| (x.id, x.weight)).collect()
            };
            let pool = { let p = pick(true); if p.is_empty() { pick(false) } else { p } };
            if pool.is_empty() { break; }
            let total: f64 = pool.iter().map(|p| p.1).sum();
            self.rng ^= self.rng << 13; self.rng ^= self.rng >> 7; self.rng ^= self.rng << 17;
            let mut r = (self.rng % 1_000_000) as f64 / 1_000_000.0 * total;
            let t = pool.iter().find(|p| { if r < p.1 { true } else { r -= p.1; false } }).map(|p| p.0).unwrap_or(pool[0].0);
            v.push(t);
        }
        self.queue = Queue::List(v);
        if self.gen != 0 { self.send_next(); }
    }
    /// Auto DJ's menu (a right-click on its button): where it picks from.
    fn dj_menu(&mut self, x: f32, y: f32) -> bool {
        let g = self.lib.genre_of_track(self.cur());
        let q = String::from_utf16_lossy(&self.query).trim().to_string();
        let mut items: Vec<(String, u8)> = vec![("Similar to what's playing".into(), 0), ("Whole library".into(), 1)];
        if let Some(g) = &g { items.push((format!("Genre: {g}"), 2)); }
        if !q.is_empty() && !self.sq.is_empty() { items.push((format!("Search: {q}"), 3)); }
        let cur = match &self.dj { Dj::Similar => 0, Dj::Library => 1, Dj::Genre(_) => 2, Dj::Search(_) => 3 };
        let items: Vec<(&'static str, Act)> = items.into_iter().map(|(l, k)| (&*Box::leak(format!("{}{l}", if k == cur && self.autodj { "\u{2713}  " } else { "     " }).into_boxed_str()), Act::Dj(k))).collect();
        self.dj_choices = (g, if q.is_empty() { None } else { Some(q) });
        self.ctx = Some(CtxMenu { x, y, items, tracks: Vec::new(), album: 0, whole: true, qi: None });
        true
    }
    /// The queue index after `i`: the same one with repeat-one, the first again with repeat-all, else none at the end.
    fn after(&self, i: u64) -> Option<u64> {
        if self.repeat == 2 { Some(i) } else if i + 1 < self.queue.len() { Some(i + 1) } else if self.repeat == 1 && self.queue.len() > 0 { Some(0) } else { None }
    }
    /// The engine plays the current track from `at` seconds (held paused, if we are), and learns what comes next.
    fn start(&mut self, at: f32) {
        // another track: the one being heard is done with (a seek in the same one isn't)
        if self.listen.map(|l| l.0) != Some(self.cur()) { self.listen_end(); }
        self.gen = self.gen.wrapping_add(1).max(1);
        self.au_started = false;
        self.pos_s = at;
        let t = self.cur();
        self.au.set_paused(!self.playing);
        self.au.send(audio::Cmd::Play { track: t, path: self.lib.path(t), at: at as f64, gen: self.gen });
        self.send_next();
    }
    fn send_next(&mut self) {
        self.next_q = self.after(self.qi);
        let n = self.next_q.and_then(|i| self.queue.get(i)).map(|t| (t, self.lib.path(t)));
        self.au.send(audio::Cmd::Next(n));
    }
    /// Play / pause. Nothing loaded yet (at launch, after the queue ended): it starts where the bar is.
    fn toggle_play(&mut self) {
        self.playing = !self.playing;
        if self.playing && self.gen == 0 { self.start(self.pos_s); return; }
        self.au.set_paused(!self.playing);
    }
    /// The position right now (the bar's value can be up to a tick old).
    fn now(&mut self) -> f32 { self.tick(); self.pos_s }
    fn seek(&mut self, at: f32) { let at = at.clamp(0.0, (self.cur_secs() - 0.5).max(0.0)); self.start(at); }
    /// Next / previous by hand. Previous restarts the track after its first 3 seconds.
    fn next(&mut self) {
        match if self.qi + 1 < self.queue.len() { Some(self.qi + 1) } else if self.repeat == 1 { Some(0) } else { None } {
            Some(i) => { self.qi = i; self.start(0.0); }
            None => self.stop(),
        }
    }
    /// The window's title when the playing track changed: "Artist - Title" (what the play bar shows), "Grovr" with
    /// nothing to play.
    fn title_change(&mut self) -> Option<String> {
        let c = if self.queue.len() == 0 { u64::MAX - 1 } else { self.cur() };
        if c == self.win_title { return None; }
        self.win_title = c;
        if c == u64::MAX - 1 { return Some("Grovr".into()); }
        let tr = self.lib.track(c);
        Some(if tr.title.is_empty() { "Grovr".into() } else if tr.artist.is_empty() { tr.title.clone() } else { format!("{} - {}", tr.artist, tr.title) })
    }
    fn prev(&mut self) { if self.now() <= 3.0 && self.qi > 0 { self.qi -= 1; } self.start(0.0); }
    fn stop(&mut self) { self.listen_end(); self.playing = false; self.au.set_paused(true); self.pos_s = 0.0; self.gen = 0; }
    /// The track being heard is done with: heard past half (or four minutes, as Last.fm counts) is a play, left
    /// earlier a skip.
    pub(crate) fn listen_end(&mut self) {
        let Some((t, reached)) = self.listen.take() else { return };
        let secs = self.lib.track(t).secs;
        let whole = secs > 0.0 && reached >= (secs * 0.5).min(240.0);
        if whole || reached > 1.0 { self.lib.played(t, whole); self.pl_smart_changed(); }
    }
    /// One playback tick (250 ms): the position as the engine hears it.
    fn tick(&mut self) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        if !self.playing || !self.au_started || matches!(self.drag, Some(Drag::Seek)) { return false; }
        let sh = &self.au.sh;
        if sh.gen.load(Relaxed) == self.gen && sh.track.load(Relaxed) == self.cur() {
            self.pos_s = sh.frames.load(Relaxed) as f32 / sh.rate.load(Relaxed).max(1) as f32;
            let c = self.cur();
            match &mut self.listen { Some((t, m)) if *t == c => *m = m.max(self.pos_s), _ => { self.listen_end(); self.listen = Some((c, self.pos_s)); } }
        }
        false
    }
    /// What the engine reports. True when the window should redraw fully.
    fn audio_event(&mut self, kind: usize, gen: u32, track: u64) -> bool {
        if std::env::var("RT_AUDIOLOG").is_ok() { let t = self.now(); let st = self.au.sh.status.lock().unwrap().clone(); eprintln!("event {kind} gen {gen} track {track} | {st} | at {t:.2}s"); }
        if gen != self.gen { return false; } // about a Play since replaced
        match kind {
            audio::EV_STARTED => {
                self.errs = 0;
                self.save_session();
                if !self.au_started { self.au_started = true; return false; }
                // the one before is done with (repeat-one: the same track, heard again)
                self.listen_end();
                // the next track took over, gaplessly: the one the engine says (it opens the next track seconds ahead,
                // so what was handed over may since have changed — repeat, shuffle, a new queue order)
                let len = self.queue.len();
                let is = |i: u64| self.queue.get(i) == Some(track);
                let i = self.next_q.filter(|&i| is(i)).or_else(|| (1..=len.min(4096)).map(|k| (self.qi + k) % len).find(|&i| is(i)));
                if let Some(i) = i { self.qi = i; }
                self.pos_s = 0.0;
                self.send_next();
                self.dj_fill();
                true
            }
            audio::EV_END => { self.stop(); true }
            _ => {
                // a file that won't open is skipped: the current one, or the one handed over as next
                self.errs += 1;
                let failed = if self.au_started { self.next_q } else { Some(self.qi) };
                let then = if self.errs > 50 { None } else { failed.and_then(|i| self.after(i)).filter(|&i| Some(i) != failed) };
                if !self.au_started {
                    match then { Some(i) => { self.qi = i; self.start(0.0); } None => self.stop() }
                } else {
                    self.next_q = then;
                    let n = then.and_then(|i| self.queue.get(i)).map(|t| (t, self.lib.path(t)));
                    self.au.send(audio::Cmd::Next(n));
                }
                true
            }
        }
    }
    /// Tells the engine about volume, equalizer and settings changes (before every frame; nothing when nothing moved).
    /// The devices playing along with the main one (Settings > Audio > Also play on).
    pub(crate) fn sync_also(&self) { self.au.set_also(self.prefs.also.clone()); }
    fn sync_audio(&mut self) {
        let now = (if self.muted { 0.0 } else { self.vol }, self.eq_on, self.eq, self.prefs.replay, self.prefs.gapless, self.prefs.device.clone(), self.prefs.exclusive);
        if self.synced.as_ref() == Some(&now) { return; }
        let was = self.synced.replace(now.clone());
        self.au.set_volume(now.0);
        self.au.set_eq(now.1, now.2);
        if was.as_ref().map(|w| w.3) != Some(now.3) { self.au.send(audio::Cmd::Replay(now.3 as u8)); }
        if was.as_ref().map(|w| w.4) != Some(now.4) { self.au.send(audio::Cmd::Gapless(now.4)); }
        if was.as_ref().map(|w| (w.5.clone(), w.6)) != Some((now.5.clone(), now.6)) { self.au.set_output(now.5.clone(), now.6); }
    }
    /// Discord's status follows what plays: the track and where it is while playing, nothing while paused or stopped
    /// or when it's turned off. Told only when that changes (a seek moves the start by more than a moment).
    fn presence_sync(&mut self) {
        let start = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64) - (self.pos_s as f64 * 1000.0) as i64;
        let key = (self.prefs.discord && self.playing).then(|| (self.cur(), start));
        match (&self.discord_sent, key) {
            (Some(Some((t0, s0))), Some((t, s))) if *t0 == t && (s - s0).abs() < 2000 => return,
            (Some(None), None) => return,
            _ => {}
        }
        self.discord_sent = Some(key);
        let now = key.map(|(t, s)| {
            let tr = self.lib.track(t);
            let al = self.lib.album(tr.album);
            discord::Now { title: tr.title.clone(), artist: tr.artist.clone(), album: al.title.clone(), album_artist: al.artist.clone(), start_ms: s, end_ms: s + (tr.secs as f64 * 1000.0) as i64 }
        });
        self.discord.set(now);
    }
    /// What a launch picks up again: settings, volume, the equalizer, repeat/shuffle, the tab, the queue and where in it.
    fn save_session(&self) {
        // songs from outside the music folders live in memory only: the queue is saved without them
        let (q, qi, pos) = match &self.queue {
            Queue::List(v) => {
                let kept: Vec<String> = v.iter().filter(|&&x| !library::is_outside(x)).map(|x| x.to_string()).collect();
                let before = v.iter().take(self.qi as usize).filter(|&&x| !library::is_outside(x)).count();
                let on_outside = v.get(self.qi as usize).is_some_and(|&x| library::is_outside(x));
                (format!("L{}", kept.join(",")), before as u64, if on_outside { 0.0 } else { self.pos_s })
            }
            Queue::All { n, seed } => (format!("A{n},{seed}"), self.qi, self.pos_s),
        };
        let eq = self.eq.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(",");
        let p = &self.prefs;
        self.lib.save_state(&[
            ("vol", self.vol.to_string()), ("muted", (self.muted as u8).to_string()), ("eq", eq), ("eq_on", (self.eq_on as u8).to_string()),
            ("gapless", (p.gapless as u8).to_string()), ("replay", p.replay.to_string()), ("device", p.device.clone().unwrap_or_default()),
            ("exclusive", (p.exclusive as u8).to_string()), ("bg", p.bg.to_string()), ("bg_path", p.bg_path.clone()), ("folders", p.folders.join("\n")), ("discord", (p.discord as u8).to_string()), ("share_apps", share::save_apps(&p.share)), ("also", p.also.join("\n")),
            ("repeat", self.repeat.to_string()), ("shuffle", (self.shuffle as u8).to_string()), ("tab", self.tab.to_string()),
            ("autodj", (self.autodj as u8).to_string()), ("dj", match &self.dj { Dj::Similar => "similar".to_string(), Dj::Library => "library".into(), Dj::Genre(g) => format!("genre:{g}"), Dj::Search(q) => format!("search:{q}") }),
            ("queue", q), ("qi", qi.to_string()), ("pos", pos.to_string()),
        ]);
    }
    fn restore_session(&mut self) {
        self.load_recent();
        let st = self.lib.load_state();
        let get = |k: &str| st.get(k).cloned();
        let num = |k: &str| get(k).and_then(|v| v.parse::<f64>().ok());
        let flag = |k: &str, d: bool| get(k).map_or(d, |v| v == "1");
        if let Some(v) = num("vol") { self.vol = (v as f32).clamp(0.0, 1.0); }
        self.muted = flag("muted", false) || std::env::var("RT_MUTE").is_ok(); // (testing: RT_MUTE starts silent)
        if let Some(v) = get("eq") { for (i, x) in v.split(',').take(10).enumerate() { self.eq[i] = x.parse().unwrap_or(0); } }
        self.eq_on = flag("eq_on", false);
        self.prefs.gapless = flag("gapless", true);
        if let Some(v) = num("replay") { self.prefs.replay = (v as usize).min(REPLAY.len() - 1); }
        self.prefs.device = get("device").filter(|d| !d.is_empty());
        self.prefs.exclusive = flag("exclusive", false);
        self.prefs.discord = flag("discord", false);
        self.prefs.also = get("also").map(|v| v.split('\n').filter(|x| !x.is_empty()).map(String::from).collect()).unwrap_or_default();
        self.sync_also();
        self.prefs.share = get("share_apps").map(|v| share::load_apps(&v)).unwrap_or_else(share::default_apps);
        self.prefs.bg = num("bg").map_or(if flag("texture", true) { 0 } else { 1 }, |v| (v as u8).min(2));
        self.prefs.bg_path = get("bg_path").unwrap_or_default();
        self.prefs.folders = get("folders").map(|v| v.split('\n').filter(|x| !x.is_empty()).map(String::from).collect()).unwrap_or_default();
        // the library's own folder until the user picks folders
        if self.prefs.folders.is_empty() { let r = self.lib.root(); if !r.is_empty() { self.prefs.folders.push(r); } }
        if let Some(v) = num("repeat") { self.repeat = (v as u8).min(2); }
        self.shuffle = flag("shuffle", false);
        self.autodj = flag("autodj", false);
        self.dj = match get("dj").as_deref() { Some("library") => Dj::Library, Some(x) if x.starts_with("genre:") => Dj::Genre(x[6..].into()), Some(x) if x.starts_with("search:") => Dj::Search(x[7..].into()), _ => Dj::Similar };
        if std::env::var("RT_TAB").is_err() { if let Some(v) = num("tab") { self.tab = (v as usize).min(GENRES); } }
        let n = self.lib.n_tracks;
        let queue = match get("queue") {
            Some(q) if q.starts_with('L') => Some(Queue::List(q[1..].split(',').filter_map(|x| x.parse().ok()).filter(|&t| t < n).collect())),
            Some(q) if q.starts_with('A') => q[1..].split_once(',').and_then(|(a, b)| Some(Queue::All { n: a.parse::<u64>().ok()?.min(n), seed: b.parse().ok()? })),
            _ => None,
        };
        match queue {
            Some(q) if q.len() > 0 => { self.queue = q; self.qi = num("qi").map_or(0, |v| (v as u64).min(self.queue.len() - 1)); self.pos_s = num("pos").map_or(0.0, |v| v as f32).clamp(0.0, self.cur_secs()); }
            // a first launch: the library's first track, at its start
            _ => { self.queue = Queue::List(self.lib.album_tracks(self.lib.track(0).album)); self.qi = 0; self.pos_s = 0.0; }
        }
    }
    /// The output device as Settings names it (None: the system's default).
    pub(crate) fn device_name(&self) -> String {
        let Some(id) = &self.prefs.device else { return "System default".into() };
        self.au.sh.devices.lock().unwrap().iter().find(|d| &d.0 == id).map(|d| d.1.clone()).unwrap_or_else(|| "Unplugged device".into())
    }
    /// The lyrics line lit at the current position (redraw the pane only when it moves).
    fn lyric_index(&mut self) -> Option<usize> {
        let cur = self.cur();
        if self.lyrics.as_ref().map(|l| l.0) != Some(cur) { self.lyrics = Some((cur, self.lib.lyrics(cur))); }
        let l = &self.lyrics.as_ref()?.1;
        if l.is_empty() { return None; }
        if l.iter().all(|x| x.0 < 0.0) { let d = self.lib.track(cur).secs.max(1.0); return Some(((self.pos_s / d * l.len() as f32) as usize).min(l.len() - 1)); }
        Some(l.iter().rposition(|(t, _)| *t <= self.pos_s).unwrap_or(0))
    }

    // ---------- clicks

    fn click_at(&self, x: f32, y: f32) -> Option<Click> {
        let find = |v: &Vec<((f32, f32, f32, f32), Click)>| v.iter().rev().find(|((l, t, w, h), _)| x >= *l && x < l + w && y >= *t && y < t + h).map(|(_, c)| *c);
        find(&self.hits).or_else(|| find(&self.page_hits))
    }

    fn select_tab(&mut self, i: usize) {
        if self.tab == i { return; }
        self.sel_albums.clear(); self.album_anchor = None;
        self.tab = i; self.open = None; self.jump(Region::Main, 0); self.art_sel = None; self.art_alb = None; self.jump(Region::Detail, 0); self.list_reveal = true; self.goto = None;
    }

    /// A single click (mouse up on the same target). Returns true when the frame must be redrawn.
    fn click(&mut self, c: Click) -> bool {
        // an open dropdown takes the click: a choice, or anywhere else (its own button too) closes it. One open in the
        // settings window just closes, and the click goes on
        if let Some(d) = &self.drop {
            if d.settings { self.drop = None; unsafe { self.render_settings(); } } else {
                if let Click::DropItem(i) = c { self.drop_pick(i as usize); } else { self.drop = None; self.hot = Hot::None; }
                return true;
            }
        }
        if self.menu && !matches!(c, Click::MenuItem(_) | Click::AppMenu) { self.menu = false; return true; }
        if self.ctx.is_some() && !matches!(c, Click::CtxItem(_)) { self.ctx = None; return true; }
        match c {
            Click::Track(t, i, list) => self.select_row(t, i, list),
            Click::CtxItem(i) if i >= side::FIND_SUB => { if let Some(m) = self.ctx.take() { self.act(side::FIND_ACTS[(i - side::FIND_SUB).min(2)].1, m); } }
            Click::CtxItem(i) if i >= playlists::SUB => self.pl_sub_click(i - playlists::SUB),
            Click::Pl(p) => self.pl_click(p),
            Click::CtxItem(i) => { if let Some(m) = self.ctx.take() { let a = m.items[i].1; self.act(a, m); } }
            Click::Block | Click::QueueRow(_) | Click::Thumb(_) | Click::Seek | Click::Vol | Click::EqBand(_) => return self.menu,
            Click::Goto => { self.goto = Some(Vec::new()); self.focus = false; }
            // a lyric line: play from where it's sung
            Click::Lyric(i) => {
                if let Some(at) = self.lyrics.as_ref().and_then(|l| l.1.get(i as usize)).map(|x| x.0).filter(|&t| t >= 0.0) { self.playing = true; self.seek(at); }
            }
            Click::Folder(f) => self.open_folder(f),
            Click::AppMenu => self.menu = !self.menu,
            Click::MenuItem(k) => {
                self.menu = false;
                if k == 1 { self.open_settings(); } else { self.pane = Some(match k { 0 => Pane::Eq, 2 => Pane::Keys, _ => Pane::About }); self.jump(Region::Side, 0); }
            }
            Click::Tab(i) => self.select_tab(i),
            Click::Sort => self.open_drop(Click::Sort, SORTS.iter().map(|s| s.to_string()).collect(), Vec::new(), self.sort, false),
            Click::Search | Click::SugPanel | Click::DropItem(_) => {}
            Click::AddFolder => { self.pick_folder = true; }
            Click::UseMusic => { if let Some(m) = music_folder() { self.add_folder(m.to_string_lossy().into_owned()); self.save_session(); } }
            Click::SearchClear => { self.q_clear(); self.focus = true; self.sug_refresh(); }
            Click::Sug(i) => { self.sug_go(i as usize); }
            Click::RecentDel(i) => { self.recent_del(i as usize); }
            Click::RemoveFolder(_) | Click::RemoveShare(_) | Click::SetPage(_) | Click::Also(_) | Click::Rescan | Click::ChooseBg => {}
            Click::Lyrics => self.toggle_pane(Pane::Lyrics),
            Click::Queue => self.toggle_pane(Pane::Queue),
            Click::EqPane => self.toggle_pane(Pane::Eq),
            Click::Tile(i, rank) => {
                // the button coming up after a double-click (which played the album) changes nothing
                if std::mem::take(&mut self.dbl_tile) { return true; }
                // Ctrl / Shift choose albums; a plain click chooses this one and opens its panel (it never closes it:
                // the first click of a double-click must not undo anything — the ×, Esc or empty space close it)
                if self.select_tile(i, rank) {
                    // the cover stays exactly where it is on screen, whatever opens or closes above it
                    self.tile_hold = self.hits.iter().chain(self.page_hits.iter()).find(|(_, c)| matches!(c, Click::Tile(a, _) if *a == i)).map(|(r, _)| (i, r.1));
                    if self.tab == 1 || self.tab == GENRES { self.art_alb = Some(i); } else { self.open = Some(i); }
                }
            }
            Click::PanelClose => { if self.tab == 1 || self.tab == GENRES { self.art_alb = None } else { self.open = None } }
            Click::PanelPlay(a) => {
                if self.cur_album() == a { self.toggle_play(); } else { let t = self.lib.album_tracks(a); self.play_list(t, 0); }
            }
            Click::GenreRow(g) => { if self.gen_sel != Some(g) { self.art_alb = None; self.jump(Region::Detail, 0); } self.gen_sel = Some(g); }
            // a genre's or an artist's play: pause / resume while one of theirs is the playing track (as an album's
            // does), else their tracks from the start
            Click::GenrePlay(g) => {
                if self.genre_here(g) { self.toggle_play(); } else { let t = self.lib.genre_tracks(g); self.play_list(t, 0); }
            }
            Click::ArtistRow(i) => { if self.art_sel != Some(i) { self.art_alb = None; self.jump(Region::Detail, 0); } self.art_sel = Some(i); }
            Click::ArtistPlay(i) | Click::ArtistShuffle(i) => {
                let n = self.lib.count(library::List::ArtistAlbums(i));
                let ids: Vec<u64> = self.lib.ids(library::List::ArtistAlbums(i), 0, n).into_iter().flat_map(|a| self.lib.album_tracks(a)).collect();
                // Shuffle: shuffle turned on, starting anywhere (play_list spreads the rest out after it)
                let at = if matches!(c, Click::ArtistShuffle(_)) && !ids.is_empty() {
                    self.shuffle = true;
                    self.rng ^= self.rng << 13; self.rng ^= self.rng >> 7; self.rng ^= self.rng << 17;
                    (self.rng % ids.len() as u64) as usize
                } else { 0 };
                self.play_list(ids, at);
            }
            Click::SideClose => self.pane = None,
            Click::Toggle(k) => {
                let p = &mut self.prefs;
                match k { 0 => p.gapless ^= true, 2 => p.exclusive ^= true, 3 => p.discord ^= true, k if k >= 16 => { if let Some(a) = p.share.get_mut(k as usize - 16) { a.on ^= true; } } _ => {} }
                self.presence_sync();
            }
            Click::Pick(k) => self.open_pick(k),
            Click::EqOn => self.eq_on ^= true,
            Click::EqReset => self.eq = [0; 10],
            Click::Prev => self.prev(),
            Click::PlayPause => self.toggle_play(),
            Click::Next => self.next(),
            Click::Heart => { let t = self.cur(); let (l, r) = self.lib.user(t); self.lib.set_user(t, !l, r); self.pl_smart_changed(); }
            Click::Star(n) => { let t = self.cur(); let (l, r) = self.lib.user(t); self.lib.set_user(t, l, if r == n { 0 } else { n }); self.pl_smart_changed(); }
            Click::Mute => self.muted ^= true,
            Click::Shuffle => {
                self.shuffle ^= true;
                if let Queue::List(v) = &self.queue {
                    let v = v.clone();
                    if self.shuffle {
                        // what's after the playing track, spread out; the order before kept to go back to
                        let at = ((self.qi + 1) as usize).min(v.len());
                        let mut out = v[..at].to_vec();
                        out.extend(self.spread(v[at..].to_vec(), at.checked_sub(1).map(|k| v[k])));
                        self.unshuffled = Some(v);
                        self.queue = Queue::List(out);
                    } else if let Some(orig) = self.unshuffled.take() {
                        // back in the order it had, at the playing track
                        let cur = self.cur();
                        if let Some(i) = orig.iter().position(|&t| t == cur) { self.qi = i as u64; self.queue = Queue::List(orig); }
                    }
                }
                if self.gen != 0 { self.send_next(); }
            }
            Click::AutoDj => { self.autodj ^= true; self.dj_fill(); }
            Click::TagField(_) | Click::TagCover(_) | Click::TagSave | Click::TagCancel => self.tag_click(c),
            Click::CoverTile(_) | Click::CoverSearch | Click::CoverUse | Click::CoverNext | Click::CoverCancel => self.find_click(c),
            Click::LyrRow(_) | Click::LyrTick(_) | Click::LyrSave | Click::LyrCancel => self.lyr_click(c),
            Click::TagfRel(_) | Click::TagfField(_) | Click::TagfSearch | Click::TagfApply | Click::TagfCancel => self.tagf_click(c),
            Click::Repeat => { self.repeat = (self.repeat + 1) % 3; if self.gen != 0 { self.send_next(); } }
        }
        true
    }
    /// A click on a track row: it alone is chosen; Ctrl adds or removes it; Shift takes the rows from the last one
    /// clicked in the same list.
    /// A click on a cover: Ctrl adds or removes it, Shift chooses the range from the last one; a plain click chooses
    /// just this one and returns true (the cover then opens as before).
    fn select_tile(&mut self, al: u64, rank: u64) -> bool {
        let key = |k| unsafe { GetKeyState(k as i32) } < 0;
        let (ctrl, shift) = (key(VK_CONTROL.0), key(VK_SHIFT.0));
        match (self.album_anchor, self.album_list) {
            (Some(a), Some(list)) if shift => {
                let (lo, hi) = (a.min(rank), a.max(rank).min(a.min(rank) + 100_000));
                if !ctrl { self.sel_albums.clear(); }
                for (k, x) in self.lib.ids(list, lo, hi + 1).into_iter().enumerate() { self.sel_albums.insert(x, lo + k as u64); }
                false
            }
            _ if ctrl => { if self.sel_albums.remove(&al).is_none() { self.sel_albums.insert(al, rank); } self.album_anchor = Some(rank); false }
            _ => { self.sel_albums.clear(); self.sel_albums.insert(al, rank); self.album_anchor = Some(rank); true }
        }
    }
    /// A click on nothing in the page (between covers, below them): the open album panel closes.
    fn close_panel_at(&mut self, x: f32, y: f32) -> bool {
        if self.ctx.is_some() || y <= TOP || y >= self.h - BAR || (self.pane.is_some() && x >= self.w - SIDE_W) { return false; }
        if self.tab == 1 || self.tab == GENRES { self.art_alb.take().is_some() } else if self.tab == 0 { self.open.take().is_some() } else { false }
    }
    /// The chosen albums in the grid's order.
    pub(crate) fn chosen_albums(&self) -> Vec<u64> { let mut v: Vec<(u64, u64)> = self.sel_albums.iter().map(|(&a, &r)| (r, a)).collect(); v.sort_unstable(); v.into_iter().map(|x| x.1).collect() }
    fn select_row(&mut self, t: u64, i: u64, list: u8) {
        let key = |k| unsafe { GetKeyState(k as i32) } < 0;
        let (ctrl, shift) = (key(VK_CONTROL.0), key(VK_SHIFT.0));
        match self.anchor {
            Some((l, a)) if shift && l == list => {
                let (lo, hi) = (a.min(i), a.max(i).min(a.min(i) + 100_000));
                let ids = self.list_rows(list, t, lo, hi + 1);
                if !ctrl { self.selected.clear(); }
                self.selected.extend(ids);
            }
            _ if ctrl => { if !self.selected.remove(&t) { self.selected.insert(t); } self.anchor = Some((list, i)); }
            _ => { self.selected.clear(); self.selected.insert(t); self.anchor = Some((list, i)); }
        }
    }
    /// Rows [a, b) of a list: the Tracks page, the open folder's files, or the album `t` is on.
    fn list_rows(&self, list: u8, t: u64, a: u64, b: u64) -> Vec<u64> {
        match list {
            0 => self.lib.ids(library::List::Tracks, a, b),
            1 => self.lib.folder_files(self.folder, a, b).into_iter().map(|x| x.0).collect(),
            playlists::LIST => self.pl_ids(a, b),
            _ => self.lib.album_tracks(self.lib.track(t).album).into_iter().skip(a as usize).take((b - a) as usize).collect(),
        }
    }
    /// Right-click: on a row (choosing it first unless it's already among the chosen) or on a cover.
    fn open_ctx(&mut self, x: f32, y: f32) -> bool {
        if self.main_drop() { self.drop = None; self.hot = Hot::None; return true; }
        if self.menu { self.menu = false; }
        let mut qi = None;
        let (tracks, album, whole) = match self.click_at(x, y) {
            // the side pane: a queue row is that song; anywhere over the lyrics is the one playing
            Some(Click::QueueRow(i)) => { let Some(t) = self.queue.get(i) else { return self.ctx.take().is_some() }; qi = Some(i); (vec![t], self.lib.track(t).album, false) }
            _ if self.pane == Some(Pane::Lyrics) && x >= self.w - SIDE_W && y > TOP && y < self.h - BAR => {
                let Some(t) = self.queue.get(self.qi) else { return self.ctx.take().is_some() };
                (vec![t], self.lib.track(t).album, false)
            }
            Some(Click::Track(t, i, list)) => {
                if !self.selected.contains(&t) { self.selected.clear(); self.selected.insert(t); self.anchor = Some((list, i)); }
                let mut v: Vec<u64> = self.selected.iter().copied().collect();
                v.sort_unstable();
                (v, self.lib.track(t).album, false)
            }
            Some(Click::Tile(a, rank)) => {
                // the chosen albums when this is one of them, else just this one (chosen now)
                if !self.sel_albums.contains_key(&a) { self.sel_albums.clear(); self.sel_albums.insert(a, rank); self.album_anchor = Some(rank); }
                (self.chosen_albums().into_iter().flat_map(|x| self.lib.album_tracks(x)).collect(), a, true)
            }
            Some(Click::Pl(p)) => return self.pl_list_ctx(p, x, y),
            Some(Click::AutoDj) => return self.dj_menu(x, y),
            _ => return self.ctx.take().is_some(),
        };
        let mut items = vec![("Play", Act::Play), ("Play next", Act::PlayNext), ("Add to queue", Act::Queue)];
        if !whole { items.push(("Go to album", Act::Album)); }
        items.push(("Go to artist", Act::Artist));
        items.push(("Show in folder", Act::Folder));
        items.push(("Edit tags\u{2026}", Act::Tags));
        items.push(("Find online", Act::FindOnline)); // a submenu: cover, lyrics, tags
        self.find_sub = false;
        let tracks = self.pl_ctx(&mut items, tracks, x, y);
        if qi.is_some_and(|i| i > self.qi) { let k = items.iter().position(|i| i.1 == Act::Album).unwrap_or(items.len()); items.insert(k, ("Remove from queue", Act::Unqueue)); }
        self.ctx = Some(CtxMenu { x, y, items, tracks, album, whole, qi });
        true
    }
    fn act(&mut self, a: Act, m: CtxMenu) {
        match a {
            // a queue row: played from there, as a double click does
            Act::Play if m.qi.is_some() => { if let Some(i) = m.qi { self.dbl_click(Click::QueueRow(i)); } }
            Act::Unqueue => { if let Some(i) = m.qi { self.unqueue(i); } }
            Act::Play => {
                if m.whole || m.tracks.len() > 1 { self.play_list(m.tracks, 0); } else if let Some(&t) = m.tracks.first() { let c = self.pl_single(t); self.dbl_click(c); }
            }
            Act::PlayNext | Act::Queue => self.enqueue(m.tracks, a == Act::PlayNext),
            Act::Album => { self.select_tab(0); self.query.clear(); self.apply_query(); self.open = Some(m.album); self.reveal = true; }
            Act::Artist => {
                if let Some(ar) = self.lib.artist_of_album(m.album) { self.select_tab(1); self.art_sel = Some(ar); self.art_alb = if m.whole { None } else { Some(m.album) }; self.list_reveal = true; }
            }
            Act::AddTo | Act::Unlist | Act::Rename | Act::Delete => self.pl_act(a, m),
            Act::Tags => self.tag_open(m.tracks),
            Act::FindOnline => { self.ctx = Some(m); self.find_sub = true; }
            Act::FindCover => self.find_open(m.album, false, Default::default()),
            Act::FindLyrics => self.lyr_open(m.tracks, Some(m.album)),
            Act::FindTags => self.tagf_open(m.album),
            Act::Dj(k) => {
                let (g, q) = self.dj_choices.clone();
                self.dj = match k { 1 => Dj::Library, 2 => g.map(Dj::Genre).unwrap_or(Dj::Similar), 3 => q.map(Dj::Search).unwrap_or(Dj::Similar), _ => Dj::Similar };
                // picks from the new source from here on: the ones Auto DJ queued but not yet reached go
                self.autodj = true;
                self.dj_fill();
            }
            Act::Folder => {
                if let Some(&t) = m.tracks.first() { drag::reveal(&crate::dec::split_sub(&self.lib.path(t)).0); }
            }
        }
    }
    /// Puts tracks after the playing one (Play next) or at the end. A shuffled library becomes a plain list from here.
    fn enqueue(&mut self, ids: Vec<u64>, next: bool) {
        if ids.is_empty() { return; }
        let mut v = self.queue_vec(999);
        if v.is_empty() { self.queue = Queue::List(ids); self.qi = 0; self.playing = true; self.start(0.0); return; }
        let at = if next { (self.qi as usize + 1).min(v.len()) } else { v.len() };
        if let Some(u) = &mut self.unshuffled { u.extend(ids.iter().copied()); }
        v.splice(at..at, ids);
        self.queue = Queue::List(v);
        if self.gen != 0 { self.send_next(); }
    }
    /// Takes the song at queue position i (after the one playing) out of the queue.
    fn unqueue(&mut self, i: u64) {
        if i <= self.qi || i >= self.queue.len() { return; }
        let r = (i - self.qi) as usize;
        let mut v = self.queue_vec(r as u64 + 1000);
        let at = self.qi as usize + r; // (a shuffled library made a list starts at the playing song)
        if at < v.len() { v.remove(at); }
        self.queue = Queue::List(v);
        if self.gen != 0 { self.send_next(); }
    }
    /// The queue as a plain list to change: a shuffled library becomes the playing track and the `ahead` after it
    /// (the playing one first). The caller puts it back.
    fn queue_vec(&mut self, ahead: u64) -> Vec<u64> {
        match &self.queue {
            Queue::List(v) => v.clone(),
            Queue::All { .. } => { let q: Vec<u64> = (self.qi..(self.qi + 1 + ahead).min(self.queue.len())).filter_map(|i| self.queue.get(i)).collect(); self.qi = 0; q }
        }
    }

    /// Into a folder (or back up to one): its top, its own scroll.
    fn open_folder(&mut self, f: u64) { self.folder = f; self.jump(Region::Main, 0); }
    /// Up one folder (Backspace, the mouse's back button).
    fn folder_up(&mut self) -> bool {
        if self.tab != 2 { return false; }
        match self.lib.folder(self.folder).parent { Some(p) => { self.open_folder(p); true } None => false }
    }
    fn toggle_pane(&mut self, p: Pane) { self.pane = if self.pane == Some(p) { None } else { Some(p) }; self.jump(Region::Side, 0); }

    /// A double click: tracks start playing (their album, from that track); a queue row jumps there.
    fn dbl_click(&mut self, c: Click) -> bool {
        match c {
            Click::Track(_, i, playlists::LIST) => { self.pl_play_at(i); true }
            Click::Track(t, ..) => {
                let ids = self.lib.album_tracks(self.lib.track(t).album);
                let i = ids.iter().position(|&x| x == t).unwrap_or(0);
                self.play_list(ids, i);
                true
            }
            Click::QueueRow(i) => { self.qi = i; self.playing = true; self.start(0.0); true }
            // a cover: its album plays from the start
            Click::Tile(a, _) => { let t = self.lib.album_tracks(a); self.play_list(t, 0); self.dbl_tile = true; true }
            _ => false,
        }
    }

    /// Mouse down: drags start here (seek, volume, an equalizer band, a scrollbar thumb).
    fn press(&mut self, x: f32, y: f32) -> bool {
        let c = self.click_at(x, y);
        self.drag_press(x, y, c);
        let pl = self.pl_press(x, y, c);
        let was = self.focus;
        // the box keeps the focus while its own parts (×, the suggestions) are pressed
        self.focus = matches!(c, Some(Click::Search | Click::SearchClear | Click::Sug(_) | Click::RecentDel(_) | Click::SugPanel));
        if was && !self.focus { self.commit_recent(); }
        if c == Some(Click::Search) { unsafe { self.q_press(x); } self.drag = Some(Drag::Text); }
        if self.focus && !was { self.caret_on = true; self.sb.shut = false; self.sug_refresh(); }
        let mut changed = was != self.focus || c == Some(Click::Search);
        if self.menu { return changed; }
        match c {
            Some(Click::Seek) => { self.drag = Some(Drag::Seek); self.drag_to(x, y); changed = true; }
            Some(Click::Vol) => { self.drag = Some(Drag::Vol); self.drag_to(x, y); changed = true; }
            Some(Click::EqBand(i)) => { self.drag = Some(Drag::Eq(i)); self.drag_to(x, y); changed = true; }
            Some(Click::Thumb(r)) => { let ty = self.thumb(r).map(|t| t.0).unwrap_or(y); self.drag = Some(Drag::Thumb(r, y - ty)); }
            Some(Click::QueueRow(i)) => self.queue_press(i, x, y),
            _ => {}
        }
        changed || pl
    }
    fn drag_to(&mut self, x: f32, y: f32) {
        let Some(d) = self.drag else { return };
        match d {
            Drag::Seek => { let (l, r) = self.seek_span(); let len = self.cur_secs(); self.pos_s = ((x - l) / (r - l)).clamp(0.0, 1.0) * len; }
            Drag::Vol => { let (l, r) = self.vol_span(); self.vol = ((x - l) / (r - l)).clamp(0.0, 1.0); self.muted = false; }
            Drag::Eq(i) => { if let Some((t, b)) = self.eq_span() { self.eq[i as usize] = ((0.5 - (y - t) / (b - t)) * 24.0).round().clamp(-12.0, 12.0) as i8; } }
            Drag::Rows => self.pl_drag_to(x, y),
            Drag::Queue => self.queue_drag_to(x, y),
            Drag::Text => unsafe { self.q_drag(x) },
            Drag::Thumb(r, grab) => {
                if let (Some(sc), Some((_, th))) = (self.scrollers.iter().find(|s| s.region == r), self.thumb(r)) {
                    let frac = ((y - grab - sc.y) / (sc.h - th).max(1.0)).clamp(0.0, 1.0) as f64;
                    let v = (frac * self.max_of(r) as f64) as Fx;
                    self.set_scroll(r, v);
                }
            }
        }
    }

    // ---------- keyboard

    fn key(&mut self, vk: u16, ctrl: bool) -> bool {
        // the tag editor's fields take the keys while it's open (and the search box isn't)
        if self.lyr_find.is_some() { return self.lyr_key(VIRTUAL_KEY(vk)); } // the cards are modal
        if self.tag_find.is_some() { return self.tagf_key(VIRTUAL_KEY(vk), ctrl); }
        if self.find.is_some() { return self.find_key(VIRTUAL_KEY(vk), ctrl) || true; }
        if self.tags.is_some() { return self.tag_key(VIRTUAL_KEY(vk), ctrl) || true; } // the card is modal
        // an open dropdown takes the arrows, Home / End, Enter, Space, Esc and Tab; any other key closes it and goes on
        if self.main_drop() { if self.drop_key(vk).is_some() { return true; } self.drop = None; self.hot = Hot::None; }
        if let Some(r) = self.pl_key(vk, ctrl) { return r; }
        let k = VIRTUAL_KEY(vk);
        if ctrl && k == VK_G && self.tab != 2 { self.goto = Some(Vec::new()); self.focus = false; return true; }
        if let Some(g) = &mut self.goto {
            match k {
                VK_RETURN => {
                    let n: u64 = String::from_utf16_lossy(g).chars().filter(|c| c.is_ascii_digit()).collect::<String>().parse().unwrap_or(0);
                    if n > 0 { self.goto_row = Some(n - 1); }
                    self.goto = None;
                    return true;
                }
                VK_BACK => { g.pop(); return true; }
                VK_ESCAPE => { self.goto = None; return true; }
                _ => {}
            }
        }
        if ctrl && k == VK_F { let was = self.focus; self.focus = true; self.q_select_all(); self.caret_on = true; if !was { self.sb.shut = false; self.sug_refresh(); } return true; }
        if k == VK_ESCAPE && self.ctx.take().is_some() { return true; }
        if k == VK_RETURN && !self.focus && !self.selected.is_empty() {
            let mut v: Vec<u64> = self.selected.iter().copied().collect(); v.sort_unstable();
            if v.len() == 1 { return self.dbl_click(Click::Track(v[0], 0, 0)); }
            self.play_list(v, 0);
            return true;
        }
        // Esc closes the suggestions first, then clears the search
        if k == VK_ESCAPE && self.sug_visible() && !self.menu && self.goto.is_none() { self.sb.shut = true; return true; }
        if k == VK_ESCAPE {
            if self.menu { self.menu = false; }
            else if self.goto.is_some() { self.goto = None; }
            else if !self.query.is_empty() { self.q_clear(); }
            else if self.pane.is_some() { self.pane = None; }
            else if !self.sel_albums.is_empty() { self.sel_albums.clear(); self.album_anchor = None; }
            else if (self.tab == 1 || self.tab == GENRES) && self.art_alb.is_some() { self.art_alb = None; }
            else if self.tab != 1 && self.open.is_some() { self.open = None; }
            self.focus = false;
            return true;
        }
        if self.focus { return self.q_key(k, ctrl); }
        match k {
            VK_SPACE => self.toggle_play(),
            VK_RIGHT => { if ctrl { self.next() } else { let t = self.now(); self.seek(t + 5.0) } }
            VK_LEFT => { if ctrl { self.prev() } else { let t = self.now(); self.seek((t - 5.0).max(0.0)) } }
            VK_OEM_COMMA if ctrl => self.open_settings(),
            VK_BACK => return self.folder_up(),
            _ => return false,
        }
        true
    }
    fn type_char(&mut self, ch: u16) -> bool {
        if self.lyr_find.is_some() { return true; }
        if self.tag_find.is_some() { return self.tagf_char(ch); }
        if self.find.is_some() { return self.find_char(ch); }
        if self.tags.is_some() { return self.tag_char(ch); }
        if let Some(r) = self.pl_char(ch) { return r; }
        if let Some(g) = &mut self.goto {
            // digits (and the separators people type in big numbers) only, up to 20 digits: any 64-bit row
            if (ch >= b'0' as u16 && ch <= b'9' as u16) && g.iter().filter(|c| **c >= b'0' as u16 && **c <= b'9' as u16).count() < 20 { g.push(ch); return true; }
            if (ch == b',' as u16 || ch == b' ' as u16 || ch == b'.' as u16) && !g.is_empty() { g.push(ch); return true; }
            return false;
        }
        if !self.focus { return false; }
        self.q_char(ch)
    }
    /// Typing re-filters after a short pause (timer 4), like the mockup's 150 ms debounce.
    fn search_changed(&mut self) { unsafe { SetTimer(self.hwnd, 4, 150, None); } }
}

/// Font slots (Segoe UI with the system's fallback for Japanese).
const F_BODY: usize = 0; // 13.5
const F_SMALL: usize = 1; // 12.5
const F_BAR_TITLE: usize = 2; // 13.5 semibold
const F_TAB: usize = 3; // 12.5 semibold caps, spaced
const F_PANEL_TITLE: usize = 4; // 19 semibold
const F_PANEL_ARTIST: usize = 5; // 13.5
#[allow(dead_code)]
const F_SECTION: usize = 6; // 20 semibold (section headings)
const F_ARTIST: usize = 7; // 26 semibold (the artist page's name)
const F_BIO: usize = 8; // 13.5, wrapped, line height 19.5 (the artist's bio, two lines)
#[allow(dead_code)]
const F_LYRIC: usize = 9; // 14.5, wrapped, line height 24 (left-aligned; the pane uses F_LYRIC_C)
const F_LYRIC_C: usize = 16; // the same, centred (the lyrics pane)
const F_SIDE_H: usize = 10; // 14 semibold (side pane headings)
const F_CAPS: usize = 11; // 12 semibold caps, spaced (settings sections)
const F_TINY: usize = 12; // 11 (equalizer labels)
const F_BADGE: usize = 13; // 9.5 bold (repeat-one's "1")
const F_SMALL12: usize = 14; // 12 (settings notes, menu shortcuts)
#[allow(dead_code)]
const F_SEMI: usize = 15; // 12.5 semibold
const F_HERO: usize = 17; // 30 semibold (the artist's name in their header)
unsafe fn make_fonts(dw: &IDWriteFactory) -> Result<Vec<Fmt>> {
    let n = DWRITE_FONT_WEIGHT_NORMAL; let sb = DWRITE_FONT_WEIGHT_SEMI_BOLD;
    let wrapped = |size: f32, line: f32| -> Result<Fmt> {
        let mk = |al| -> Result<IDWriteTextFormat> {
            let f = text_format(dw, size, n, al)?;
            f.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP)?;
            f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR)?;
            f.SetLineSpacing(DWRITE_LINE_SPACING_METHOD_UNIFORM, line, line * 0.78)?;
            let sign = dw.CreateEllipsisTrimmingSign(&f)?;
            f.SetTrimming(&DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_WORD, delimiter: 0, delimiterCount: 0 }, &sign)?;
            Ok(f)
        };
        Ok(Fmt { left: mk(DWRITE_TEXT_ALIGNMENT_LEADING)?, right: mk(DWRITE_TEXT_ALIGNMENT_TRAILING)? })
    };
    let centred = |size: f32, line: f32| -> Result<Fmt> {
        let f = text_format(dw, size, n, DWRITE_TEXT_ALIGNMENT_CENTER)?;
        f.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP)?;
        f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR)?;
        f.SetLineSpacing(DWRITE_LINE_SPACING_METHOD_UNIFORM, line, line * 0.78)?;
        Ok(Fmt { left: f.clone(), right: f })
    };
    Ok(vec![
        fmt(dw, 13.5, n)?, fmt(dw, 12.5, n)?, fmt(dw, 13.5, sb)?, fmt(dw, 12.5, sb)?, fmt(dw, 19.0, sb)?, fmt(dw, 13.5, n)?,
        fmt(dw, 20.0, sb)?, fmt(dw, 26.0, sb)?, wrapped(13.5, 19.5)?, wrapped(14.5, 24.0)?, fmt(dw, 14.0, sb)?, fmt(dw, 12.0, sb)?,
        fmt(dw, 11.0, n)?, fmt(dw, 9.5, DWRITE_FONT_WEIGHT_BOLD)?, fmt(dw, 12.0, n)?, fmt(dw, 12.5, sb)?, centred(14.5, 24.0)?,
        fmt(dw, 30.0, sb)?,
    ])
}

/// The files and folders on the command line (those that exist).

/// player.log next to the exe: only what was slow (a message over 40 ms, a frame over 30 ms), so a freeze on the user's
/// machine can be read afterwards without logging every click.
/// The Windows Music folder, when it exists (the welcome screen offers it).
pub(crate) fn music_folder() -> Option<std::path::PathBuf> {
    let p = std::path::PathBuf::from(std::env::var_os("USERPROFILE")?).join("Music");
    p.is_dir().then_some(p)
}

pub(crate) fn stall_log(line: String) {
    use std::io::Write;
    // beside the library folder (next to the exe for a copy that keeps its library there, else in app data)
    let Some(path) = library::find_dir().parent().map(|d| d.join("player.log")) else { return };
    if std::fs::metadata(&path).map(|m| m.len() > 1 << 20).unwrap_or(false) { let _ = std::fs::remove_file(&path); }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
        let _ = writeln!(f, "{t} {line}");
    }
}
extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let t = Instant::now();
    let r = wndproc_inner(hwnd, msg, wp, lp);
    // the taskbar preview's play/pause button follows playback (outside the app's borrow: it talks to Explorer)
    thread_local! { static SYNCING: Cell<bool> = const { Cell::new(false) }; }
    if !SYNCING.with(|s| s.replace(true)) {
        if let Some(p) = with_app(|a| a.playing) { unsafe { taskbar::sync(hwnd, p); } }
        // the title names the playing track (WM_SETTEXT comes straight back here: outside the app's borrow)
        if let Some(Some(t)) = with_app(|a| a.title_change()) { unsafe { let _ = SetWindowTextW(hwnd, &HSTRING::from(t)); } }
        // the taskbar preview card shows the track and where it is: Windows asks again (only while it shows it)
        thread_local! { static CARD: Cell<(u64, bool, u32)> = const { Cell::new((u64::MAX, false, 0)) }; }
        if let Some(k) = with_app(|a| (a.cur(), a.playing, a.pos_s as u32)) {
            if CARD.with(|c| c.replace(k)) != k { unsafe { let _ = DwmInvalidateIconicBitmaps(hwnd); } }
        }
        // the media flyout and lock screen (System Media Transport Controls) follow the track and playback
        unsafe { media::sync(); }
        SYNCING.with(|s| s.set(false));
    }
    let ms = t.elapsed().as_secs_f32() * 1000.0;
    // (window moves and resizes run Windows' own loop inside these: not stalls)
    if ms > 40.0 && !matches!(msg, 0x00A1 | 0x0112 | 0x0231 | 0x0232 | WM_CLOSE | WM_DESTROY) { stall_log(format!("stall {ms:.0} ms handling message 0x{msg:04x} (wparam {:x})", wp.0)); }
    r
}

fn wndproc_inner(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        let xy = |lp: LPARAM| ((lp.0 & 0xffff) as i16 as i32, ((lp.0 >> 16) & 0xffff) as i16 as i32);
        let repaint = |hwnd: HWND| { let _ = InvalidateRect(hwnd, None, false); };
        let redraw = |hwnd: HWND, changed: Option<bool>| { if changed == Some(true) { with_app(|a| { let _ = a.render(); }); repaint(hwnd); } };
        match msg {
            WM_NCCALCSIZE if wp.0 != 0 => {
                // bitsdojo_window's frame handling (what makes left-edge resizing smooth): let Windows compute its
                // frame, then make the client the whole window pushed 1px above the top
                let p = &mut *(lp.0 as *mut NCCALCSIZE_PARAMS);
                if IsZoomed(hwnd).as_bool() {
                    let dpi = GetDpiForWindow(hwnd);
                    let f = GetSystemMetricsForDpi(SM_CXFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
                    p.rgrc[0].left += f; p.rgrc[0].top += f; p.rgrc[0].right -= f; p.rgrc[0].bottom -= f;
                    return LRESULT(0);
                }
                let initial = p.rgrc[0];
                let def = DefWindowProcW(hwnd, msg, wp, lp);
                if def.0 != 0 { return def; }
                let p = &mut *(lp.0 as *mut NCCALCSIZE_PARAMS);
                p.rgrc[0] = initial;
                p.rgrc[0].top -= 1;
                return LRESULT(0);
            }
            WM_NCHITTEST => {
                let (sx, sy) = xy(lp);
                if let Some(r) = with_app(|a| a.nchittest(sx, sy)) { return r; }
            }
            WM_ERASEBKGND => return LRESULT(1),
            WM_ENTERSIZEMOVE => { with_app(|a| a.live = true); }
            WM_EXITSIZEMOVE => { with_app(|a| { a.live = false; let _ = a.render(); }); repaint(hwnd); }
            WM_SIZE => {
                let (pw, ph) = ((lp.0 & 0xffff) as u32, ((lp.0 >> 16) & 0xffff) as u32);
                // minimized: our frame makes Windows report the taskbar stub's size (about 160x28); the frame keeps
                // its real size until the window is restored
                if wp.0 as u32 != SIZE_MINIMIZED && pw > 0 && ph > 0 {
                    with_app(|a| { let _ = a.resize(pw, ph); let _ = a.render(); });
                    repaint(hwnd);
                    let _ = UpdateWindow(hwnd);
                }
                // minimized: nothing is drawn until the window comes back, so its pages go back to Windows (the caches
                // stay; their pages come back from memory on the first frame after restoring)
                if wp.0 as u32 == SIZE_MINIMIZED { let _ = EmptyWorkingSet(GetCurrentProcess()); }
                return LRESULT(0);
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                with_app(|a| { let r = ps.rcPaint; let _ = BitBlt(hdc, r.left, r.top, r.right - r.left, r.bottom - r.top, a.canvas.dc, r.left, r.top, SRCCOPY); });
                let _ = EndPaint(hwnd, &ps);
                return LRESULT(0);
            }
            WM_MOUSEMOVE => {
                // only the window buttons and the menu's items react to the pointer; nothing else has hover effects.
                // A drag paints each step at once — but only after the app is released: a WM_PAINT sent from inside
                // with_app can't reach the app, painted nothing and marked the window clean (the drag looked frozen)
                let (x, y) = xy(lp);
                // far enough with the button held on a row or a cover: the files go out as a system drag (its own
                // loop, run outside the app)
                if let Some(Some((paths, img, share))) = with_app(|a| a.drag_out(x as f32 / a.s, y as f32 / a.s)) {
                    let _ = ReleaseCapture();
                    drag::files(hwnd, &paths, img, share);
                    with_app(|a| { a.drag = None; let _ = a.render(); });
                    repaint(hwnd);
                    return LRESULT(0);
                }
                enum Paint { Nothing, Area(RECT), All, Redraw }
                let paint = with_app(|a| {
                    if !a.tracking {
                        let mut t = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                        let _ = TrackMouseEvent(&mut t);
                        a.tracking = true;
                    }
                    let (dx, dy) = (x as f32 / a.s, y as f32 / a.s);
                    let Some(d) = a.drag else {
                        let hot = a.hover(dx, dy);
                        let tip_gone = a.tip_move(dx, dy);
                        return if hot != a.hot { a.hot = hot; Paint::Redraw } else if tip_gone { Paint::All } else { Paint::Nothing };
                    };
                    let t = Instant::now();
                    if a.drag_log.3.is_none() { a.drag_log = (0, 0, 0.0, Some(t)); }
                    a.drag_to(dx, dy);
                    let p = match d {
                        Drag::Thumb(r, _) if r != Region::Side => Paint::Area(a.render_scroll()), // the page area only
                        Drag::Seek | Drag::Vol => { a.sync_audio(); a.bar_frame(); Paint::Area(a.bar_rect()) } // the play bar only
                        _ => { let _ = a.render(); Paint::All }
                    };
                    let ms = t.elapsed().as_secs_f32() * 1000.0;
                    a.drag_log.0 += 1; a.drag_log.1 += 1; a.drag_log.2 = a.drag_log.2.max(ms);
                    p
                }).unwrap_or(Paint::Nothing);
                match paint {
                    Paint::Area(rc) => { let _ = InvalidateRect(hwnd, Some(&rc), false); let _ = UpdateWindow(hwnd); }
                    Paint::All => { repaint(hwnd); let _ = UpdateWindow(hwnd); }
                    Paint::Redraw => redraw(hwnd, Some(true)),
                    Paint::Nothing => {}
                }
                return LRESULT(0);
            }
            0x02A3 => { // WM_MOUSELEAVE
                let changed = with_app(|a| { a.tracking = false; let gone = a.tip_hide(); if a.hot != Hot::None && a.drag.is_none() { a.hot = Hot::None; true } else { if gone { repaint(hwnd); } false } });
                redraw(hwnd, changed);
                return LRESULT(0);
            }
            WM_LBUTTONDOWN => {
                let (x, y) = xy(lp);
                if with_app(|a| a.tip_hide()) == Some(true) { repaint(hwnd); }
                SetCapture(hwnd);
                let changed = with_app(|a| a.press(x as f32 / a.s, y as f32 / a.s));
                redraw(hwnd, changed);
                let _ = UpdateWindow(hwnd);
                return LRESULT(0);
            }
            WM_LBUTTONUP => {
                let (x, y) = xy(lp);
                let _ = ReleaseCapture();
                let win = with_app(|a| {
                    a.out_drag = None;
                    let (dx, dy) = (x as f32 / a.s, y as f32 / a.s);
                    if let Some(d) = a.drag.take() {
                        // a drag only goes to the log when one of its frames was slow
                        let (_, _, slow, _) = std::mem::replace(&mut a.drag_log, (0, 0, 0.0, None));
                        if slow > 30.0 { stall_log(format!("drag {d:?}: slowest frame {slow:.1} ms")); }
                        if matches!(d, Drag::Seek) { a.seek(a.pos_s); }
                        if matches!(d, Drag::Rows) && !a.pl_drop() { if let Some(c) = a.click_at(dx, dy) { a.click(c); } }
                        if matches!(d, Drag::Queue) { a.queue_drop(); }
                        let _ = a.render(); return None;
                    }
                    let wb = a.win_button(dx, dy);
                    if wb.is_some() { return wb; }
                    if std::env::var("RT_PERF").is_ok() { eprintln!("up at {dx:.0},{dy:.0} -> {:?}", a.click_at(dx, dy)); }
                    if let Some(c) = a.click_at(dx, dy) { if a.click(c) { let _ = a.render(); } }
                    else if a.menu { a.menu = false; let _ = a.render(); }
                    else if a.close_panel_at(dx, dy) { let _ = a.render(); }
                    None
                }).flatten();
                repaint(hwnd);
                // the welcome screen's "Choose folder…": the picker runs outside the app (it has its own message loop)
                if with_app(|a| std::mem::take(&mut a.pick_folder)) == Some(true) {
                    if let Some(p) = setwin::pick_path(hwnd, true) { with_app(|a| { a.add_folder(p); a.save_session(); let _ = a.render(); }); repaint(hwnd); }
                }
                // the tag editor's "Change cover…"
                if with_app(|a| std::mem::take(&mut a.pick_cover)) == Some(true) {
                    if let Some(p) = setwin::pick_picture(hwnd, w!("Choose a cover")) { with_app(|a| { a.tag_cover_file(&p); let _ = a.render(); }); repaint(hwnd); }
                }
                match win {
                    Some(Hot::Min) => { let _ = ShowWindow(hwnd, SW_MINIMIZE); }
                    Some(Hot::Max) => { let _ = ShowWindow(hwnd, if IsZoomed(hwnd).as_bool() { SW_RESTORE } else { SW_MAXIMIZE }); }
                    Some(Hot::Close) => { let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0)); }
                    _ => {}
                }
                return LRESULT(0);
            }
            0x0215 => { // WM_CAPTURECHANGED: something else took the mouse mid-drag (lparam: who; 0 = our own release)
                if lp.0 == 0 || lp.0 == hwnd.0 as isize { return LRESULT(0); }
                with_app(|a| { if let Some(d) = a.drag.take() { stall_log(format!("drag {d:?} lost the mouse (capture taken by another window)")); a.drag_log = (0, 0, 0.0, None); let _ = a.render(); } });
                repaint(hwnd);
                return LRESULT(0);
            }
            0x020C => { // WM_XBUTTONUP: the mouse's back button goes up a folder
                if ((wp.0 >> 16) & 0xffff) == 1 { let changed = with_app(|a| a.folder_up()); redraw(hwnd, changed); }
                return LRESULT(1);
            }
            WM_LBUTTONDBLCLK => {
                let (x, y) = xy(lp);
                SetCapture(hwnd);
                let changed = with_app(|a| {
                    let (dx, dy) = (x as f32 / a.s, y as f32 / a.s);
                    match a.click_at(dx, dy) { Some(c @ (Click::Track(..) | Click::QueueRow(_) | Click::Tile(..))) => a.dbl_click(c), Some(Click::Search) => { a.focus = true; a.q_word_at(dx); true } _ => a.press(dx, dy) }
                });
                redraw(hwnd, changed);
                return LRESULT(0);
            }
            WM_MOUSEWHEEL => {
                if with_app(|a| a.tip_hide()) == Some(true) { repaint(hwnd); } // it would scroll with the page
                // the wheel closes an open dropdown (or the suggestions) and scrolls nothing; the tag editor keeps the page
                // put under it
                if with_app(|a| if a.sug_visible() { a.sb.shut = true; let _ = a.render(); true } else if a.main_drop() { a.drop = None; a.hot = Hot::None; let _ = a.render(); true } else { let d = ((wp.0 >> 16) & 0xffff) as i16 as f32 / 120.0; let c = a.card_wheel(d); if c { let _ = a.render(); } c }) == Some(true) { repaint(hwnd); return LRESULT(0); }
                let delta = ((wp.0 >> 16) & 0xffff) as i16 as f32;
                let mut p = POINT { x: xy(lp).0, y: xy(lp).1 };
                let _ = ScreenToClient(hwnd, &mut p);
                // a burst of wheel messages (a free-spinning or high-resolution wheel, a touchpad sends hundreds a second)
                // moves the position for each but draws once, when the last of the burst is handled: a frame per message
                // piled them up faster than they were drawn, and the list froze until the queue drained
                let mut next = MSG::default();
                let more = PeekMessageW(&mut next, hwnd, WM_MOUSEWHEEL, WM_MOUSEWHEEL, PM_NOREMOVE).as_bool();
                let t = Instant::now();
                let r = with_app(|a| {
                    let (dx, dy) = (p.x as f32 / a.s, p.y as f32 / a.s);
                    if let Some(r) = a.region_at(dx, dy) {
                        let before = a.pos[r as usize];
                        a.wheel(r, delta / 120.0);
                        if a.pos[r as usize] != before { a.wheel_dirty = Some(r); }
                    }
                    if more { return None; }
                    let r = a.wheel_dirty.take()?;
                    if r == Region::Side { let _ = a.render(); return Some(None); }
                    Some(Some(a.render_scroll()))
                }).flatten();
                let ms = t.elapsed().as_secs_f32() * 1000.0;
                if ms > 30.0 { stall_log(format!("wheel step {ms:.1} ms (|delta| {})", (delta as i32).abs())); }
                match r { Some(Some(rc)) => { let _ = InvalidateRect(hwnd, Some(&rc), false); let _ = UpdateWindow(hwnd); } Some(None) => { repaint(hwnd); let _ = UpdateWindow(hwnd); } None => {} }
                return LRESULT(0);
            }
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                if with_app(|a| a.tip_hide()) == Some(true) { repaint(hwnd); }
                let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
                let changed = with_app(|a| a.key(wp.0 as u16, ctrl));
                if changed == Some(true) { with_app(|a| { if a.focus { SetTimer(hwnd, 5, 530, None); } }); }
                redraw(hwnd, changed);
                // the media keys go on to DefWindowProc, which makes them WM_APPCOMMAND
                if changed == Some(true) || (msg == WM_KEYDOWN && !media::is_media_key(wp.0)) { return LRESULT(0); }
            }
            WM_CHAR => {
                let changed = with_app(|a| a.type_char(wp.0 as u16));
                redraw(hwnd, changed);
                return LRESULT(0);
            }
            WM_TIMER => {
                match wp.0 {
                    3 => {
                        // idle prefetch: decode queued covers until input arrives or the queue is empty
                        loop {
                            if with_app(|a| a.prefetch_one()) != Some(true) { let _ = KillTimer(hwnd, 3); break; }
                            if GetQueueStatus(QS_INPUT | QS_PAINT) >> 16 != 0 { break; } // high word: messages waiting now
                        }
                    }
                    2 => {
                        // playback tick: only the play bar is redrawn, unless the track changed or the lit lyrics line moved
                        let r = with_app(|a| {
                            // tick as often as the seek knob moves a whole pixel (16..250 ms)
                            let (l, r) = a.seek_span();
                            let ms = ((1000.0 * a.cur_secs().max(1.0) / ((r - l) * a.s).max(1.0)) as u32).clamp(16, 250);
                            if ms != a.tick_ms { a.tick_ms = ms; let _ = SetTimer(hwnd, 2, ms, None); }
                            let changed = a.tick();
                            a.presence_sync();
                            if a.lib.plays_waiting(2) { a.lib.flush_plays(); } // written a little after the track changed
                            let lyr = a.pane == Some(Pane::Lyrics) && a.lyric_index() != a.lyric_line;
                            if changed || lyr { let _ = a.render(); None } else { a.bar_frame(); Some(a.bar_rect()) }
                        });
                        match r { Some(Some(r)) => { let _ = InvalidateRect(hwnd, Some(&r), false); } _ => repaint(hwnd) }
                    }
                    12 => { let _ = KillTimer(hwnd, 12); with_app(|a| a.start_scan()); }
                    open::GATHER_TIMER => { with_app(|a| { a.take_gathered(); let _ = a.render(); }); repaint(hwnd); }
                    tip::TIP_TIMER => { if with_app(|a| a.tip_fire()) == Some(true) { repaint(hwnd); } }
                    side::Q_HOLD_TIMER => {
                        // an Up next row held long enough: it lifts, ready to be moved
                        let _ = KillTimer(hwnd, side::Q_HOLD_TIMER);
                        if with_app(|a| a.queue_lift() && { let _ = a.render(); true }) == Some(true) { repaint(hwnd); }
                    }
                    9 => {
                        // a scan's progress in the settings window, and on the welcome screen of an empty library
                        if with_app(|a| { a.render_settings(); a.lib.n_tracks == 0 && { let _ = a.render(); true } }) == Some(true) { repaint(hwnd); }
                    }
                    11 => {
                        // the lyrics gliding to the current line: frames until it settles (or the pane closes)
                        with_app(|a| { if a.pane != Some(Pane::Lyrics) { let _ = KillTimer(hwnd, 11); } else { let _ = a.render(); } });
                        repaint(hwnd);
                    }
                    10 => {
                        // a too-long title sliding: only the play bar
                        let r = with_app(|a| { a.bar_frame(); a.bar_rect() });
                        if let Some(r) = r { let _ = InvalidateRect(hwnd, Some(&r), false); }
                    }
                    8 => {
                        // shortly after launch: each other tab drawn once offscreen (what's on screen is put back), so the
                        // first visit to a tab is as quick as later ones. One tab per tick: input waits for one at most
                        let more = with_app(|a| {
                            if a.menu || a.main_drop() { a.warm = Some(Vec::new()); return false; }
                            let w = a.warm.get_or_insert_with(|| (0..=playlists::TAB).rev().filter(|&i| i != a.tab).collect());
                            let Some(i) = w.pop() else { return false };
                            let more = !w.is_empty();
                            if i != a.tab { a.warm_tab(i); }
                            more
                        });
                        if more == Some(true) { let _ = SetTimer(hwnd, 8, 40, None); } else { let _ = KillTimer(hwnd, 8); }
                    }
                    7 => {
                        // the scroll glide: one step, then only the page area is redrawn (the side pane fully if it moved)
                        let r = with_app(|a| {
                            let (moved, side) = a.anim_step();
                            if !moved { let _ = KillTimer(hwnd, 7); return None; }
                            if side { let _ = a.render(); return Some(None); }
                            Some(Some(a.render_scroll()))
                        }).flatten();
                        match r { Some(Some(rc)) => { let _ = InvalidateRect(hwnd, Some(&rc), false); let _ = UpdateWindow(hwnd); } Some(None) => repaint(hwnd), None => {} }
                    }
                    6 => {
                        // a broad search keeps writing its matches between input events; the page refreshes ~10x a second
                        let t = Instant::now();
                        loop {
                            let more = with_app(|a| { let f = a.build_first(); a.lib.build_step(f) }) == Some(true);
                            if !more { let _ = KillTimer(hwnd, 6); with_app(|a| if a.focus { a.sug_refresh(); }); break; }
                            if GetQueueStatus(QS_INPUT | QS_PAINT) >> 16 != 0 || t.elapsed().as_millis() >= 100 { break; }
                        }
                        with_app(|a| { let _ = a.render(); });
                        repaint(hwnd);
                    }
                    4 => {
                        let _ = KillTimer(hwnd, 4);
                        with_app(|a| { a.apply_query(); a.open = None; a.jump(Region::Main, 0); a.list_reveal = true; let _ = a.render(); });
                        repaint(hwnd);
                    }
                    5 => {
                        // the search caret blinks: only the search box is redrawn
                        let r = with_app(|a| { if !a.focus { let _ = KillTimer(hwnd, 5); a.caret_on = true; return None; } a.caret_on = !a.caret_on; Some(a.render_search()) }).flatten();
                        if let Some(r) = r { let _ = InvalidateRect(hwnd, Some(&r), false); }
                    }
                    _ => { with_app(|a| { a.update_stats(); let _ = a.render(); }); repaint(hwnd); }
                }
                return LRESULT(0);
            }
            WM_GETMINMAXINFO => {
                let dpi = GetDpiForWindow(hwnd).max(96) as i32;
                let mm = &mut *(lp.0 as *mut MINMAXINFO);
                mm.ptMinTrackSize = POINT { x: 900 * dpi / 96, y: 560 * dpi / 96 };
                return LRESULT(0);
            }
            WM_DPICHANGED => {
                let dpi = (wp.0 & 0xffff) as f32;
                with_app(|a| a.set_dpi(dpi));
                let r = &*(lp.0 as *const RECT);
                let _ = SetWindowPos(hwnd, HWND::default(), r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
                return LRESULT(0);
            }
            // the window losing the focus closes an open dropdown (going on to DefWindowProc)
            WM_ACTIVATE if wp.0 & 0xffff == 0 => {
                if with_app(|a| a.main_drop() && { a.drop = None; a.hot = Hot::None; let _ = a.render(); true }) == Some(true) { repaint(hwnd); }
            }
            0x0205 => { // WM_RBUTTONUP: the right-click menu for rows and covers
                if with_app(|a| a.tip_hide()) == Some(true) { repaint(hwnd); }
                let (x, y) = xy(lp);
                let changed = with_app(|a| a.open_ctx(x as f32 / a.s, y as f32 / a.s));
                redraw(hwnd, changed);
                return LRESULT(0);
            }
            scan::WM_SCAN => { with_app(|a| a.finish_scan(wp.0 == 1)); repaint(hwnd); return LRESULT(0); }
            m if taskbar::is_created(m) => { if let Some(p) = with_app(|a| a.playing) { taskbar::create(hwnd, p); } return LRESULT(0); }
            // a taskbar preview button (THBN_CLICKED)
            WM_COMMAND if (wp.0 >> 16) & 0xffff == 0x1800 => {
                with_app(|a| {
                    match (wp.0 & 0xffff) as u32 { taskbar::ID_PREV => a.prev(), taskbar::ID_PLAY => a.toggle_play(), taskbar::ID_NEXT => a.next(), _ => {} }
                    let _ = a.render();
                });
                repaint(hwnd);
                return LRESULT(0);
            }
            // the taskbar preview (HIWORD/LOWORD of lp: the largest size it may be) and Aero Peek's look at the window
            // files dropped on the window; paths handed over by a second launch (Explorer's "Open with")
            WM_DROPFILES => {
                let paths = open::dropped(wp);
                if drag::active() { return LRESULT(0); } // our own files, dragged out and dropped back
                with_app(|a| { a.open_paths(paths); let _ = a.render(); });
                repaint(hwnd);
                return LRESULT(0);
            }
            WM_COPYDATA => {
                let Some(l) = open::received(lp) else { return LRESULT(0) };
                if IsIconic(hwnd).as_bool() { let _ = ShowWindow(hwnd, SW_RESTORE); }
                let _ = SetForegroundWindow(hwnd);
                let t = Instant::now();
                let open = with_app(|a| { a.gather(l); let o = t.elapsed(); let _ = a.render(); o });
                repaint(hwnd);
                // testing: how long a hand-over took to handle, and the frame's parts (RT_PERF)
                if std::env::var_os("RT_PERF").is_some() { let prof = with_app(|a| a.prof.clone()).unwrap_or_default(); stall_log(format!("open: {:.2} ms to queue and start, {:.2} ms with the frame {:?}", open.unwrap_or_default().as_secs_f64() * 1e3, t.elapsed().as_secs_f64() * 1e3, prof)); }
                return LRESULT(1);
            }
            WM_DWMSENDICONICTHUMBNAIL => {
                let (mw, mh) = (((lp.0 >> 16) & 0xffff) as u32, (lp.0 & 0xffff) as u32);
                if let Some(Some(b)) = with_app(|a| a.thumb_card(mw, mh)) { let _ = DwmSetIconicThumbnail(hwnd, b, 0); let _ = DeleteObject(b); }
                return LRESULT(0);
            }
            WM_DWMSENDICONICLIVEPREVIEWBITMAP => {
                if let Some(Some(b)) = with_app(|a| a.peek_bitmap()) { let _ = DwmSetIconicLivePreviewBitmap(hwnd, b, None, 0); let _ = DeleteObject(b); }
                return LRESULT(0);
            }
            // the media flyout's buttons and seek bar, and the hardware media keys (media.rs)
            media::WM_SMTC => { if media::message(wp, lp) { repaint(hwnd); } return LRESULT(0); }
            WM_APPCOMMAND => { if let Some(drawn) = media::app_command(lp) { if drawn { repaint(hwnd); } return LRESULT(1); } }
            open::WM_OUTSIDE => { with_app(|a| { a.outside_arrived(); let _ = a.render(); }); repaint(hwnd); return LRESULT(0); }
            WM_ART => { with_app(|a| { let _ = a.render(); }); repaint(hwnd); return LRESULT(0); }
            audio::WM_AUDIO => {
                let full = with_app(|a| a.audio_event(wp.0 & 0xff, (wp.0 >> 8) as u32, lp.0 as u64));
                redraw(hwnd, full);
                return LRESULT(0);
            }
            WM_DESTROY => { drag::unregister(hwnd); with_app(|a| { a.tick(); a.listen_end(); a.save_session(); }); PostQuitMessage(0); return LRESULT(0); }
            watch::WM_CHANGED => {
                // a rescan once it's been quiet 4 s (not for Grovr's own tag writes: it rescans after those itself)
                if with_app(|a| a.quiet_until.is_some_and(|t| Instant::now() < t)) != Some(true) { SetTimer(hwnd, 12, 4000, None); }
                return LRESULT(0);
            }
            lyricfind::WM_LYRICS => { with_app(|a| { a.lyr_news(lp.0); let _ = a.render(); }); repaint(hwnd); return LRESULT(0); }
            tagfind::WM_TAGFIND => { with_app(|a| { a.tagf_news(wp.0, lp.0); let _ = a.render(); }); repaint(hwnd); return LRESULT(0); }
            coverfind::WM_COVERS => { with_app(|a| { a.find_news(wp.0, lp.0); let _ = a.render(); }); repaint(hwnd); return LRESULT(0); }
            tagedit::WM_TAGS => { with_app(|a| { a.tag_progress(wp.0); let _ = a.render(); }); repaint(hwnd); return LRESULT(0); }
            drag::WM_DROPPED => {
                let paths = drag::take_dropped();
                if std::env::var("RT_DROPTEST").is_ok() { eprintln!("dropped: {paths:?}"); }
                if !paths.is_empty() { with_app(|a| { a.open_paths(paths); let _ = a.render(); }); repaint(hwnd); }
                return LRESULT(0);
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wp, lp)
    }
}

fn main() -> Result<()> {
    unsafe {
        // RT_SCAN=<folder>;<folder>.. RT_SCANDIR=<library folder>: scan into that folder's library.new.db, timed
        if let Ok(v) = std::env::var("RT_SCAN") {
            let dir = std::path::PathBuf::from(std::env::var("RT_SCANDIR").unwrap_or_else(|_| ".".into()));
            let folders: Vec<std::path::PathBuf> = v.split(';').filter(|x| !x.is_empty()).map(std::path::PathBuf::from).collect();
            let t = Instant::now();
            let r = scan::run_blocking(&folders, &dir);
            println!("scan: {:?} in {:.1} s", r.err(), t.elapsed().as_secs_f32());
            return Ok(());
        }
        // RT_DECODE=<file>[@secs]=<out.f32>: decode the way playback does, write raw f32 frames, print the format
        if let Ok(v) = std::env::var("RT_DECODE") {
            let (src, out) = v.rsplit_once('=').unwrap_or((&v, "decode.f32"));
            let (file, at) = match src.rsplit_once('@') { Some((f, t)) if t.parse::<f64>().is_ok() => (f, t.parse().unwrap()), _ => (src, 0.0) };
            match audio::dump(std::path::Path::new(file), at, std::path::Path::new(out)) { Ok(f) => println!("{} Hz {} ch {} bit", f.rate, f.ch, f.bits), Err(e) => println!("error: {e}") }
            return Ok(());
        }
        // RT_SHARE=<file>|<secs>[|<cover>]: convert it the way a drag into a chat does; print where, how big, how long
        if let Ok(v) = std::env::var("RT_SHARE") {
            let p: Vec<&str> = v.split('|').collect();
            let file = std::path::PathBuf::from(p[0]);
            let it = share::Item { src: file.clone(), file, title: "Test title".into(), artist: "Test artist".into(), album: "Test album".into(), cover: p.get(2).map(std::path::PathBuf::from), secs: p.get(1).and_then(|s| s.parse().ok()).unwrap_or(0.0) };
            let t = Instant::now();
            match share::convert(&it) { Ok(o) => println!("{} | {} bytes | {:.2} s", o.display(), std::fs::metadata(&o).map_or(0, |m| m.len()), t.elapsed().as_secs_f32()), Err(e) => println!("error: {e}") }
            return Ok(());
        }
        // --register / --unregister: Grovr's place in Windows (the installer and uninstaller run these)
        if std::env::args().any(|a| a == "--register") { return integrate::register(); }
        if std::env::args().any(|a| a == "--unregister") { integrate::unregister(); return Ok(()); }
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let _ = windows::Win32::System::Ole::OleInitialize(None); // dragging files out of the window needs OLE
        // RT_DRAGTEST=<file>;<file>..: the file list a drop target would receive from a drag of these
        if let Ok(v) = std::env::var("RT_DRAGTEST") { for f in drag::test(&v.split(';').map(std::path::PathBuf::from).collect::<Vec<_>>()) { println!("{f}"); } return Ok(()); }
        // Grovr already open on this library: it takes what this launch was given, and this launch ends
        let lib_dir = library::find_dir();
        if std::env::var("RT_BENCH").is_err() && open::hand_over(&lib_dir, &open::launch()) { return Ok(()); }
        let inst = GetModuleHandleW(None)?;
        let class = w!("Grovr");
        // the icon embedded by build.rs (resource 1): the taskbar's and Alt+Tab's
        let icon = LoadIconW(inst, PCWSTR(1 as *const u16)).unwrap_or_default();
        let wc = WNDCLASSW { style: CS_DBLCLKS, lpfnWndProc: Some(wndproc), hInstance: inst.into(), lpszClassName: class, hCursor: LoadCursorW(HINSTANCE::default(), IDC_ARROW)?, hIcon: icon, ..Default::default() };
        RegisterClassW(&wc);
        taskbar::register();
        let sdpi = GetDpiForSystem() as i32;
        let (ww, wh) = (1280 * sdpi / 96, 800 * sdpi / 96);
        let (sx, sy) = ((GetSystemMetrics(SM_CXSCREEN) - ww) / 2, (GetSystemMetrics(SM_CYSCREEN) - wh) / 2);
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), class, w!("Grovr"), WS_OVERLAPPEDWINDOW, sx, sy, ww, wh, HWND::default(), HMENU::default(), inst, None)?;
        open::mark(hwnd, &lib_dir);
        drag::register(hwnd); // files dropped on the window, and drag pictures drawn over it
        let _ = DwmExtendFrameIntoClientArea(hwnd, &MARGINS { cxLeftWidth: 0, cxRightWidth: 0, cyTopHeight: 1, cyBottomHeight: 0 });
        let round = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &round as *const _ as *const _, size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32);
        // the taskbar preview is a card Grovr draws (thumb.rs), not a picture of the window
        let on = BOOL(1);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_FORCE_ICONIC_REPRESENTATION, &on as *const _ as *const _, size_of::<BOOL>() as u32);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_HAS_ICONIC_BITMAP, &on as *const _ as *const _, size_of::<BOOL>() as u32);
        let dark = BOOL(1);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const _, size_of::<BOOL>() as u32);
        // Windows 11's 1px window border: a soft mid-grey edge (not the bright default, not invisible)
        let border: u32 = 0x0036_3636;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, &border as *const _ as *const _, size_of::<u32>() as u32);
        let _ = SetWindowPos(hwnd, HWND::default(), 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER);

        let t_open = Instant::now();
        let mut app = App::new(hwnd)?;
        let t_open = t_open.elapsed().as_secs_f32() * 1000.0;
        // RT_BENCH=WIDTHxHEIGHT@SCALE renders this UI offscreen at that size and prints timings (no window shown);
        // RT_SHOT=<file> also writes the frame (raw BGRA) for checking a page by eye.
        if let Ok(spec) = std::env::var("RT_BENCH") {
            let (wh, sc) = spec.split_once('@').unwrap_or((&spec, "1"));
            let (bw, bh) = wh.split_once('x').map(|(a, b)| (a.parse::<u32>().unwrap(), b.parse::<u32>().unwrap())).unwrap();
            let scale: f32 = sc.parse().unwrap();
            app.set_dpi(scale * 96.0);
            app.resize(bw, bh)?;
            let t = Instant::now(); let _ = app.render(); let cold = t.elapsed().as_secs_f32() * 1000.0;
            while app.prefetch_one() {}
            if let Ok(v) = std::env::var("RT_GOTO") { app.goto_row = v.replace(',', "").parse::<u64>().ok().map(|n| n.saturating_sub(1)); let _ = app.render(); let _ = app.render(); }
            let n = 20;
            let mut acc: Vec<(&str, f32)> = Vec::new();
            let t = Instant::now();
            for _ in 0..n { let _ = app.render(); for (k, (name, ms)) in app.prof.iter().enumerate() { if acc.len() <= k { acc.push((name, 0.0)); } acc[k].1 += ms; } }
            let warm = t.elapsed().as_secs_f32() * 1000.0 / n as f32;
            println!("  phases (ms): {}", acc.iter().map(|(nm, ms)| format!("{nm} {:.1}", ms / n as f32)).collect::<Vec<_>>().join(" | "));
            // RT_SEL=<row>,<row>.. chooses Tracks-page rows; RT_CTX=x,y right-clicks there (DIPs) — for looking at both
            if let Ok(v) = std::env::var("RT_SEL") { for r in v.split(',').filter_map(|x| x.parse::<u64>().ok()) { if let Some(&t) = app.lib.ids(library::List::Tracks, r, r + 1).first() { app.selected.insert(t); } } let _ = app.render(); }
            if let Some((x, y)) = std::env::var("RT_CTX").ok().and_then(|v| v.split_once(',').and_then(|(a, b)| Some((a.parse::<f32>().ok()?, b.parse::<f32>().ok()?)))) { app.open_ctx(x, y); app.hot = Hot::Ctx(std::env::var("RT_CTXHOT").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(1)); let _ = app.render(); } // RT_CTXHOT=<n>: the nth item lit (a submenu's opens)
            // RT_DROP=1 opens the Sort dropdown (its second choice under the pointer)
            if std::env::var("RT_DROP").is_ok() { app.click(Click::Sort); app.hot = Hot::Drop(1); let _ = app.render(); }
            // RT_TIP=x,y (DIPs): the pointer rests there: its tooltip, then the play bar's own redraw over it, checked
            // against a full frame (the bar must put the tooltip back, not paint over it)
            if let Some((x, y)) = std::env::var("RT_TIP").ok().and_then(|v| v.split_once(',').and_then(|(a, b)| Some((a.parse::<f32>().ok()?, b.parse::<f32>().ok()?)))) {
                app.tracking = true;
                let _ = app.tip_move(x, y);
                let shown = app.tip_fire();
                println!("  tip at {x},{y}: {}", app.tip.as_ref().map_or("(none)".to_string(), |t| format!("{:?}", t.text)));
                if shown {
                    let full = app.canvas.bytes().to_vec();
                    for _ in 0..5 { app.bar_frame(); }
                    let n = app.canvas.bytes().iter().zip(&full).filter(|(a, b)| a != b).count();
                    println!("  5 play-bar redraws vs the full frame: {n} bytes differ");
                }
            }
            // RT_SETBODY=<scroll DIPs>: the settings window's contents drawn over the frame instead (its own window isn't captured)
            if let Some(sc) = std::env::var("RT_SETBODY").ok().and_then(|v| v.parse::<f32>().ok()) {
                let (w, h) = (app.canvas.w as f32, app.canvas.h as f32);
                if let Some(r) = ts::Rect::from_ltrb(0.0, 0.0, w, h) { app.pm().fill_rect(r, &paint(PAGE, false), ts::Transform::identity(), None); }
                let mut t = Vec::new();
                let page = std::env::var("RT_SETPAGE").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
                // RT_ALSO=<device id>: that device shown as playing along
                if let Ok(id) = std::env::var("RT_ALSO") { app.prefs.also.push(id); }
                app.settings_view(&mut t, page, sc);
            }
            // RT_OPENPATHS=<path>;<path>..: open them as from Explorer; print the queue (o: from outside) and the music folders
            if let Ok(v) = std::env::var("RT_OPENPATHS") {
                app.open_paths(v.split(';').map(std::path::PathBuf::from).collect());
                for i in 0..app.queue.len().min(40) { let Some(t) = app.queue.get(i) else { break }; let tr = app.lib.track(t); println!("{}{} {} | {} | {} | {}", if i == app.qi { ">" } else { " " }, if library::is_outside(t) { "o" } else { "l" }, tr.title, tr.artist, app.lib.album(tr.album).title, app.lib.path(t).display()); }
                println!("folders: {:?}", app.prefs.folders);
            }
            // RT_QDRAG=<row>,<y> (with RT_PANE=queue) holds Up next's row (0: the one after the playing track) and moves
            // the pointer to y (DIPs)
            if let Some((k, y)) = std::env::var("RT_QDRAG").ok().and_then(|v| v.split_once(',').and_then(|(a, b)| Some((a.parse::<u64>().ok()?, b.parse::<f32>().ok()?)))) {
                let (qi, x) = (app.qi + 1 + k, app.w - SIDE_W + 60.0);
                if let Some(r) = app.hits.iter().find(|h| h.1 == Click::QueueRow(qi)).map(|h| h.0) {
                    let _ = app.press(x, r.1 + 16.0);
                    app.queue_lift();
                    app.drag_to(x, y);
                    let _ = app.render();
                }
            }
            if let Ok(f) = std::env::var("RT_SHOT") { let _ = std::fs::write(&f, app.canvas.bytes()); println!("  frame {}x{} -> {f}", app.canvas.w, app.canvas.h); }
            let t = Instant::now(); for _ in 0..n { app.render_bar(); } let bar = t.elapsed().as_secs_f32() * 1000.0 / n as f32;
            let (mut scroll, mut idle) = (0.0f32, 0.0f32);
            let r = if app.tab == 1 || app.tab == GENRES { Region::Detail } else { Region::Main };
            {
                let (s, h) = (app.s, app.h);
                let _ = app.render();
                for k in 1..=24 { let v = app.pos[r as usize] + app.fx(if k % 7 == 0 { -40.0 } else { 15.0 }); app.set_scroll(r, v); let _ = app.render_scroll(); }
                let shifted = app.canvas.bytes().to_vec();
                let _ = app.render();
                let full = app.canvas.bytes().to_vec();
                let (w, cwp) = (app.canvas.w as usize, (app.content_w() * s).round() as usize);
                let (y0, y1) = ((TOP * s).round() as usize, ((h - BAR) * s).round() as usize);
                let (mut worst, mut n) = (0i32, 0usize);
                for y in y0..y1 { for x in 0..cwp { for c in 0..3 { let i = (y * w + x) * 4 + c; let d = (shifted[i] as i32 - full[i] as i32).abs(); if d > 0 { n += 1; worst = worst.max(d); } } } }
                if let Ok(f) = std::env::var("RT_SHIFTDUMP") { let _ = std::fs::write(format!("{f}.shift"), &shifted); let _ = std::fs::write(format!("{f}.full"), &full); }
                println!("  24 glide frames vs a full redraw at the same place: {n} channels differ, worst {worst}");
            }
            let base = app.pos[r as usize];
            let _ = app.render(); while app.prefetch_one() {}
            for k in 1..=n {
                // one glide frame of a wheel notch (a sixth of 90 DIPs), redrawing only the page, as the window does
                let v = base + app.fx(15.0) * k as Fx;
                app.set_scroll(r, v);
                let t = Instant::now(); let _ = app.render_scroll(); scroll += t.elapsed().as_secs_f32() * 1000.0;
                let t = Instant::now(); while app.prefetch_one() {} idle += t.elapsed().as_secs_f32() * 1000.0;
            }
            app.live = true;
            let t = Instant::now(); for k in 0..n { app.resize(bw - (k % 2) * 60, bh)?; let _ = app.render(); } let drag = t.elapsed().as_secs_f32() * 1000.0 / n as f32;
            let mut pmc = PROCESS_MEMORY_COUNTERS_EX2::default();
            pmc.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32;
            let _ = GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc as *mut _ as *mut PROCESS_MEMORY_COUNTERS, pmc.cb);
            println!("  open library + startup {t_open:.0} ms ({} albums, {} artists, {} tracks)", app.lib.n_albums, app.lib.n_artists, app.lib.n_tracks);
            println!("{bw}x{bh} @{scale} tab {}: first frame {cold:.1} ms | full redraw {warm:.1} ms | scroll frame {:.1} ms (+{:.1} idle) | resize step {drag:.1} ms | play-bar tick {bar:.2} ms | memory {:.1} MB",
                app.tab, scroll / n as f32, idle / n as f32, pmc.PrivateWorkingSetSize as f32 / 1048576.0);
            return Ok(());
        }
        let mut r = RECT::default();
        GetClientRect(hwnd, &mut r)?;
        app.resize((r.right - r.left).max(1) as u32, (r.bottom - r.top).max(1) as u32)?;
        let _ = app.render();
        let stats = app.stats.is_some();
        APP.with(|a| *a.borrow_mut() = Some(app));
        media::init(hwnd);
        if stats { SetTimer(hwnd, 1, 1000, None); }
        SetTimer(hwnd, 2, 250, None);
        SetTimer(hwnd, 8, 600, None);
        let _ = ShowWindow(hwnd, SW_SHOW);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        Ok(())
    }
}
