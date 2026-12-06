//! Music from outside the window: files and folders opened with Grovr from Explorer (its command line), handed over
//! by a second launch while Grovr runs, or dropped onto the window.
use crate::*;
use std::path::{Path, PathBuf};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::UI::Shell::{DragFinish, DragQueryFileW, HDROP};

/// WM_COPYDATA's tag for paths handed over by a second launch ("GROV").
pub const COPY_ID: usize = 0x4752_4f56;
/// The window property that names which library a window shows (a second launch hands over only to the same one).
const PROP: PCWSTR = w!("GrovrLibrary");

fn lib_key(dir: &Path) -> isize { (dir.to_string_lossy().to_lowercase().bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3)) >> 2) as isize | 1 }

/// Marks the window as the one showing this library.
pub unsafe fn mark(hwnd: HWND, dir: &Path) { let _ = SetPropW(hwnd, PROP, HANDLE(lib_key(dir) as *mut c_void)); }

/// A Grovr window already showing this library gets the paths (or, with none, is just brought to the front).
/// Returns true when it did: this launch has nothing more to do.
pub unsafe fn hand_over(dir: &Path, paths: &[PathBuf]) -> bool {
    struct Find { key: isize, found: HWND }
    unsafe extern "system" fn each(hwnd: HWND, lp: LPARAM) -> BOOL {
        let f = &mut *(lp.0 as *mut Find);
        let mut class = [0u16; 16];
        let n = GetClassNameW(hwnd, &mut class) as usize;
        if String::from_utf16_lossy(&class[..n]) == "Grovr" && GetPropW(hwnd, PROP).0 as isize == f.key { f.found = hwnd; return FALSE; }
        TRUE
    }
    let mut f = Find { key: lib_key(dir), found: HWND::default() };
    let _ = EnumWindows(Some(each), LPARAM(&mut f as *mut Find as isize));
    if f.found.0.is_null() { return false; }
    let data: Vec<u16> = paths.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>().join("\n").encode_utf16().collect();
    let cds = COPYDATASTRUCT { dwData: COPY_ID, cbData: (data.len() * 2) as u32, lpData: data.as_ptr() as *mut c_void };
    // it may bring itself to the front (Windows lets only the app in front hand that on)
    let mut pid = 0u32;
    GetWindowThreadProcessId(f.found, Some(&mut pid));
    let _ = AllowSetForegroundWindow(pid);
    let mut r = 0usize;
    SendMessageTimeoutW(f.found, WM_COPYDATA, WPARAM(0), LPARAM(&cds as *const _ as isize), SMTO_ABORTIFHUNG, 5000, Some(&mut r as *mut usize)).0 != 0
}

/// The paths a second launch handed over (None: not ours).
pub unsafe fn received(lp: LPARAM) -> Option<Vec<PathBuf>> {
    let cds = &*(lp.0 as *const COPYDATASTRUCT);
    if cds.dwData != COPY_ID { return None; }
    let s = String::from_utf16_lossy(std::slice::from_raw_parts(cds.lpData as *const u16, cds.cbData as usize / 2));
    Some(s.split('\n').filter(|x| !x.is_empty()).map(PathBuf::from).collect())
}

/// The files dropped on the window.
pub unsafe fn dropped(wp: WPARAM) -> Vec<PathBuf> {
    let h = HDROP(wp.0 as *mut c_void);
    let n = DragQueryFileW(h, u32::MAX, None);
    let v = (0..n).filter_map(|i| {
        let len = DragQueryFileW(h, i, None) as usize;
        let mut buf = vec![0u16; len + 1];
        (DragQueryFileW(h, i, Some(&mut buf)) > 0).then(|| PathBuf::from(String::from_utf16_lossy(&buf[..len])))
    }).collect();
    DragFinish(h);
    v
}

/// The audio files among paths, folders searched (each in name order).
fn expand(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for p in paths {
        if p.is_dir() { crate::scan::audio_under(p, &mut out); } else if crate::scan::is_audio(p) { out.push(p.clone()); }
    }
    out
}

impl App {
    /// Plays files and folders from outside: one file plays with the rest of its album after it, several play in
    /// the order given. Music the library doesn't have yet is added first (its folder, when it's outside the music
    /// folders) and plays once the rescan is done.
    pub(crate) fn open_paths(&mut self, paths: Vec<PathBuf>) {
        let files = expand(&paths);
        if files.is_empty() { return; }
        let ids: Vec<Option<u64>> = files.iter().map(|p| self.lib.track_by_path(p)).collect();
        let found: Vec<u64> = ids.iter().flatten().copied().collect();
        if found.len() < files.len() && self.pending_open.is_empty() {
            for p in &paths { self.add_folder_for(p); }
            self.pending_open = paths;
            self.save_session();
            self.start_scan();
            return;
        }
        if found.is_empty() { return; }
        if files.len() == 1 {
            let t = found[0];
            let ids = self.lib.album_tracks(self.lib.track(t).album);
            let i = ids.iter().position(|&x| x == t).unwrap_or(0);
            self.play_list(ids, i);
        } else {
            self.play_list(found, 0);
        }
    }

    /// Music outside every music folder: its folder becomes one (a dropped folder itself, else the file's folder).
    fn add_folder_for(&mut self, p: &Path) {
        let dir = if p.is_dir() { p.to_path_buf() } else { p.parent().map(Path::to_path_buf).unwrap_or_default() };
        let d = dir.to_string_lossy().to_lowercase();
        let inside = self.prefs.folders.iter().any(|f| { let f = f.to_lowercase(); d == f || d.starts_with(&format!("{}\\", f.trim_end_matches('\\'))) });
        if !inside && !d.is_empty() { self.prefs.folders.push(dir.to_string_lossy().into_owned()); }
    }

    /// After a rescan: plays what was opened while the library didn't have it yet.
    pub(crate) fn open_pending(&mut self) {
        let p = std::mem::take(&mut self.pending_open);
        if p.is_empty() { return; }
        // (pending_open is empty again now, so files still missing don't start another scan: the found ones play)
        self.pending_open = vec![PathBuf::new()];
        self.open_paths(p);
        self.pending_open.clear();
    }
}
