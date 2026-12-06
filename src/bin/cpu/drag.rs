//! Dragging music out of the window as files: a track row (or the chosen rows), or an album's cover, dropped on
//! Explorer, a chat (Discord), a mail — anywhere files can be dropped. The shell builds the drag data from the paths
//! (the same data Explorer gives when its own files are dragged).
use crate::*;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use windows::Win32::System::Ole::{DROPEFFECT_COPY, DROPEFFECT_LINK};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{BHID_DataObject, ILCreateFromPathW, ILFree, IShellItemArray, SHCreateShellItemArrayFromIDLists, SHDoDragDrop};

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

/// Drags the files until they're dropped (or the drag is called off); runs the system's drag loop, so outside
/// with_app.
pub unsafe fn files(hwnd: HWND, paths: &[PathBuf]) {
    let Some(d) = data(paths) else { return };
    DRAGGING.store(true, Relaxed);
    let _ = SHDoDragDrop(hwnd, &d, None, DROPEFFECT_COPY | DROPEFFECT_LINK);
    DRAGGING.store(false, Relaxed);
}

/// Testing (RT_DRAGTEST=<file>;<file>..): the file list the drag data carries, as a drop target would read it.
pub unsafe fn test(paths: &[PathBuf]) -> Vec<String> {
    use windows::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL};
    use windows::Win32::System::Ole::ReleaseStgMedium;
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
    let Some(d) = data(paths) else { return Vec::new() };
    let fe = FORMATETC { cfFormat: 15 /* CF_HDROP */, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 };
    let Ok(mut m) = d.GetData(&fe) else { return vec!["(no CF_HDROP)".into()] };
    let h = HDROP(m.u.hGlobal.0);
    let n = DragQueryFileW(h, u32::MAX, None);
    let v = (0..n).map(|i| { let mut b = vec![0u16; DragQueryFileW(h, i, None) as usize + 1]; DragQueryFileW(h, i, Some(&mut b)); String::from_utf16_lossy(&b[..b.len() - 1]) }).collect();
    ReleaseStgMedium(&mut m);
    v
}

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
    pub(crate) fn drag_out(&mut self, x: f32, y: f32) -> Option<Vec<PathBuf>> {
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
        let mut paths: Vec<PathBuf> = tracks.into_iter().map(|t| crate::dec::split_sub(&self.lib.path(t)).0).filter(|p| p.exists()).collect();
        paths.dedup();
        (!paths.is_empty()).then_some(paths)
    }
}
