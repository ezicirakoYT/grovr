//! Resize test for the music player design: a native Win32 window drawn with Direct2D and shown
//! through DirectComposition (flip-model swap chain, no redirection bitmap). Every resize step is
//! drawn and presented inside WM_SIZE before Windows continues, so right-anchored parts of the UI
//! stay put while dragging the left edge. The sub line shows live memory use and frame time.
#![windows_subsystem = "windows"]

use std::cell::RefCell;
use std::mem::{size_of, ManuallyDrop};
use std::time::Instant;
use windows::core::*;
use windows::Foundation::Numerics::Matrix3x2;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::ProcessStatus::*;
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const TOP: f32 = 42.0; // top bar
const SUB: f32 = 44.0; // count / sort line
const BAR: f32 = 84.0; // play bar
const PAD: f32 = 32.0;
const TILE_MIN: f32 = 168.0;
const GAP_X: f32 = 22.0;
const GAP_Y: f32 = 26.0;
const EDGE: f32 = 6.0; // resize border inside the window

static COVERS: &[u8] = include_bytes!("../assets/covers.bin");
static ALBUMS: &str = include_str!("../assets/albums.txt");

fn rgb(hex: u32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r: ((hex >> 16) & 255) as f32 / 255.0, g: ((hex >> 8) & 255) as f32 / 255.0, b: (hex & 255) as f32 / 255.0, a: 1.0 }
}
fn grey(v: f32) -> D2D1_COLOR_F { D2D1_COLOR_F { r: v, g: v, b: v, a: 1.0 } }
fn rc(l: f32, t: f32, r: f32, b: f32) -> D2D_RECT_F { D2D_RECT_F { left: l, top: t, right: r, bottom: b } }
fn pt(x: f32, y: f32) -> D2D_POINT_2F { D2D_POINT_2F { x, y } }
fn w16(s: &str) -> Vec<u16> { s.encode_utf16().collect() }

#[derive(Clone, Copy, PartialEq)]
enum Hot { None, Min, Max, Close, Tab(usize) }

struct Album { title: Vec<u16>, sub: Vec<u16>, bmp: Option<ID2D1Bitmap1> }

struct Fmt { left: IDWriteTextFormat, right: IDWriteTextFormat }

struct App {
    hwnd: HWND,
    dpi: f32,
    w: f32,
    h: f32,
    swap: Option<IDXGISwapChain1>, // None in gdi mode
    px: (u32, u32),
    paint_dc: Option<HDC>, // the window DC while handling WM_PAINT (gdi mode)
    ctx: ID2D1DeviceContext,
    _dcomp: Option<IDCompositionDevice>,
    _target: Option<IDCompositionTarget>,
    _visual: Option<IDCompositionVisual>,
    target_bmp: Option<ID2D1Bitmap1>,
    brush: ID2D1SolidColorBrush,
    body: Fmt,
    small: Fmt,
    title: Fmt,
    tabs: Vec<(IDWriteTextLayout, f32, f32)>, // layout, width, height
    tab_x: Vec<(f32, f32)>,
    active_tab: usize,
    facets: Vec<(f32, ID2D1PathGeometry1)>,
    icon: Vec<(f32, ID2D1PathGeometry1)>,
    albums: Vec<Album>,
    playing: Option<ID2D1Bitmap1>,
    scroll: f32,
    hot: Hot,
    tracking: bool,
    mem: Vec<u16>,
    frame_ms: f32,
}

fn swap_mode() -> String {
    if std::env::var_os("RT_COMP").is_some() { return "comp".into(); }
    std::env::var("RT_MODE").unwrap_or_else(|_| "blt".into())
}
/// gdi: draw with Direct2D offscreen, copy to the window in WM_PAINT like a classic Win32 app.
fn gdi_mode() -> bool { swap_mode() == "gdi" }
/// child: Flutter's structure. An empty top-level frame window; a child window filling it owns a copy-model
/// swap chain. The frame's WM_SIZE resizes the child, whose WM_SIZE draws the new size before returning.
fn child_mode() -> bool { swap_mode() == "child" }

thread_local! {
    static FRAME_WND: std::cell::Cell<HWND> = const { std::cell::Cell::new(HWND(std::ptr::null_mut())) };
    static CHILD: std::cell::Cell<HWND> = const { std::cell::Cell::new(HWND(std::ptr::null_mut())) };
}
fn comp_mode() -> bool { swap_mode() == "comp" }
/// Like Flutter under DWM: don't wait for vblank in Present (DwmFlush paces resizing). RT_VSYNC=1 waits.
fn present_interval() -> u32 { if std::env::var_os("RT_VSYNC").is_some() { 1 } else if swap_mode() == "blt" { 0 } else { 1 } }

thread_local! { static APP: RefCell<Option<App>> = const { RefCell::new(None) }; }

fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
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

/// Triangles grouped by grey level, so the faceted background is ~15 fills per frame and no bitmap.
unsafe fn facet_geometry(f: &ID2D1Factory1) -> Result<Vec<(f32, ID2D1PathGeometry1)>> {
    const W: f32 = 2600.0; const H: f32 = 1700.0; const CELL: f32 = 150.0;
    let mut seed: u32 = 7;
    let mut rnd = move || { seed = seed.wrapping_mul(1664525).wrapping_add(1013904223); (seed >> 8) as f32 / 16777216.0 };
    let (cols, rows) = ((W / CELL) as usize + 3, (H / CELL) as usize + 3);
    let mut p = vec![vec![(0.0f32, 0.0f32); cols]; rows];
    for (y, row) in p.iter_mut().enumerate() {
        for (x, q) in row.iter_mut().enumerate() {
            *q = (x as f32 * CELL - CELL + (rnd() - 0.5) * 0.76 * CELL, y as f32 * CELL - CELL + (rnd() - 0.5) * 0.76 * CELL);
        }
    }
    let l = { let v = [0.55f32, -0.62, 0.56]; let n = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt(); [v[0] / n, v[1] / n, v[2] / n] };
    let mut groups: std::collections::BTreeMap<u32, Vec<[(f32, f32); 3]>> = Default::default();
    for y in 0..rows - 1 {
        for x in 0..cols - 1 {
            let (a, b, c, e) = (p[y][x], p[y][x + 1], p[y + 1][x], p[y + 1][x + 1]);
            let tris = if (x + y) % 2 == 1 { [[a, b, e], [a, e, c]] } else { [[a, b, c], [b, e, c]] };
            for t in tris {
                let (nx, ny) = (rnd() - 0.5, rnd() - 0.5);
                let m = (nx * nx + ny * ny + 1.0).sqrt();
                let lam = ((nx * l[0] + ny * l[1] + l[2]) / m).max(0.0);
                let (cx, cy) = ((t[0].0 + t[1].0 + t[2].0) / 3.0 / 1920.0, (t[0].1 + t[1].1 + t[2].1) / 3.0 / 1200.0);
                let glow = (1.0 - ((cx - 0.82).powi(2) + (cy - 0.05).powi(2)).sqrt() / 1.05).max(0.0);
                let v = (14.0 + 13.0 * lam * (0.45 + 0.75 * glow) + 4.0 * glow).round() as u32;
                groups.entry(v).or_default().push(t);
            }
        }
    }
    let mut out = Vec::new();
    for (v, tris) in groups {
        let g = f.CreatePathGeometry()?;
        let s = g.Open()?;
        for t in tris {
            s.BeginFigure(pt(t[0].0, t[0].1), D2D1_FIGURE_BEGIN_FILLED);
            s.AddLines(&[pt(t[1].0, t[1].1), pt(t[2].0, t[2].1)]);
            s.EndFigure(D2D1_FIGURE_END_CLOSED);
        }
        s.Close()?;
        out.push((v as f32 / 255.0, g));
    }
    Ok(out)
}

/// The faceted-disc app icon (option B), 8 wedges around (31, 21).
unsafe fn icon_geometry(f: &ID2D1Factory1) -> Result<Vec<(f32, ID2D1PathGeometry1)>> {
    let tones = [0xf2, 0xc9, 0x9a, 0x7a, 0x8e, 0xb2, 0xd6, 0xe8];
    let (cx, cy, r) = (31.0f32, 21.0f32, 8.0f32);
    let pts: Vec<(f32, f32)> = (0..8).map(|i| { let a = (-90.0 + 45.0 * i as f32).to_radians(); (cx + r * a.cos(), cy + r * a.sin()) }).collect();
    let mut out = Vec::new();
    for i in 0..8 {
        let g = f.CreatePathGeometry()?;
        let s = g.Open()?;
        s.BeginFigure(pt(cx, cy), D2D1_FIGURE_BEGIN_FILLED);
        s.AddLines(&[pt(pts[i].0, pts[i].1), pt(pts[(i + 1) % 8].0, pts[(i + 1) % 8].1)]);
        s.EndFigure(D2D1_FIGURE_END_CLOSED);
        s.Close()?;
        out.push((tones[i] as f32 / 255.0, g));
    }
    Ok(out)
}

/// Decode a cover JPEG once, straight into a GPU bitmap at its stored (tile) size.
unsafe fn decode(wic: &IWICImagingFactory, ctx: &ID2D1DeviceContext, bytes: &'static [u8]) -> Option<ID2D1Bitmap1> {
    let stream = wic.CreateStream().ok()?;
    stream.InitializeFromMemory(bytes).ok()?;
    let dec = wic.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand).ok()?;
    let frame = dec.GetFrame(0).ok()?;
    let conv = wic.CreateFormatConverter().ok()?;
    conv.Initialize(&frame, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None::<&IWICPalette>, 0.0, WICBitmapPaletteTypeMedianCut).ok()?;
    ctx.CreateBitmapFromWicBitmap(&conv, None).ok()
}

impl App {
    unsafe fn new(hwnd: HWND) -> Result<App> {
        let dpi = GetDpiForWindow(hwnd) as f32;
        let mut r = RECT::default();
        GetClientRect(hwnd, &mut r)?;
        let (pw, ph) = ((r.right - r.left).max(1) as u32, (r.bottom - r.top).max(1) as u32);

        let mut d3d: Option<ID3D11Device> = None;
        // RT_WARP=1 renders on the CPU (Microsoft's WARP rasterizer) instead of the graphics driver, to compare memory
        let driver = if std::env::var_os("RT_WARP").is_some() { D3D_DRIVER_TYPE_WARP } else { D3D_DRIVER_TYPE_HARDWARE };
        D3D11CreateDevice(None::<&IDXGIAdapter>, driver, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut d3d), None, None)?;
        let d3d = d3d.unwrap();
        let dxgi: IDXGIDevice = d3d.cast()?;
        let factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
        // RT_MODE picks how frames reach the screen:
        //   blt  (default) window-attached, old "copy" model like Flutter/ANGLE: frames go through the window's
        //        redirection surface, which Windows keeps in step with the window's geometry while sizing
        //   flip window-attached flip model (measured: 38% of frames lag a left-edge resize)
        //   comp DirectComposition (measured: 37% lag)
        let comp = comp_mode();
        let blt = matches!(swap_mode().as_str(), "blt" | "child");
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: pw, Height: ph, Format: DXGI_FORMAT_B8G8R8A8_UNORM, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT, BufferCount: if blt { 1 } else { 2 },
            Scaling: if comp || blt { DXGI_SCALING_STRETCH } else { DXGI_SCALING_NONE },
            SwapEffect: if comp { DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL } else if blt { DXGI_SWAP_EFFECT_SEQUENTIAL } else { DXGI_SWAP_EFFECT_FLIP_DISCARD },
            AlphaMode: if comp { DXGI_ALPHA_MODE_IGNORE } else { DXGI_ALPHA_MODE_UNSPECIFIED },
            ..Default::default()
        };
        let swap = if gdi_mode() {
            None
        } else if comp {
            Some(factory.CreateSwapChainForComposition(&dxgi, &desc, None::<&IDXGIOutput>)?)
        } else {
            Some(factory.CreateSwapChainForHwnd(&d3d, hwnd, &desc, None, None::<&IDXGIOutput>)?)
        };

        let d2f: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
        let d2dev = d2f.CreateDevice(&dxgi)?;
        let ctx = d2dev.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
        ctx.SetDpi(dpi, dpi);

        let (dcomp, target, visual) = if comp {
            let dcomp: IDCompositionDevice = DCompositionCreateDevice(&dxgi)?;
            let target = dcomp.CreateTargetForHwnd(hwnd, true)?;
            let visual = dcomp.CreateVisual()?;
            visual.SetContent(swap.as_ref().unwrap())?;
            target.SetRoot(&visual)?;
            dcomp.Commit()?;
            (Some(dcomp), Some(target), Some(visual))
        } else {
            (None, None, None)
        };

        let brush = ctx.CreateSolidColorBrush(&rgb(0xffffff), None)?;
        let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
        let body = fmt(&dw, 13.5, DWRITE_FONT_WEIGHT_NORMAL)?;
        let small = fmt(&dw, 12.5, DWRITE_FONT_WEIGHT_NORMAL)?;
        let title = fmt(&dw, 14.0, DWRITE_FONT_WEIGHT_SEMI_BOLD)?;
        let tabfmt = text_format(&dw, 12.5, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING)?;
        let mut tabs = Vec::new();
        for name in ["ALBUMS", "ARTISTS", "FOLDERS", "TRACKS"] {
            let s = w16(name);
            let lay = dw.CreateTextLayout(&s, &tabfmt, 400.0, TOP)?;
            if let Ok(l1) = lay.cast::<IDWriteTextLayout1>() {
                l1.SetCharacterSpacing(0.0, 0.75, 0.0, DWRITE_TEXT_RANGE { startPosition: 0, length: s.len() as u32 })?;
            }
            let mut m = DWRITE_TEXT_METRICS::default();
            lay.GetMetrics(&mut m)?;
            tabs.push((lay, m.width, m.height));
        }

        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let count = u32::from_le_bytes(COVERS[0..4].try_into().unwrap()) as usize;
        let mut off = 4;
        let mut bmps = Vec::with_capacity(count);
        for _ in 0..count {
            let n = u32::from_le_bytes(COVERS[off..off + 4].try_into().unwrap()) as usize;
            // RT_NOCOVERS=1 skips cover decoding, to measure what the images cost
            bmps.push(if std::env::var_os("RT_NOCOVERS").is_some() { None } else { decode(&wic, &ctx, &COVERS[off + 4..off + 4 + n]) });
            off += 4 + n;
        }
        let mut lines = ALBUMS.lines();
        let _now = lines.next();
        let playing = bmps.remove(0);
        let albums = lines.zip(bmps).map(|(l, bmp)| {
            let (t, s) = l.split_once('\t').unwrap_or((l, ""));
            Album { title: w16(t), sub: w16(s), bmp }
        }).collect();

        let mut app = App {
            hwnd, dpi, w: 0.0, h: 0.0, swap, px: (pw, ph), paint_dc: None, ctx, _dcomp: dcomp, _target: target, _visual: visual, target_bmp: None, brush,
            body, small, title, tabs, tab_x: Vec::new(), active_tab: 0,
            facets: facet_geometry(&d2f)?, icon: icon_geometry(&d2f)?, albums, playing,
            scroll: 0.0, hot: Hot::None, tracking: false, mem: Vec::new(), frame_ms: 0.0,
        };
        app.bind_target(pw, ph)?;
        app.update_mem();
        Ok(app)
    }

    unsafe fn bind_target(&mut self, pw: u32, ph: u32) -> Result<()> {
        let bmp = match &self.swap {
            Some(swap) => {
                let surface: IDXGISurface = swap.GetBuffer(0)?;
                let props = D2D1_BITMAP_PROPERTIES1 {
                    pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
                    dpiX: self.dpi, dpiY: self.dpi,
                    bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                    colorContext: ManuallyDrop::new(None),
                };
                self.ctx.CreateBitmapFromDxgiSurface(&surface, Some(&props))?
            }
            None => {
                // gdi mode: an offscreen GPU target that can hand out a GDI DC, copied to the window in WM_PAINT
                let props = D2D1_BITMAP_PROPERTIES1 {
                    pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
                    dpiX: self.dpi, dpiY: self.dpi,
                    bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_GDI_COMPATIBLE,
                    colorContext: ManuallyDrop::new(None),
                };
                self.ctx.CreateBitmap(D2D_SIZE_U { width: pw, height: ph }, None, 0, &props)?
            }
        };
        self.px = (pw, ph);
        self.ctx.SetTarget(&bmp);
        self.target_bmp = Some(bmp);
        self.w = pw as f32 * 96.0 / self.dpi;
        self.h = ph as f32 * 96.0 / self.dpi;
        Ok(())
    }

    unsafe fn resize(&mut self, pw: u32, ph: u32) -> Result<()> {
        self.ctx.SetTarget(None::<&ID2D1Image>);
        self.target_bmp = None;
        if let Some(swap) = &self.swap { swap.ResizeBuffers(0, pw, ph, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SWAP_CHAIN_FLAG(0))?; }
        self.bind_target(pw, ph)
    }

    unsafe fn set_dpi(&mut self, dpi: f32) {
        self.dpi = dpi;
        self.ctx.SetDpi(dpi, dpi);
    }

    fn update_mem(&mut self) {
        unsafe {
            // PrivateWorkingSetSize is the number Task Manager shows in its Memory column
            let mut pmc = PROCESS_MEMORY_COUNTERS_EX2::default();
            pmc.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32;
            let _ = GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc as *mut _ as *mut PROCESS_MEMORY_COUNTERS, pmc.cb);
            let mb = |b: usize| b as f32 / 1048576.0;
            self.mem = w16(&format!(
                "Memory {:.1} MB (as in Task Manager) · last frame {:.1} ms",
                mb(pmc.PrivateWorkingSetSize), self.frame_ms
            ));
        }
    }

    // ---- layout helpers (DIPs)
    fn search_box(&self) -> (f32, f32) {
        let gear = self.w - 138.0 - 8.0 - 34.0;
        let right = gear - 8.0;
        let tabs_end = self.tab_x.last().map(|t| t.1).unwrap_or(400.0);
        ((right - 380.0).max(tabs_end + 60.0), right)
    }
    fn grid(&self) -> (usize, f32, f32) {
        let avail = self.w - 2.0 * PAD;
        let cols = ((avail + GAP_X) / (TILE_MIN + GAP_X)).floor().max(1.0);
        let tw = (avail - (cols - 1.0) * GAP_X) / cols;
        (cols as usize, tw, tw + 48.0)
    }
    fn max_scroll(&self) -> f32 {
        let (cols, _, th) = self.grid();
        let rows = self.albums.len().div_ceil(cols) as f32;
        let content = rows * (th + GAP_Y) - GAP_Y + 10.0 + 40.0;
        (content - (self.h - BAR - TOP - SUB)).max(0.0)
    }

    fn hit(&self, x: f32, y: f32) -> Hot {
        if y >= TOP { return Hot::None; }
        if x >= self.w - 46.0 { return Hot::Close; }
        if x >= self.w - 92.0 { return Hot::Max; }
        if x >= self.w - 138.0 { return Hot::Min; }
        for (i, (a, b)) in self.tab_x.iter().enumerate() {
            if x >= *a && x < *b { return Hot::Tab(i); }
        }
        Hot::None
    }

    unsafe fn nchittest(&self, sx: i32, sy: i32) -> LRESULT {
        let mut p = POINT { x: sx, y: sy };
        let _ = ScreenToClient(self.hwnd, &mut p);
        let (x, y) = (p.x as f32 * 96.0 / self.dpi, p.y as f32 * 96.0 / self.dpi);
        if !IsZoomed(top_window(self.hwnd)).as_bool() {
            let (l, r, t, b) = (x < EDGE, x >= self.w - EDGE, y < EDGE, y >= self.h - EDGE);
            let ht = match (l, r, t, b) {
                (true, _, true, _) => HTTOPLEFT,
                (_, true, true, _) => HTTOPRIGHT,
                (true, _, _, true) => HTBOTTOMLEFT,
                (_, true, _, true) => HTBOTTOMRIGHT,
                (true, ..) => HTLEFT,
                (_, true, ..) => HTRIGHT,
                (_, _, true, _) => HTTOP,
                (.., true) => HTBOTTOM,
                _ => HTNOWHERE,
            };
            if ht != HTNOWHERE { return LRESULT(ht as isize); }
        }
        if y < TOP {
            let (sl, _) = self.search_box();
            let controls = x < 50.0 || x >= sl - 8.0 - 34.0 || self.hit(x, y) != Hot::None;
            return LRESULT(if controls { HTCLIENT } else { HTCAPTION } as isize);
        }
        LRESULT(HTCLIENT as isize)
    }

    // ---- drawing
    unsafe fn fill(&self, r: D2D_RECT_F, c: u32) { self.brush.SetColor(&rgb(c)); self.ctx.FillRectangle(&r, &self.brush); }
    unsafe fn line(&self, x0: f32, y0: f32, x1: f32, y1: f32, c: u32, w: f32) {
        self.brush.SetColor(&rgb(c));
        self.ctx.DrawLine(pt(x0, y0), pt(x1, y1), &self.brush, w, None::<&ID2D1StrokeStyle>);
    }
    unsafe fn text(&self, s: &[u16], f: &IDWriteTextFormat, r: D2D_RECT_F, c: u32) {
        self.brush.SetColor(&rgb(c));
        self.ctx.DrawText(s, f, &r, &self.brush, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
    }
    unsafe fn ring(&self, x: f32, y: f32, r: f32, c: u32, w: f32) {
        self.brush.SetColor(&rgb(c));
        self.ctx.DrawEllipse(&D2D1_ELLIPSE { point: pt(x, y), radiusX: r, radiusY: r }, &self.brush, w, None::<&ID2D1StrokeStyle>);
    }
    unsafe fn dot(&self, x: f32, y: f32, r: f32, c: u32) {
        self.brush.SetColor(&rgb(c));
        self.ctx.FillEllipse(&D2D1_ELLIPSE { point: pt(x, y), radiusX: r, radiusY: r }, &self.brush);
    }

    unsafe fn render(&mut self) -> Result<()> {
        let t0 = Instant::now();
        self.scroll = self.scroll.clamp(0.0, self.max_scroll());
        // tab positions (needed by hit-testing too)
        let mut x = 60.0;
        self.tab_x.clear();
        for (_, tw, _) in &self.tabs { self.tab_x.push((x, x + tw + 20.0)); x += tw + 20.0 + 6.0; }

        let c = self.ctx.clone();
        let (w, h) = (self.w, self.h);
        c.BeginDraw();
        c.SetTransform(&Matrix3x2::identity());
        c.Clear(Some(&rgb(0x161616)));

        // faceted background behind the library area: vector, no bitmap
        c.PushAxisAlignedClip(&rc(0.0, TOP, w, h - BAR), D2D1_ANTIALIAS_MODE_ALIASED);
        c.SetAntialiasMode(D2D1_ANTIALIAS_MODE_ALIASED);
        c.SetTransform(&Matrix3x2::translation(0.0, TOP));
        for (g, geo) in &self.facets { self.brush.SetColor(&grey(*g)); c.FillGeometry(geo, &self.brush, None::<&ID2D1Brush>); }
        c.SetTransform(&Matrix3x2::identity());
        c.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);

        // count line: left-anchored count + live stats, right-anchored sort
        self.text(&w16("72 albums"), &self.body.left, rc(PAD, TOP, PAD + 120.0, TOP + SUB), 0x8e8e8e);
        self.text(&self.mem, &self.small.left, rc(PAD + 96.0, TOP, w - 200.0, TOP + SUB), 0x5e5e5e);
        self.text(&w16("Sort  Artist  ⌄"), &self.body.right, rc(w - PAD - 160.0, TOP, w - PAD, TOP + SUB), 0x8e8e8e);

        // album grid
        let (cols, tw, th) = self.grid();
        let y0 = TOP + SUB + 10.0 - self.scroll;
        c.PushAxisAlignedClip(&rc(0.0, TOP + SUB, w, h - BAR), D2D1_ANTIALIAS_MODE_ALIASED);
        for (i, a) in self.albums.iter().enumerate() {
            let (col, row) = ((i % cols) as f32, (i / cols) as f32);
            let (x, y) = (PAD + col * (tw + GAP_X), y0 + row * (th + GAP_Y));
            if y > h - BAR || y + th < TOP + SUB { continue; }
            match &a.bmp {
                Some(b) => c.DrawBitmap(b, Some(&rc(x, y, x + tw, y + tw)), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None),
                None => self.fill(rc(x, y, x + tw, y + tw), 0x1f1f1f),
            }
            self.text(&a.title, &self.body.left, rc(x, y + tw + 6.0, x + tw, y + tw + 26.0), 0xd4d4d4);
            self.text(&a.sub, &self.small.left, rc(x, y + tw + 25.0, x + tw, y + tw + 43.0), 0x8e8e8e);
        }
        c.PopAxisAlignedClip();
        c.PopAxisAlignedClip();

        // top bar
        self.fill(rc(0.0, 0.0, w, TOP), 0x101010);
        self.brush.SetColor(&rgb(0x262626));
        c.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: rc(20.0, 10.0, 42.0, 32.0), radiusX: 5.0, radiusY: 5.0 }, &self.brush);
        for (g, geo) in &self.icon { self.brush.SetColor(&grey(*g)); c.FillGeometry(geo, &self.brush, None::<&ID2D1Brush>); }
        self.dot(31.0, 21.0, 1.6, 0x1c1c1c);
        for (i, (lay, _, _)) in self.tabs.iter().enumerate() {
            let col = if i == self.active_tab { 0xf0f0f0 } else if self.hot == Hot::Tab(i) { 0xbdbdbd } else { 0x7c7c7c };
            self.brush.SetColor(&rgb(col));
            c.DrawTextLayout(pt(self.tab_x[i].0 + 10.0, 0.0), lay, &self.brush, D2D1_DRAW_TEXT_OPTIONS_NONE);
        }
        // right side: shuffle, search, settings, window buttons (all anchored to the right edge)
        let (sl, sr) = self.search_box();
        let sh = sl - 8.0 - 17.0;
        // shuffle: two crossing paths with arrowheads on the right
        self.line(sh - 8.0, 16.5, sh + 7.0, 25.5, 0xbdbdbd, 1.4);
        self.line(sh - 8.0, 25.5, sh + 7.0, 16.5, 0xbdbdbd, 1.4);
        self.line(sh + 7.0, 16.5, sh + 3.5, 15.0, 0xbdbdbd, 1.4);
        self.line(sh + 7.0, 16.5, sh + 5.0, 19.8, 0xbdbdbd, 1.4);
        self.line(sh + 7.0, 25.5, sh + 3.5, 27.0, 0xbdbdbd, 1.4);
        self.line(sh + 7.0, 25.5, sh + 5.0, 22.2, 0xbdbdbd, 1.4);
        self.brush.SetColor(&rgb(0x1c1c1c));
        c.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: rc(sl, 6.0, sr, 36.0), radiusX: 5.0, radiusY: 5.0 }, &self.brush);
        self.ring(sl + 16.0, 20.0, 5.0, 0x8e8e8e, 1.4);
        self.line(sl + 19.6, 23.6, sl + 23.0, 27.0, 0x8e8e8e, 1.4);
        self.text(&w16("Search library"), &self.body.left, rc(sl + 30.0, 6.0, sr - 60.0, 36.0), 0x7a7a7a);
        self.text(&w16("Ctrl+F"), &self.small.right, rc(sr - 70.0, 6.0, sr - 10.0, 36.0), 0x5c5c5c);
        let gx = w - 138.0 - 8.0 - 17.0;
        self.ring(gx, 21.0, 6.0, 0xbdbdbd, 1.4);
        self.dot(gx, 21.0, 2.2, 0xbdbdbd);
        for (i, hot) in [Hot::Min, Hot::Max, Hot::Close].iter().enumerate() {
            let (bx, cx) = (w - 138.0 + i as f32 * 46.0, w - 138.0 + i as f32 * 46.0 + 23.0);
            let close = *hot == Hot::Close;
            if self.hot == *hot { self.fill(rc(bx, 0.0, bx + 46.0, TOP), if close { 0xc42b1c } else { 0x1f1f1f }); }
            let gc = if self.hot == *hot { 0xffffff } else { 0x9a9a9a };
            match hot {
                Hot::Min => self.line(cx - 5.0, 21.5, cx + 5.0, 21.5, gc, 1.0),
                Hot::Max => {
                    self.brush.SetColor(&rgb(gc));
                    c.DrawRectangle(&rc(cx - 5.0, 16.5, cx + 5.0, 26.5), &self.brush, 1.0, None::<&ID2D1StrokeStyle>);
                }
                _ => { self.line(cx - 5.0, 16.0, cx + 5.0, 26.0, gc, 1.0); self.line(cx - 5.0, 26.0, cx + 5.0, 16.0, gc, 1.0); }
            }
        }

        // play bar
        let by = h - BAR;
        self.fill(rc(0.0, by, w, h), 0x101010);
        match &self.playing {
            Some(b) => c.DrawBitmap(b, Some(&rc(0.0, by, BAR, h)), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None),
            None => self.fill(rc(0.0, by, BAR, h), 0x1c1c1c),
        }
        let cy = by + 42.0;
        let (px, pp, nx) = (140.0, 196.0, 252.0);
        self.line(px - 7.0, cy - 7.0, px - 7.0, cy + 7.0, 0xc4c4c4, 1.7);
        self.line(px + 6.0, cy - 7.0, px - 3.0, cy, 0xc4c4c4, 1.7);
        self.line(px - 3.0, cy, px + 6.0, cy + 7.0, 0xc4c4c4, 1.7);
        self.line(pp - 4.0, cy - 9.0, pp - 4.0, cy + 9.0, 0xececec, 2.0);
        self.line(pp + 4.0, cy - 9.0, pp + 4.0, cy + 9.0, 0xececec, 2.0);
        self.line(nx + 7.0, cy - 7.0, nx + 7.0, cy + 7.0, 0xc4c4c4, 1.7);
        self.line(nx - 6.0, cy - 7.0, nx + 3.0, cy, 0xc4c4c4, 1.7);
        self.line(nx + 3.0, cy, nx - 6.0, cy + 7.0, 0xc4c4c4, 1.7);
        let right_w = 330.0;
        let pmid_r = w - 24.0 - right_w - 48.0;
        self.text(&w16("Andrew Underberg - Out For Love"), &self.title.left, rc(306.0, by + 12.0, pmid_r - 220.0, by + 32.0), 0xe6e6e6);
        self.text(&w16("Hazbin Hotel (Original Soundtrack)"), &self.body.left, rc(306.0, by + 31.0, pmid_r - 220.0, by + 50.0), 0x9a9a9a);
        self.text(&w16("0:45 / 1:30"), &self.body.right, rc(pmid_r - 90.0, by + 12.0, pmid_r, by + 32.0), 0xcfcfcf);
        self.text(&w16("★★★★☆"), &self.small.right, rc(pmid_r - 190.0, by + 12.0, pmid_r - 100.0, by + 32.0), 0x8a8a8a);
        self.text(&w16("♡"), &self.body.right, rc(pmid_r - 230.0, by + 12.0, pmid_r - 200.0, by + 32.0), 0xa6a6a6);
        let (sx0, sx1, sy) = (306.0, pmid_r, by + 62.0);
        self.line(sx0, sy, sx1, sy, 0x3a3a3a, 2.0);
        let f = sx0 + (sx1 - sx0) * 0.5;
        self.line(sx0, sy, f, sy, 0xd8d8d8, 2.0);
        self.dot(f, sy, 6.0, 0x101010);
        self.ring(f, sy, 5.0, 0xe6e6e6, 2.0);
        // right controls, anchored to the right edge
        let mut rx = w - 24.0 - 9.0;
        for k in 0..6 {
            match k {
                0 => { for (o, l) in [(-5.0, 4.0), (0.0, -3.0), (5.0, 2.0)] { self.line(rx + o, cy - 8.0, rx + o, cy + 8.0, 0xa6a6a6, 1.4); self.dot(rx + o, cy + l, 2.2, 0xa6a6a6); } }
                1 | 2 => { for d in [-5.0, 0.0, 5.0] { self.line(rx - 8.0, cy + d, rx + 8.0, cy + d, 0xa6a6a6, 1.4); } }
                3 => {
                    let (v0, v1) = (rx - 84.0 + 9.0, rx + 9.0);
                    self.line(v0, cy, v1, cy, 0x3a3a3a, 2.0);
                    let vf = v0 + 84.0 * 0.62;
                    self.line(v0, cy, vf, cy, 0xbdbdbd, 2.0);
                    self.dot(vf, cy, 6.0, 0x101010);
                    self.ring(vf, cy, 5.0, 0xd0d0d0, 2.0);
                    rx -= 84.0;
                }
                4 => { self.line(rx - 6.0, cy - 3.0, rx - 6.0, cy + 3.0, 0xa6a6a6, 1.4); self.line(rx - 6.0, cy - 3.0, rx + 2.0, cy - 8.0, 0xa6a6a6, 1.4); self.line(rx - 6.0, cy + 3.0, rx + 2.0, cy + 8.0, 0xa6a6a6, 1.4); }
                _ => { self.line(rx - 8.0, cy - 4.0, rx + 8.0, cy - 4.0, 0xa6a6a6, 1.4); self.line(rx - 8.0, cy + 4.0, rx + 8.0, cy + 4.0, 0xa6a6a6, 1.4); }
            }
            rx -= 36.0;
        }

        match &self.swap {
            Some(swap) => {
                c.EndDraw(None, None)?;
                swap.Present(present_interval(), DXGI_PRESENT(0)).ok()?;
            }
            None => {
                // gdi mode: copy the finished frame onto the window's own surface (the path DWM keeps in step
                // with the window's size). GetDC must be called inside BeginDraw/EndDraw.
                let interop: ID2D1GdiInteropRenderTarget = c.cast()?;
                let src = interop.GetDC(D2D1_DC_INITIALIZE_MODE_COPY)?;
                let (dst, owned) = match self.paint_dc { Some(d) => (d, false), None => (GetDC(self.hwnd), true) };
                let _ = BitBlt(dst, 0, 0, self.px.0 as i32, self.px.1 as i32, src, 0, 0, SRCCOPY);
                if owned { ReleaseDC(self.hwnd, dst); }
                interop.ReleaseDC(None)?;
                c.EndDraw(None, None)?;
            }
        }
        self.frame_ms = t0.elapsed().as_secs_f32() * 1000.0;
        Ok(())
    }
}

/// The frame window (the top-level one): itself in single-window modes.
fn top_window(fallback: HWND) -> HWND { let t = FRAME_WND.with(|t| t.get()); if t.0.is_null() { fallback } else { t } }

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        let xy = |lp: LPARAM| ((lp.0 & 0xffff) as i16 as i32, ((lp.0 >> 16) & 0xffff) as i16 as i32);
        let top = top_window(hwnd);
        let child = CHILD.with(|c| c.get());
        let is_top = hwnd == top;
        let is_child = !child.0.is_null() && hwnd == child;
        if is_top && !child.0.is_null() {
            // child mode, frame window: only frame duties; the child draws
            match msg {
                WM_SIZE => {
                    let (pw, ph) = ((lp.0 & 0xffff) as i32, ((lp.0 >> 16) & 0xffff) as i32);
                    if pw > 0 && ph > 0 { let _ = MoveWindow(child, 0, 0, pw, ph, true); }
                    return LRESULT(0);
                }
                WM_ERASEBKGND => return LRESULT(1),
                WM_PAINT => { let mut ps = PAINTSTRUCT::default(); BeginPaint(hwnd, &mut ps); let _ = EndPaint(hwnd, &ps); return LRESULT(0); }
                WM_MOUSEMOVE | WM_LBUTTONUP | WM_MOUSEWHEEL | WM_TIMER | 0x02A3 => return DefWindowProcW(hwnd, msg, wp, lp),
                _ => {}
            }
        }
        if is_child {
            match msg {
                // edges and the caption belong to the frame window: let the hit test fall through to it
                WM_NCHITTEST => {
                    let (sx, sy) = xy(lp);
                    let r = with_app(|a| a.nchittest(sx, sy)).unwrap_or(LRESULT(HTCLIENT as isize));
                    return if r.0 == HTCLIENT as isize { r } else { LRESULT(-1) }; // HTTRANSPARENT
                }
                WM_NCCALCSIZE | WM_GETMINMAXINFO | WM_DPICHANGED | WM_DESTROY => return DefWindowProcW(hwnd, msg, wp, lp),
                _ => {}
            }
        }
        match msg {
            WM_NCCALCSIZE if wp.0 != 0 => {
                // no system title bar or frame: the whole window is ours; when maximized, keep it on screen
                let p = &mut *(lp.0 as *mut NCCALCSIZE_PARAMS);
                if std::env::var_os("RT_NOBD").is_none() && !comp_mode() && !IsZoomed(hwnd).as_bool() {
                    // bitsdojo_window's way (Halcyon): let Windows compute its frame first, then make the client
                    // the whole window pushed 1px above the top, so it never exactly equals the window rect
                    let initial = p.rgrc[0];
                    let def = DefWindowProcW(hwnd, msg, wp, lp);
                    if def.0 != 0 { return def; }
                    let p = &mut *(lp.0 as *mut NCCALCSIZE_PARAMS);
                    p.rgrc[0] = initial;
                    p.rgrc[0].top -= 1;
                    return LRESULT(0);
                }
                if IsZoomed(hwnd).as_bool() {
                    let dpi = GetDpiForWindow(hwnd);
                    let f = GetSystemMetricsForDpi(SM_CXFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
                    p.rgrc[0].left += f; p.rgrc[0].top += f; p.rgrc[0].right -= f; p.rgrc[0].bottom -= f;
                }
                if comp_mode() || child_mode() || std::env::var_os("RT_OLDCALC").is_some() { return LRESULT(0); }
                // Returning 0 lets Windows copy the old client pixels to the new client's top-left corner, so on a
                // left-edge drag the old frame shifts with the left edge until we repaint (the "lurch").
                // WVR_VALIDRECTS with source == destination (same screen rect) keeps pixels where they already are.
                let r = p.rgrc[0];
                p.rgrc[1] = r;
                p.rgrc[2] = r;
                return LRESULT(0x0400); // WVR_VALIDRECTS
            }
            WM_NCHITTEST => {
                let (sx, sy) = xy(lp);
                if let Some(r) = with_app(|a| a.nchittest(sx, sy)) { return r; }
            }
            WM_ERASEBKGND => return LRESULT(1),
            WM_SIZE => {
                let (pw, ph) = ((lp.0 & 0xffff) as u32, ((lp.0 >> 16) & 0xffff) as u32);
                if pw > 0 && ph > 0 {
                    if gdi_mode() {
                        // paint the new size through WM_PAINT right away; DWM waits for this paint before
                        // showing the new geometry
                        with_app(|a| { let _ = a.resize(pw, ph); });
                        let _ = InvalidateRect(hwnd, None, false);
                        let _ = UpdateWindow(hwnd);
                    } else {
                        // draw and present the new size right now, then let DWM compose it before the next step
                        with_app(|a| { let _ = a.resize(pw, ph); let _ = a.render(); });
                        if std::env::var_os("RT_NOFLUSH").is_none() { let _ = DwmFlush(); }
                    }
                }
                return LRESULT(0);
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                with_app(|a| { a.paint_dc = Some(hdc); let _ = a.render(); a.paint_dc = None; });
                let _ = EndPaint(hwnd, &ps);
                return LRESULT(0);
            }
            WM_MOUSEMOVE => {
                let (x, y) = xy(lp);
                with_app(|a| {
                    if !a.tracking {
                        let mut t = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                        let _ = TrackMouseEvent(&mut t);
                        a.tracking = true;
                    }
                    let hot = a.hit(x as f32 * 96.0 / a.dpi, y as f32 * 96.0 / a.dpi);
                    if hot != a.hot { a.hot = hot; let _ = a.render(); }
                });
                return LRESULT(0);
            }
            0x02A3 => { // WM_MOUSELEAVE
                with_app(|a| { a.tracking = false; if a.hot != Hot::None { a.hot = Hot::None; let _ = a.render(); } });
                return LRESULT(0);
            }
            WM_LBUTTONUP => {
                let (x, y) = xy(lp);
                let hot = with_app(|a| {
                    let h = a.hit(x as f32 * 96.0 / a.dpi, y as f32 * 96.0 / a.dpi);
                    if let Hot::Tab(i) = h { a.active_tab = i; let _ = a.render(); }
                    h
                });
                match hot {
                    Some(Hot::Min) => { let _ = ShowWindow(top, SW_MINIMIZE); }
                    Some(Hot::Max) => { let _ = ShowWindow(top, if IsZoomed(top).as_bool() { SW_RESTORE } else { SW_MAXIMIZE }); }
                    Some(Hot::Close) => { let _ = PostMessageW(top, WM_CLOSE, WPARAM(0), LPARAM(0)); }
                    _ => {}
                }
                return LRESULT(0);
            }
            WM_MOUSEWHEEL => {
                let delta = ((wp.0 >> 16) & 0xffff) as i16 as f32;
                with_app(|a| { a.scroll -= delta / 120.0 * 90.0; let _ = a.render(); });
                return LRESULT(0);
            }
            WM_TIMER => {
                with_app(|a| { a.update_mem(); let _ = a.render(); });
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
            WM_DESTROY => { PostQuitMessage(0); return LRESULT(0); }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wp, lp)
    }
}

fn main() -> Result<()> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let inst = GetModuleHandleW(None)?;
        let class = w!("MusicResizeTest");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: inst.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(HINSTANCE::default(), IDC_ARROW)?,
            ..Default::default()
        };
        RegisterClassW(&wc);
        let sdpi = GetDpiForSystem() as i32;
        let (ww, wh) = (1280 * sdpi / 96, 800 * sdpi / 96);
        let (sx, sy) = ((GetSystemMetrics(SM_CXSCREEN) - ww) / 2, (GetSystemMetrics(SM_CYSCREEN) - wh) / 2);
        let style = if child_mode() { WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN } else { WS_OVERLAPPEDWINDOW };
        let hwnd = CreateWindowExW(
            if comp_mode() { WS_EX_NOREDIRECTIONBITMAP } else { WINDOW_EX_STYLE(0) }, class, w!("Music — resize test"), style,
            sx, sy, ww, wh, HWND::default(), HMENU::default(), inst, None,
        )?;
        FRAME_WND.with(|t| t.set(hwnd));
        // keep the DWM shadow and Windows 11 rounded corners on the borderless window; dark border
        let _ = DwmExtendFrameIntoClientArea(hwnd, &MARGINS { cxLeftWidth: 0, cxRightWidth: 0, cyTopHeight: 1, cyBottomHeight: 0 });
        let round = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &round as *const _ as *const _, size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32);
        let dark = BOOL(1);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const _, size_of::<BOOL>() as u32);
        let _ = SetWindowPos(hwnd, HWND::default(), 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER);

        // child mode: the drawing surface is a child window that always fills the frame
        let render = if child_mode() {
            let mut cr = RECT::default();
            GetClientRect(hwnd, &mut cr)?;
            let c = CreateWindowExW(WINDOW_EX_STYLE(0), class, w!(""), WS_CHILD | WS_VISIBLE,
                0, 0, cr.right - cr.left, cr.bottom - cr.top, hwnd, HMENU::default(), inst, None)?;
            CHILD.with(|ch| ch.set(c));
            c
        } else { hwnd };
        let app = App::new(render)?;
        APP.with(|a| *a.borrow_mut() = Some(app));
        SetTimer(render, 1, 1000, None);
        let _ = ShowWindow(hwnd, SW_SHOW);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        Ok(())
    }
}
