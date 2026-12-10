//! Dragging music out of the window as files: a track row (or the chosen rows), or an album's cover, dropped on
//! Explorer, a chat (Discord), a mail — anywhere files can be dropped. The shell builds the drag data from the paths
//! (the same data Explorer gives when its own files are dragged); the picture that follows the pointer is Grovr's
//! own, the way the players of the mid-2000s did it: the cover (a fanned stack for several albums), a count, the
//! names — translucent, with a soft shadow — and Windows' "Copy to …" line under it.
//! The window is an OLE drop target that hands the drag to the shell's drop-target helper, so that picture shows over
//! Grovr's own window too (the old WM_DROPFILES way showed it only once the pointer left); files dropped from
//! elsewhere open as before.
use crate::*;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use windows::Win32::System::Ole::{IDropTarget, IDropTarget_Impl, RegisterDragDrop, RevokeDragDrop, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_NONE};
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::Shell::IDropTargetHelper;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::UI::Shell::{CLSID_DragDropHelper, IDragSourceHelper2, DSH_ALLOWDROPDESCRIPTIONTEXT, SHDRAGIMAGE};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{BHID_DataObject, ILCreateFromPathW, ILFree, IShellItemArray, SHCreateShellItemArrayFromIDLists, SHDoDragDrop, SHOpenFolderAndSelectItems};

/// A drag of ours is under way (the window ignores its own files being dropped back on it).
static DRAGGING: AtomicBool = AtomicBool::new(false);
pub fn active() -> bool { DRAGGING.load(Relaxed) }

/// What a press could start dragging, and where the press was (DIPs).
#[derive(Clone, Copy)]
pub(crate) enum What { Track(u64), Album(u64) }
#[derive(Clone, Copy)]
pub(crate) struct Pending { x: f32, y: f32, what: What }

/// The shell's drag data for these files.
unsafe fn data(paths: &[PathBuf]) -> Option<IDataObject> {
    let ids: Vec<*const ITEMIDLIST> = paths.iter().map(|p| ILCreateFromPathW(&HSTRING::from(p.as_os_str())) as *const ITEMIDLIST).filter(|p| !p.is_null()).collect();
    if ids.is_empty() { return None; }
    let d = SHCreateShellItemArrayFromIDLists(&ids).ok().and_then(|a: IShellItemArray| a.BindToHandler::<_, IDataObject>(None, &BHID_DataObject).ok());
    for p in ids { ILFree(Some(p)); }
    d
}

/// "Show in folder": opens the file's folder in Explorer with the file selected (a folder Explorer already shows is
/// reused). A file that is gone opens the nearest folder of its path that still exists. The shell is asked directly,
/// not through `explorer /select,<path>`, which the argument quoting of a path with a space breaks (Explorer then
/// opens Documents). Off the window's thread: Explorer can take a moment.
pub fn reveal(path: &std::path::Path) {
    let s = path.to_string_lossy().replace('/', "\\");
    let mut p = PathBuf::from(s.strip_prefix(r"\\?\UNC\").map(|r| format!(r"\\{r}")).or_else(|| s.strip_prefix(r"\\?\").map(str::to_string)).unwrap_or(s));
    while !p.exists() { match p.parent() { Some(q) if !q.as_os_str().is_empty() => p = q.to_path_buf(), _ => return } }
    std::thread::spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let id = ILCreateFromPathW(&HSTRING::from(p.as_os_str()));
        if !id.is_null() { let _ = SHOpenFolderAndSelectItems(id, None, 0); ILFree(Some(id)); }
        CoUninitialize();
    });
}

/// The drag's picture: a premultiplied 32-bit bitmap (the shell takes it over) and where the pointer sits in it.
pub(crate) struct Image { pub bmp: HBITMAP, pub w: i32, pub h: i32, pub x: i32, pub y: i32 }

/// Drags the files until they're dropped (or the drag is called off); runs the system's drag loop, so outside
/// with_app. With a picture, the shell shows it instead of the files' icons.
pub unsafe fn files(hwnd: HWND, paths: &[PathBuf], img: Option<Image>, share: Option<(Vec<crate::share::Item>, Vec<String>)>) {
    let Some(mut d) = data(paths) else { return };
    // apps on the sharing list get small copies (converting from now on); everywhere else the originals
    if let Some((items, apps)) = share { d = crate::share::Data::new(d, crate::share::Job::start(items), apps, |p| unsafe { data(p) }); }
    if let Some(im) = img {
        let set = CoCreateInstance::<_, IDragSourceHelper2>(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER).and_then(|h| {
            let _ = h.SetFlags(DSH_ALLOWDROPDESCRIPTIONTEXT.0 as u32); // "Copy to Desktop" under it, where the target says so
            let sdi = SHDRAGIMAGE { sizeDragImage: SIZE { cx: im.w, cy: im.h }, ptOffset: POINT { x: im.x, y: im.y }, hbmpDragImage: im.bmp, crColorKey: COLORREF(0xffff_ffff) };
            h.InitializeFromBitmap(&sdi, &d)
        });
        if set.is_err() { let _ = DeleteObject(im.bmp); } // taken over only when accepted
    }
    DRAGGING.store(true, Relaxed);
    let _ = SHDoDragDrop(hwnd, &d, None, DROPEFFECT_COPY | DROPEFFECT_LINK);
    DRAGGING.store(false, Relaxed);
}

fn hdrop_format() -> windows::Win32::System::Com::FORMATETC {
    use windows::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL};
    FORMATETC { cfFormat: 15 /* CF_HDROP */, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 }
}
/// The files a drag carries (None: it carries no files).
unsafe fn dropped_files(d: &IDataObject) -> Option<Vec<PathBuf>> {
    use windows::Win32::System::Ole::ReleaseStgMedium;
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
    let mut m = d.GetData(&hdrop_format()).ok()?;
    let h = HDROP(m.u.hGlobal.0);
    let n = DragQueryFileW(h, u32::MAX, None);
    let v = (0..n).map(|i| { let mut b = vec![0u16; DragQueryFileW(h, i, None) as usize + 1]; DragQueryFileW(h, i, Some(&mut b)); PathBuf::from(String::from_utf16_lossy(&b[..b.len() - 1])) }).collect();
    ReleaseStgMedium(&mut m);
    Some(v)
}

/// Testing (RT_DRAGTEST=<file>;<file>..): the file list the drag data carries, as a drop target would read it. With
/// RT_SHAREAPP=<program>, as that program reads it when it's on the sharing list (discord.exe is).
pub unsafe fn test(paths: &[PathBuf]) -> Vec<String> {
    let Some(mut d) = data(paths) else { return Vec::new() };
    if std::env::var("RT_SHAREAPP").is_ok() {
        let items = paths.iter().map(|p| crate::share::Item { src: p.clone(), file: p.clone(), title: p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(), artist: "Test".into(), album: String::new(), cover: None, secs: 0.0 }).collect();
        d = crate::share::Data::new(d, crate::share::Job::start(items), vec!["discord.exe".into()], |p| unsafe { data(p) });
    }
    match dropped_files(&d) { Some(v) => v.iter().map(|p| p.to_string_lossy().into_owned()).collect(), None => vec!["(no CF_HDROP)".into()] }
}

/// Posted to the window when files were dropped on it from elsewhere (they wait in DROPPED).
pub const WM_DROPPED: u32 = 0x8000 + 12;
thread_local! { static DROPPED: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) }; }
/// What was dropped, taken (the window opens it).
pub fn take_dropped() -> Vec<PathBuf> { DROPPED.with(|d| std::mem::take(&mut *d.borrow_mut())) }

/// The window as a drop target: the shell's helper draws a drag's picture over it (ours, or Explorer's for its own
/// files); files from elsewhere are taken, our own drag dropped back on the window is ignored.
#[windows::core::implement(IDropTarget)]
struct Target { hwnd: HWND, helper: Option<IDropTargetHelper>, effect: std::cell::Cell<DROPEFFECT> }

impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(&self, d: Option<&IDataObject>, _: MODIFIERKEYS_FLAGS, pt: &POINTL, eff: *mut DROPEFFECT) -> windows::core::Result<()> {
        let files = active() || d.is_some_and(|d| unsafe { d.QueryGetData(&hdrop_format()) }.is_ok());
        let e = if files { DROPEFFECT_COPY } else { DROPEFFECT_NONE };
        self.effect.set(e);
        unsafe {
            if !eff.is_null() { *eff = e; }
            if let (Some(h), Some(d)) = (&self.helper, d) { let _ = h.DragEnter(self.hwnd, d, &POINT { x: pt.x, y: pt.y }, e); }
        }
        Ok(())
    }
    fn DragOver(&self, _: MODIFIERKEYS_FLAGS, pt: &POINTL, eff: *mut DROPEFFECT) -> windows::core::Result<()> {
        let e = self.effect.get();
        unsafe {
            if !eff.is_null() { *eff = e; }
            if let Some(h) = &self.helper { let _ = h.DragOver(&POINT { x: pt.x, y: pt.y }, e); }
        }
        Ok(())
    }
    fn DragLeave(&self) -> windows::core::Result<()> {
        if let Some(h) = &self.helper { unsafe { let _ = h.DragLeave(); } }
        Ok(())
    }
    fn Drop(&self, d: Option<&IDataObject>, _: MODIFIERKEYS_FLAGS, pt: &POINTL, eff: *mut DROPEFFECT) -> windows::core::Result<()> {
        let e = self.effect.get();
        unsafe {
            if let (Some(h), Some(d)) = (&self.helper, d) { let _ = h.Drop(d, &POINT { x: pt.x, y: pt.y }, e); }
            if !eff.is_null() { *eff = e; }
            // our own files dropped back: nothing; files from elsewhere open once the drag is over (posted)
            if !active() {
                if let Some(paths) = d.and_then(|d| dropped_files(d)).filter(|p| !p.is_empty()) {
                    DROPPED.with(|q| q.borrow_mut().extend(paths));
                    let _ = PostMessageW(self.hwnd, WM_DROPPED, WPARAM(0), LPARAM(0));
                }
            }
        }
        Ok(())
    }
}

/// Makes the window a drop target (the old file drop when that's refused).
pub unsafe fn register(hwnd: HWND) {
    let helper = CoCreateInstance::<_, IDropTargetHelper>(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER).ok();
    let t: IDropTarget = Target { hwnd, helper, effect: std::cell::Cell::new(DROPEFFECT_NONE) }.into();
    if RegisterDragDrop(hwnd, &t).is_err() { windows::Win32::UI::Shell::DragAcceptFiles(hwnd, true); return; }
    // testing: RT_DROPTEST=<file>;<file>.. is dropped on the window as if from Explorer
    if let Ok(v) = std::env::var("RT_DROPTEST") {
        let paths: Vec<PathBuf> = v.split(';').map(PathBuf::from).collect();
        if let Some(d) = data(&paths) {
            let (mut e, pt) = (DROPEFFECT_COPY, POINTL { x: 400, y: 300 });
            let r1 = t.DragEnter(&d, MODIFIERKEYS_FLAGS(0), pt, &mut e);
            let r2 = t.Drop(&d, MODIFIERKEYS_FLAGS(0), pt, &mut e);
            eprintln!("droptest: enter {:?} drop {:?} effect {}", r1.is_ok(), r2.is_ok(), e.0);
        }
    }
}
pub unsafe fn unregister(hwnd: HWND) { let _ = RevokeDragDrop(hwnd); }

impl App {
    /// A press on something that can be dragged out: remembered until the pointer has moved far enough.
    pub(crate) fn drag_press(&mut self, x: f32, y: f32, c: Option<Click>) {
        self.out_drag = match c {
            Some(Click::Track(t, ..)) => Some(Pending { x, y, what: What::Track(t) }),
            Some(Click::Tile(a, _)) => Some(Pending { x, y, what: What::Album(a) }),
            _ => None,
        };
    }

    /// The pointer moved: the files to drag when a drag out should start now. Inside the window it starts once the
    /// pointer has moved the system's drag distance; a playlist row drag (reordering) turns into one only when the
    /// pointer leaves the window.
    pub(crate) fn drag_out(&mut self, x: f32, y: f32) -> Option<(Vec<PathBuf>, Option<Image>, Option<(Vec<crate::share::Item>, Vec<String>)>)> {
        let p = self.out_drag?;
        // only while the real button is held (a posted mouse message never starts a system drag)
        if unsafe { GetKeyState(VK_LBUTTON.0 as i32) } >= 0 { self.out_drag = None; return None; }
        let far = unsafe { GetSystemMetrics(SM_CXDRAG).max(4) } as f32 / self.s;
        let go = match self.drag {
            None => (x - p.x).hypot(y - p.y) > far,
            Some(Drag::Rows) => x < 0.0 || y < 0.0 || x > self.w || y > self.h,
            Some(_) => { self.out_drag = None; false }
        };
        if !go { return None; }
        self.out_drag = None;
        if matches!(self.drag, Some(Drag::Rows)) { self.drag = None; self.pl_drag_cancel(); }
        let tracks = match p.what {
            // a chosen row drags all the chosen rows (in the library's order)
            What::Track(t) if self.selected.len() > 1 && self.selected.contains(&t) => { let mut v: Vec<u64> = self.selected.iter().copied().collect(); v.sort_unstable(); v }
            What::Track(t) => vec![t],
            // a chosen cover drags all the chosen albums
            What::Album(a) if self.sel_albums.len() > 1 && self.sel_albums.contains_key(&a) => self.chosen_albums().into_iter().flat_map(|x| self.lib.album_tracks(x)).collect(),
            What::Album(a) => self.lib.album_tracks(a),
        };
        // (songs of one game-music file are that file, once)
        let mut paths: Vec<PathBuf> = tracks.iter().map(|&t| crate::dec::split_sub(&self.lib.path(t)).0).filter(|p| p.exists()).collect();
        paths.dedup();
        if paths.is_empty() { return None; }
        let img = unsafe { self.drag_image(&tracks) };
        // for the apps songs go to as small copies: each song with its tags and cover
        let apps: Vec<String> = self.prefs.share.iter().filter(|a| a.on).map(|a| a.exe.clone()).collect();
        let share = (!apps.is_empty()).then(|| {
            let items = tracks.iter().filter_map(|&t| {
                let src = self.lib.path(t);
                let file = crate::dec::split_sub(&src).0;
                if !file.exists() { return None; }
                let tr = self.lib.track(t);
                let al = self.lib.album(tr.album);
                Some(crate::share::Item { src, file, title: tr.title.clone(), artist: tr.artist.clone(), album: al.title.clone(), cover: al.cover.map(|c| self.lib.cover_path(c)), secs: tr.secs })
            }).collect();
            (items, apps)
        });
        Some((paths, img, share))
    }

    /// The drag's picture for these tracks: the covers fanned as a stack with a count (the user's pick; RT_DRAGSTYLE=a
    /// shows the plain cover with a count, c a card with the cover and the names, as they were compared).
    pub(crate) unsafe fn drag_image(&mut self, tracks: &[u64]) -> Option<Image> {
        let n = tracks.len();
        if n == 0 { return None; }
        let style = match std::env::var("RT_DRAGSTYLE").as_deref() { Ok("a") => 0, Ok("c") => 2, _ => 1 };
        let mut albums: Vec<u64> = Vec::new();
        for &t in tracks { let a = self.lib.track(t).album; if !albums.contains(&a) { albums.push(a); } }
        let s = self.s;
        let (cw, ch) = match style { 0 => (150.0, 150.0), 1 => (176.0, 168.0), _ => (300.0, 104.0) };
        let (pw, ph) = ((cw * s).round() as u32, (ch * s).round() as u32);
        let mut canvas = self.new_canvas(pw, ph, s)?;
        let mut mask = ts::Pixmap::new(pw, ph)?;
        // its frame buffer stands in for the window's while it draws (as the taskbar card's does)
        std::mem::swap(&mut self.canvas, &mut canvas);
        let (w0, h0, s0) = (self.w, self.h, self.s);
        let hits0 = std::mem::take(&mut self.hits);
        let (strip0, clip0, paging0) = (self.strip.take(), self.text_clip.take(), self.paging);
        self.paging = false;
        (self.w, self.h) = (cw, ch);
        self.rect(0.0, 0.0, cw, ch, 0x000000); // what the mask leaves out; the shadow's colour
        let mut texts: Vec<Text> = Vec::new();
        // the names: one track; a whole album; else how many, from what
        let tr0 = self.lib.track(tracks[0]);
        let al0 = self.lib.album(tr0.album);
        let whole = albums.len() == 1 && n as u64 == al0.n_tracks && n > 1;
        let secs: f32 = tracks.iter().map(|&t| self.lib.track(t).secs).sum();
        let (l1, l2) = if n == 1 { (tr0.title.clone(), tr0.artist.clone()) } else if whole { (al0.title.clone(), al0.artist.clone()) }
            else if albums.len() == 1 { (format!("{n} tracks"), al0.title.clone()) } else { (format!("{n} tracks"), format!("from {} albums", albums.len())) };
        // the count once: the first line has it unless that's a whole album's title
        let l3 = if n == 1 { fmt_time(secs) } else if whole { format!("{} tracks \u{00b7} {}", n, fmt_long(secs)) } else { fmt_long(secs) };
        let front = |me: &mut Self, mask: &mut ts::Pixmap, al: u64, cx: f32, cy: f32, size: f32, rot: f32, dim: f32, shadow: bool| me.drag_cover(mask, al, cx, cy, size, rot, dim, shadow);
        let badge_at = |me: &mut Self, mask: &mut ts::Pixmap, texts: &mut Vec<Text>, rx: f32, ty: f32| {
            if n < 2 { return; }
            let t = w16(&thousands(n));
            let tw = me.text_w(&t, F_SEMI);
            let (bw, bh) = ((tw + 14.0).max(24.0), 24.0);
            let (l, top) = (rx - bw / 2.0 - 4.0, ty - bh / 2.0 + 4.0);
            me.rrect(l, top, l + bw, top + bh, bh / 2.0, 0xececec, 255);
            mask_rrect(mask, l, top, l + bw, top + bh, bh / 2.0, 1.0, me.s, ts::Transform::identity());
            texts.push(Text { s: t, font: F_SEMI, r: (l, top, l + bw, top + bh), color: 0x141414, right: false, spacing: false }.centered(tw));
        };
        match style {
            0 => {
                let (size, cx, cy) = (112.0, cw / 2.0, ch / 2.0 + 4.0);
                front(self, &mut mask, albums[0], cx, cy, size, 0.0, 1.0, true);
                badge_at(self, &mut mask, &mut texts, cx + size / 2.0, cy - size / 2.0);
            }
            1 => {
                let (size, cx, cy) = (108.0, cw / 2.0 - 2.0, ch / 2.0 + 8.0);
                // the pile behind: the next albums' covers, else the same one, darker
                if n > 1 {
                    let back = |k: usize| albums.get(k).copied().unwrap_or(albums[0]);
                    front(self, &mut mask, back(2), cx - 10.0, cy - 6.0, size, -9.0, 0.55, true);
                    front(self, &mut mask, back(1), cx + 9.0, cy - 4.0, size, 6.0, 0.75, true);
                }
                front(self, &mut mask, albums[0], cx, cy, size, 0.0, 1.0, true);
                badge_at(self, &mut mask, &mut texts, cx + size / 2.0 + 6.0, cy - size / 2.0 - 4.0);
            }
            _ => {
                let (l, t, r, b) = (12.0, 12.0, cw - 12.0, ch - 12.0);
                for k in (1..=4).rev() { let e = k as f32 * 2.5; mask_rrect(&mut mask, l - e * 0.5, t - e * 0.2 + 3.0, r + e * 0.5, b + e + 2.0, 10.0 + e, 0.07, s, ts::Transform::identity()); }
                self.rrect(l, t, r, b, 10.0, 0x1f1f1f, 255);
                mask_rrect(&mut mask, l, t, r, b, 10.0, 1.0, s, ts::Transform::identity());
                let size = b - t - 16.0;
                front(self, &mut mask, albums[0], l + 8.0 + size / 2.0, (t + b) / 2.0, size, 0.0, 1.0, false);
                let tx = l + 8.0 + size + 14.0;
                texts.push(Text { s: w16(&l1), font: F_BAR_TITLE, r: (tx, t + 10.0, r - 12.0, t + 30.0), color: T1, right: false, spacing: false });
                texts.push(Text { s: w16(&l2), font: F_SMALL, r: (tx, t + 30.0, r - 12.0, t + 48.0), color: T2, right: false, spacing: false });
                texts.push(Text { s: w16(&l3), font: F_SMALL, r: (tx, t + 48.0, r - 12.0, t + 66.0), color: T3, right: false, spacing: false });
            }
        }
        self.flush(&mut texts);
        // premultiplied: the drawing's colour times the mask's cover, all a little see-through
        const OPACITY: f32 = 0.9;
        let px = self.px();
        let (w, h) = (pw as usize, ph as usize);
        let mut out = vec![0u8; w * h * 4];
        for (i, (d, sp)) in out.chunks_exact_mut(4).zip(px.chunks_exact(4)).enumerate() {
            let a = mask.data()[i * 4 + 3] as f32 / 255.0 * OPACITY;
            d[0] = (sp[0] as f32 * a).round() as u8; d[1] = (sp[1] as f32 * a).round() as u8; d[2] = (sp[2] as f32 * a).round() as u8; d[3] = (a * 255.0).round() as u8;
        }
        std::mem::swap(&mut self.canvas, &mut canvas);
        (self.w, self.h, self.s) = (w0, h0, s0);
        self.hits = hits0;
        (self.strip, self.text_clip, self.paging) = (strip0, clip0, paging0);
        if let Ok(p) = std::env::var("RT_DRAGIMG") { let mut f = (pw.to_le_bytes(), ph.to_le_bytes()).0.to_vec(); f.extend(ph.to_le_bytes()); f.extend(&out); let _ = std::fs::write(&p, f); } // testing
        let bmp = premul_dib(&out, pw, ph)?;
        // the pointer on the cover's middle (the card's cover in style c)
        let (x, y) = if style == 2 { (((12.0 + 8.0 + 36.0) * s) as i32, (ph / 2) as i32) } else { ((pw / 2) as i32, (ph / 2) as i32) };
        Some(Image { bmp, w: pw as i32, h: ph as i32, x, y })
    }

    /// One cover in the drag's picture: rounded, turned `rot` degrees about its centre, darkened to `dim`, with a soft
    /// shadow under it (in the mask: the canvas is black there).
    unsafe fn drag_cover(&mut self, mask: &mut ts::Pixmap, al: u64, cx: f32, cy: f32, size: f32, rot: f32, dim: f32, shadow: bool) {
        let s = self.s;
        let px = (size * s).round() as u32;
        let turn = ts::Transform::from_rotate_at(rot, cx * s, cy * s);
        let (l, t) = ((cx - size / 2.0) * s, (cy - size / 2.0) * s);
        if shadow { for k in (1..=5).rev() { let e = k as f32 * 2.4; mask_rrect(mask, cx - size / 2.0 - e * 0.5, cy - size / 2.0 - e * 0.2 + 4.0, cx + size / 2.0 + e * 0.5, cy + size / 2.0 + e + 3.0, 6.0 + e, 0.075, s, turn); } }
        let img = self.lib.album(al).cover.and_then(|c| std::fs::read(self.lib.cover_path(c)).ok()).and_then(|b| decode_fill(&self.wic, &b, px, px, 0.5));
        let Some(path) = rounded_px(l, t, px as f32, 6.0 * s) else { return };
        let mut pm = self.pm();
        match &img {
            Some(img) => {
                let mut pnt = ts::Paint::default();
                pnt.shader = ts::Pattern::new(img.as_ref(), ts::SpreadMode::Pad, ts::FilterQuality::Bilinear, dim, ts::Transform::from_translate(l, t));
                pnt.anti_alias = true;
                pm.fill_path(&path, &pnt, ts::FillRule::Winding, turn, None);
            }
            None => {
                pm.fill_path(&path, &paint(crate::side::mix(0x262626, 0x000000, 1.0 - dim), true), ts::FillRule::Winding, turn, None);
                if rot == 0.0 { draw_icon(&mut pm, &self.ic.disc, cx - size * 0.22, cy - size * 0.22, size * 0.44, 0x555555, s); }
            }
        }
        mask.fill_path(&path, &paint(0xffffff, true), ts::FillRule::Winding, turn, None);
    }
}

/// A rounded rectangle in the mask (DIPs), at `a` cover, turned by `turn` (pixels).
fn mask_rrect(mask: &mut ts::Pixmap, l: f32, t: f32, r: f32, b: f32, rad: f32, a: f32, s: f32, turn: ts::Transform) {
    let (l, t, r, b, rad) = (l * s, t * s, r * s, b * s, rad * s);
    let rad = rad.min((r - l) / 2.0).min((b - t) / 2.0);
    let mut pb = ts::PathBuilder::new();
    pb.move_to(l + rad, t); pb.line_to(r - rad, t); pb.quad_to(r, t, r, t + rad); pb.line_to(r, b - rad); pb.quad_to(r, b, r - rad, b);
    pb.line_to(l + rad, b); pb.quad_to(l, b, l, b - rad); pb.line_to(l, t + rad); pb.quad_to(l, t, l + rad, t); pb.close();
    if let Some(p) = pb.finish() { mask.fill_path(&p, &painta(0xffffff, (a * 255.0).round() as u8), ts::FillRule::Winding, turn, None); }
}
/// A rounded square path in pixels.
fn rounded_px(l: f32, t: f32, side: f32, r: f32) -> Option<ts::Path> {
    let (x1, y1) = (l + side, t + side);
    let mut pb = ts::PathBuilder::new();
    pb.move_to(l + r, t); pb.line_to(x1 - r, t); pb.quad_to(x1, t, x1, t + r); pb.line_to(x1, y1 - r); pb.quad_to(x1, y1, x1 - r, y1);
    pb.line_to(l + r, y1); pb.quad_to(l, y1, l, y1 - r); pb.line_to(l, t + r); pb.quad_to(l, t, l + r, t); pb.close();
    pb.finish()
}
/// A top-down 32-bit DIB of premultiplied BGRA pixels.
unsafe fn premul_dib(px: &[u8], w: u32, h: u32) -> Option<HBITMAP> {
    let bi = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: w as i32, biHeight: -(h as i32), biPlanes: 1, biBitCount: 32, biCompression: BI_RGB.0, ..Default::default() }, ..Default::default() };
    let mut bits: *mut c_void = std::ptr::null_mut();
    let bmp = CreateDIBSection(HDC::default(), &bi, DIB_RGB_COLORS, &mut bits, HANDLE::default(), 0).ok()?;
    if bits.is_null() { let _ = DeleteObject(bmp); return None; }
    std::slice::from_raw_parts_mut(bits as *mut u8, px.len()).copy_from_slice(px);
    Some(bmp)
}
