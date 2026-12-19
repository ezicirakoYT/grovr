//! Settings in a window of its own (owned by the player, dark title bar), drawn with the app's own renderer into its
//! own frame buffer; and what it starts: adding and removing music folders, rescans, the background picture.
use crate::*;
use std::path::PathBuf;
use std::sync::Arc;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;

/// The settings window: its handle, frame buffer, scale, what's clickable, and how far it's scrolled.
pub struct SetWin { pub hwnd: HWND, pub canvas: Canvas, pub s: f32, pub hits: Vec<((f32, f32, f32, f32), Click)>, pub scroll: f32, pub content_h: f32, pub page: usize }

/// What a click in the settings window needs done once the app is released (a dialog runs its own message loop).
pub enum SetAct { Redraw, PickFolder, PickPicture }

static REGISTERED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

impl App {
    pub(crate) fn open_settings(&mut self) { unsafe { self.open_settings_() } }
    unsafe fn open_settings_(&mut self) {
        if let Some(sw) = &self.setwin { let _ = ShowWindow(sw.hwnd, SW_RESTORE); let _ = SetForegroundWindow(sw.hwnd); return; }
        let inst = GetModuleHandleW(None).unwrap_or_default();
        if !REGISTERED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            let wc = WNDCLASSW { lpfnWndProc: Some(settings_proc), hInstance: inst.into(), hIcon: LoadIconW(inst, PCWSTR(1 as *const u16)).unwrap_or_default(), lpszClassName: w!("GrovrSettings"), hCursor: LoadCursorW(HINSTANCE::default(), IDC_ARROW).unwrap_or_default(), ..Default::default() };
            RegisterClassW(&wc);
        }
        // the pages under their tabs, 620 x 620 DIPs, centred over the player
        let s = self.s;
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_MINIMIZEBOX;
        let mut r = RECT { left: 0, top: 0, right: (620.0 * s) as i32, bottom: (620.0 * s) as i32 };
        let _ = AdjustWindowRectExForDpi(&mut r, style, false, WINDOW_EX_STYLE(0), (s * 96.0) as u32);
        let (ow, oh) = (r.right - r.left, r.bottom - r.top);
        let mut m = RECT::default();
        let _ = GetWindowRect(self.hwnd, &mut m);
        let (x, y) = (m.left + ((m.right - m.left) - ow) / 2, m.top + ((m.bottom - m.top) - oh) / 2);
        let Ok(hwnd) = CreateWindowExW(WINDOW_EX_STYLE(0), w!("GrovrSettings"), w!("Grovr Settings"), style, x, y.max(0), ow, oh, self.hwnd, None, inst, None) else { return };
        let dark = BOOL(1);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const c_void, 4);
        let cap: u32 = 0x00121212;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_CAPTION_COLOR, &cap as *const _ as *const c_void, 4);
        let s = GetDpiForWindow(hwnd) as f32 / 96.0;
        let mut cr = RECT::default();
        let _ = GetClientRect(hwnd, &mut cr);
        let Some(canvas) = self.new_canvas((cr.right - cr.left).max(1) as u32, (cr.bottom - cr.top).max(1) as u32, s) else { let _ = DestroyWindow(hwnd); return };
        self.setwin = Some(SetWin { hwnd, canvas, s, hits: Vec::new(), scroll: 0.0, content_h: 0.0, page: 0 });
        self.render_settings();
        let _ = ShowWindow(hwnd, SW_SHOW);
    }

    pub(crate) unsafe fn new_canvas(&self, w: u32, h: u32, s: f32) -> Option<Canvas> {
        let target = self.dw.GetGdiInterop().ok()?.CreateBitmapRenderTarget(HDC::default(), w, h).ok()?;
        target.SetPixelsPerDip(s).ok()?;
        let params = self.dw.CreateRenderingParams().ok()?;
        let renderer: IDWriteTextRenderer = Renderer { target: target.clone(), params }.into();
        let mut c = Canvas { target, renderer, dc: HDC::default(), bits: std::ptr::null_mut(), w: 0, h: 0 };
        c.bind();
        Some(c)
    }

    /// Draws the settings window: its frame buffer and scale stand in for the player's while it draws.
    pub(crate) unsafe fn render_settings(&mut self) {
        if self.setwin.as_ref().map_or(true, |w| IsIconic(w.hwnd).as_bool()) { return; }
        let Some(mut sw) = self.setwin.take() else { return };
        std::mem::swap(&mut self.canvas, &mut sw.canvas);
        let (w0, h0, s0) = (self.w, self.h, self.s);
        let hits0 = std::mem::take(&mut self.hits);
        let cuts0 = self.cuts.take(); // the settings' lines aren't the window's
        let (strip0, clip0, paging0) = (self.strip.take(), self.text_clip.take(), self.paging);
        self.paging = false;
        self.s = sw.s;
        self.w = self.canvas.w as f32 / sw.s;
        self.h = self.canvas.h as f32 / sw.s;
        if sw.s != s0 { let _ = self.scratch.borrow().target.SetPixelsPerDip(sw.s); }
        let pm_full = (self.canvas.w, self.canvas.h);
        if let Some(r) = ts::Rect::from_ltrb(0.0, 0.0, pm_full.0 as f32, pm_full.1 as f32) { self.pm().fill_rect(r, &paint(PAGE, false), ts::Transform::identity(), None); }
        let bottom = self.settings_view(sw.page, sw.scroll);
        if self.drop.as_ref().is_some_and(|d| d.settings) { self.draw_drop(); }
        self.flush(); // into the settings window's own canvas, before it's swapped back
        sw.content_h = bottom + 24.0;
        sw.hits = std::mem::take(&mut self.hits);
        if sw.s != s0 { let _ = self.scratch.borrow().target.SetPixelsPerDip(s0); }
        std::mem::swap(&mut self.canvas, &mut sw.canvas);
        (self.w, self.h, self.s) = (w0, h0, s0);
        self.hits = hits0;
        *self.cuts.borrow_mut() = cuts0;
        (self.strip, self.text_clip, self.paging) = (strip0, clip0, paging0);
        let _ = InvalidateRect(sw.hwnd, None, false);
        self.setwin = Some(sw);
    }

    /// A click in the settings window (DIPs). Dialogs are returned, to be opened once the app is released.
    pub(crate) unsafe fn settings_click(&mut self, x: f32, y: f32) -> Option<SetAct> {
        let sw = self.setwin.as_ref()?;
        let c = sw.hits.iter().rev().find(|((l, t, w, h), _)| x >= *l && x < l + w && y >= *t && y < t + h).map(|(_, c)| *c)?;
        if self.drop.as_ref().is_some_and(|d| !d.settings) { self.drop = None; self.hot = Hot::None; } // the player's closes
        let act = if self.drop.is_some() {
            // a list is open: a choice is taken; anywhere else (its own control too) only closes it
            match c { Click::DropItem(i) => self.drop_pick(i as usize), _ => { self.drop = None; None } }
        } else {
            match c {
                Click::AddFolder => Some(SetAct::PickFolder),
                Click::ChooseBg => Some(SetAct::PickPicture),
                Click::RemoveFolder(i) => { if (i as usize) < self.prefs.folders.len() && self.prefs.folders.len() > 1 { self.prefs.folders.remove(i as usize); self.start_scan(); self.watch_folders(); } Some(SetAct::Redraw) }
                Click::SetPage(p) => { if let Some(sw) = &mut self.setwin { sw.page = p as usize; sw.scroll = 0.0; } Some(SetAct::Redraw) }
                Click::Also(i) => {
                    let id = self.au.sh.devices.lock().unwrap().get(i as usize).map(|d| d.0.clone());
                    if let Some(id) = id { if let Some(k) = self.prefs.also.iter().position(|x| *x == id) { self.prefs.also.remove(k); } else { self.prefs.also.push(id); } }
                    self.sync_also();
                    Some(SetAct::Redraw)
                }
                Click::RemoveShare(i) => { if (i as usize) < self.prefs.share.len() { self.prefs.share.remove(i as usize); } Some(SetAct::Redraw) }
                Click::Rescan => { self.start_scan(); Some(SetAct::Redraw) }
                Click::Block => None,
                c => { self.click(c); Some(SetAct::Redraw) }
            }
        };
        self.save_session();
        self.render_settings();
        let _ = self.render();
        let _ = InvalidateRect(self.hwnd, None, false);
        act
    }

    pub(crate) fn add_folder(&mut self, p: String) {
        if !self.prefs.folders.iter().any(|f| f.eq_ignore_ascii_case(&p)) { self.prefs.folders.push(p); self.start_scan(); self.watch_folders(); }
    }
    /// The music folders are watched for changes (watch.rs), from now on these ones.
    pub(crate) fn watch_folders(&self) {
        if std::env::var("RT_BENCH").is_ok() { return; }
        let f: Vec<PathBuf> = self.prefs.folders.iter().map(PathBuf::from).collect();
        crate::watch::start(self.hwnd, &f, &self.lib.dir);
    }

    /// Scans the music folders on a thread of its own; the window swaps the new library in when it's done.
    pub(crate) fn start_scan(&mut self) {
        // a scan already running: this one runs right after it (its folders may have changed meanwhile)
        if self.scan_prog.is_some() { self.scan_again = true; return; }
        if self.prefs.folders.is_empty() { return; }
        let prog = Arc::new(scan::Progress::default());
        prog.phase.store(1, std::sync::atomic::Ordering::Relaxed);
        scan::spawn(self.prefs.folders.iter().map(PathBuf::from).collect(), self.lib.dir.clone(), self.hwnd.0 as isize, prog.clone());
        self.scan_prog = Some(prog);
        self.scan_msg.clear();
        unsafe { SetTimer(self.hwnd, 9, 250, None); } // the settings window shows the progress
    }

    /// The scan is done: the new library replaces the old (the queue, the playing track and the session carry over,
    /// found by their files), and covers nothing uses any more are deleted.
    pub(crate) unsafe fn finish_scan(&mut self, ok: bool) {
        if self.scan_prog.is_none() { return; } // only the scan this window started
        self.scan_prog = None;
        let _ = KillTimer(self.hwnd, 9);
        crate::stall_log(format!("scan: finished (ok {ok})"));
        let dir = self.lib.dir.clone();
        if !ok {
            self.scan_msg = std::fs::read_to_string(dir.join("scan_error.txt")).unwrap_or_else(|_| "The scan failed.".into());
            self.render_settings();
            return;
        }
        // the queue as files, to find it again in the new library (songs from outside keep their numbers and go along)
        let old_paths: Option<Vec<PathBuf>> = match &self.queue { Queue::List(v) if v.len() <= 200_000 => Some(v.iter().map(|&t| self.lib.path(t)).collect()), _ => None };
        let old_ids: Vec<u64> = match &self.queue { Queue::List(v) => v.clone(), _ => Vec::new() };
        let next_path = self.next_q.and_then(|i| self.queue.get(i)).map(|t| self.lib.path(t));
        let outside = self.lib.take_outside();
        drop(std::mem::replace(&mut self.lib, Library::empty()));
        let (db, new_db, old_db) = (dir.join("library.db"), dir.join("library.new.db"), dir.join("library.old.db"));
        let _ = std::fs::remove_file(&old_db);
        // a file just written can be held for a moment (a virus scanner reading it): try for up to 2 s
        let retry = |f: &dyn Fn() -> std::io::Result<()>| { let mut r = f(); for _ in 0..20 { if r.is_ok() { break; } std::thread::sleep(std::time::Duration::from_millis(100)); r = f(); } r };
        // (the first scan on a PC: there may be no library file yet to set aside)
        let mut swapped = (if db.exists() { retry(&|| std::fs::rename(&db, &old_db)) } else { Ok(()) }).and_then(|_| retry(&|| std::fs::rename(&new_db, &db)));
        if let Err(e) = &swapped {
            crate::stall_log(format!("scan: couldn't replace library.db: {e}"));
            if !db.exists() { let _ = std::fs::rename(&old_db, &db); }
            self.scan_msg = "Couldn't replace the library file.".into();
            swapped = Err(std::io::Error::other("kept"));
        }
        let (ad, new_ad, old_ad) = (dir.join("artists"), dir.join("artists.new"), dir.join("artists.old"));
        if new_ad.exists() { let _ = std::fs::remove_dir_all(&old_ad); let _ = std::fs::rename(&ad, &old_ad); let _ = std::fs::rename(&new_ad, &ad); let _ = std::fs::remove_dir_all(&old_ad); }
        self.lib = Library::open();
        self.lib.put_outside(outside);
        let by_path = self.lib.all_paths();
        let n = self.lib.n_tracks;
        match old_paths {
            Some(ps) => {
                let new_id = |k: usize| if library::is_outside(old_ids[k]) { Some(old_ids[k]) } else { by_path.get(&ps[k]).copied() };
                let v: Vec<u64> = (0..ps.len()).filter_map(new_id).collect();
                self.qi = Some(self.qi as usize).filter(|&k| k < ps.len()).and_then(new_id).and_then(|id| v.iter().position(|&x| x == id)).unwrap_or(0) as u64;
                self.queue = Queue::List(v);
            }
            None => { if let Queue::All { seed, .. } = self.queue { self.queue = Queue::All { n, seed }; self.qi = self.qi.min(n.saturating_sub(1)); } }
        }
        // the engine knows the playing track by its old number: tell it the new one, and hand over the next again
        let cur = self.cur();
        self.au.sh.track.store(cur, std::sync::atomic::Ordering::Relaxed);
        if self.gen != 0 && next_path.is_some() { self.send_next(); }
        // nothing from the old library stays on screen
        self.tiles.clear(); self.thumbs.clear(); self.prefetch.clear(); self.small.clear();
        self.panel_bg = None; self.hero = None; self.playing_px = None; self.art_req = (u64::MAX, 0); self.win_title = u64::MAX; self.card_art = None; self.lyrics = None; self.drawn = None;
        self.open = None; self.art_sel = None; self.art_alb = None; self.folder = 0; self.selected.clear(); self.anchor = None;
        for i in 0..4 { self.pos[i] = 0; self.target[i] = 0; }
        self.pl_reset();
        self.apply_query();
        // covers nothing uses any more (and half-written ones); not when the old library stayed (the new covers are
        // the ones it doesn't use)
        let used = self.lib.cover_ids();
        if swapped.is_err() {} else if let Ok(rd) = std::fs::read_dir(dir.join("covers")) {
            for e in rd.flatten() {
                let p = e.path();
                let keep = p.extension().map(|x| x == "jpg").unwrap_or(false) && p.file_stem().and_then(|s| s.to_str()).and_then(|s| s.parse::<u64>().ok()).map(|n| used.contains(&n)).unwrap_or(false);
                if !keep { let _ = std::fs::remove_file(p); }
            }
        }
        if self.scan_msg.is_empty() { self.scan_msg = "Library updated.".into(); }
        // asked for again while it ran: once more (what was opened meanwhile plays after that one)
        if std::mem::take(&mut self.scan_again) { self.start_scan(); }
        self.save_session();
        let _ = self.render();
        let _ = InvalidateRect(self.hwnd, None, false);
        self.render_settings();
    }
}

/// A folder (folders = true) or a picture, from the standard Windows dialog.
/// A picture file (the tag editor's cover), under its own title.
pub unsafe fn pick_picture(owner: HWND, title: PCWSTR) -> Option<String> { pick_titled(owner, false, Some(title)) }
pub unsafe fn pick_path(owner: HWND, folder: bool) -> Option<String> { pick_titled(owner, folder, None) }
/// Opens what a click or key in the settings window asked for (a dialog runs its own message loop: the app is
/// released while it's open).
unsafe fn run_act(hwnd: HWND, act: Option<SetAct>) {
    match act {
        Some(SetAct::PickFolder) => { if let Some(p) = pick_path(hwnd, true) { with_app(|a| { a.add_folder(p); a.save_session(); a.render_settings(); }); } }
        Some(SetAct::PickPicture) => {
            let p = pick_path(hwnd, false);
            with_app(|a| {
                match p { Some(p) => { a.prefs.bg_path = p; a.prefs.bg = 2; a.bg_img = None; } None => { if a.prefs.bg_path.is_empty() { a.prefs.bg = 0; } } }
                a.save_session(); a.render_settings(); let _ = a.render(); let _ = InvalidateRect(a.hwnd, None, false);
            });
        }
        _ => {}
    }
}
unsafe fn pick_titled(owner: HWND, folder: bool, title: Option<PCWSTR>) -> Option<String> {
    let d: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
    let mut o = d.GetOptions().ok()?;
    o |= FOS_FORCEFILESYSTEM;
    if folder { o |= FOS_PICKFOLDERS; } else {
        let f = [COMDLG_FILTERSPEC { pszName: w!("Pictures"), pszSpec: w!("*.jpg;*.jpeg;*.png;*.bmp;*.gif;*.tif;*.tiff;*.webp") }];
        let _ = d.SetFileTypes(&f);
    }
    d.SetOptions(o).ok()?;
    let _ = d.SetTitle(title.unwrap_or(if folder { w!("Add a music folder") } else { w!("Choose a background picture") }));
    d.Show(owner).ok()?;
    let item = d.GetResult().ok()?;
    let p = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
    let s = p.to_string().ok();
    CoTaskMemFree(Some(p.0 as _));
    s
}

extern "system" fn settings_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        let xy = |lp: LPARAM| ((lp.0 & 0xffff) as i16 as f32, ((lp.0 >> 16) & 0xffff) as i16 as f32);
        match msg {
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                with_app(|a| { if let Some(sw) = &a.setwin { let r = ps.rcPaint; let _ = BitBlt(hdc, r.left, r.top, r.right - r.left, r.bottom - r.top, sw.canvas.dc, r.left, r.top, SRCCOPY); } });
                let _ = EndPaint(hwnd, &ps);
                return LRESULT(0);
            }
            WM_ERASEBKGND => return LRESULT(1),
            WM_SIZE => {
                let (pw, ph) = ((lp.0 & 0xffff) as u32, ((lp.0 >> 16) & 0xffff) as u32);
                if wp.0 as u32 != SIZE_MINIMIZED && pw > 0 && ph > 0 {
                    with_app(|a| {
                        if let Some(sw) = &mut a.setwin { if sw.canvas.target.Resize(pw, ph).is_ok() { sw.canvas.bind(); } }
                        a.render_settings();
                    });
                }
                return LRESULT(0);
            }
            WM_GETMINMAXINFO => {
                let mm = &mut *(lp.0 as *mut MINMAXINFO);
                let s = GetDpiForWindow(hwnd) as f32 / 96.0;
                mm.ptMinTrackSize = POINT { x: (460.0 * s) as i32, y: (400.0 * s) as i32 };
                return LRESULT(0);
            }
            WM_DPICHANGED => {
                let r = &*(lp.0 as *const RECT);
                with_app(|a| { if let Some(sw) = &mut a.setwin { sw.s = ((wp.0 & 0xffff) as f32) / 96.0; let _ = sw.canvas.target.SetPixelsPerDip(sw.s); } });
                let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
                return LRESULT(0);
            }
            WM_LBUTTONUP => {
                let (x, y) = xy(lp);
                let act = with_app(|a| { let s = a.setwin.as_ref().map(|w| w.s).unwrap_or(1.0); a.settings_click(x / s, y / s) }).flatten();
                run_act(hwnd, act);
                return LRESULT(0);
            }
            WM_MOUSEMOVE => {
                // an open dropdown lights the row under the pointer
                let (x, y) = xy(lp);
                with_app(|a| {
                    let s = a.setwin.as_ref().map(|w| w.s).unwrap_or(1.0);
                    let Some(d) = a.drop.as_ref().filter(|d| d.settings) else { return };
                    let hot = a.drop_item_at(x / s, y / s);
                    if hot != d.hot { if let Some(d) = &mut a.drop { d.hot = hot; } a.render_settings(); }
                });
                return LRESULT(0);
            }
            // the window losing the focus closes its open dropdown (going on to DefWindowProc)
            WM_ACTIVATE if wp.0 & 0xffff == 0 => {
                with_app(|a| { if a.drop.as_ref().is_some_and(|d| d.settings) { a.drop = None; a.render_settings(); } });
            }
            WM_MOUSEWHEEL => {
                let delta = ((wp.0 >> 16) & 0xffff) as i16 as f32;
                with_app(|a| {
                    if a.drop.as_ref().is_some_and(|d| d.settings) { a.drop = None; } // the list doesn't scroll along
                    let h = a.setwin.as_ref().map(|w| w.canvas.h as f32 / w.s).unwrap_or(0.0);
                    if let Some(sw) = &mut a.setwin { sw.scroll = (sw.scroll - delta / 120.0 * 60.0).clamp(0.0, (sw.content_h - h).max(0.0)); }
                    a.render_settings();
                });
                return LRESULT(0);
            }
            WM_KEYDOWN => {
                // an open dropdown takes the keys it uses (any other closes it); else Esc closes the window
                let vk = wp.0 as u16;
                let r = with_app(|a| {
                    if !a.drop.as_ref().is_some_and(|d| d.settings) { return None; }
                    let act = a.drop_key(vk);
                    if act.is_none() { a.drop = None; }
                    a.render_settings();
                    if a.drop.is_none() { let _ = a.render(); let _ = InvalidateRect(a.hwnd, None, false); }
                    Some(act.flatten())
                }).flatten();
                match r {
                    Some(act) => { run_act(hwnd, act); return LRESULT(0); }
                    None if vk == VK_ESCAPE.0 => { let _ = DestroyWindow(hwnd); return LRESULT(0); }
                    None => {}
                }
            }
            WM_DESTROY => {
                with_app(|a| { a.setwin = None; let _ = a.render(); let _ = InvalidateRect(a.hwnd, None, false); });
                return LRESULT(0);
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wp, lp)
    }
}
