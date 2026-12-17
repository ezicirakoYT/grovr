//! Music from outside the window: files and folders opened with Grovr from Explorer (its command line), handed over
//! by a second launch while Grovr runs, or dropped onto the window.
use crate::*;
use std::path::{Path, PathBuf};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::UI::Shell::{DragFinish, DragQueryFileW, HDROP};
use windows::Win32::System::Threading::CreateMutexW;

/// WM_COPYDATA's tag for paths handed over by a second launch ("GROV").
pub const COPY_ID: usize = 0x4752_4f56;
/// The window property that names which library a window shows (a second launch hands over only to the same one).
const PROP: PCWSTR = w!("GrovrLibrary");

fn lib_key(dir: &Path) -> isize { (dir.to_string_lossy().to_lowercase().bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3)) >> 2) as isize | 1 }

/// Marks the window as the one showing this library.
pub unsafe fn mark(hwnd: HWND, dir: &Path) { let _ = SetPropW(hwnd, PROP, HANDLE(lib_key(dir) as *mut c_void)); }

/// How long after an open more launches join it (Explorer starts Grovr once per chosen file: they're one choice).
pub const GATHER_MS: u32 = 300;
pub const GATHER_TIMER: usize = 15;

/// What a launch was asked to do: play these, or (--queue) add them to the queue.
pub struct Launch { pub paths: Vec<PathBuf>, pub queue: bool }
pub fn launch() -> Launch {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let queue = args.iter().any(|a| a == "--queue");
    Launch { paths: args.into_iter().map(PathBuf::from).filter(|p| p.exists()).collect(), queue }
}

/// A Grovr window already showing this library gets the paths (or, with none, is just brought to the front). A
/// launch while the first one is still starting (Explorer starts one per chosen file) waits for its window. Returns
/// true when it handed over: this launch has nothing more to do.
pub unsafe fn hand_over(dir: &Path, l: &Launch) -> bool {
    struct Find { key: isize, found: HWND }
    unsafe extern "system" fn each(hwnd: HWND, lp: LPARAM) -> BOOL {
        let f = &mut *(lp.0 as *mut Find);
        let mut class = [0u16; 16];
        let n = GetClassNameW(hwnd, &mut class) as usize;
        if String::from_utf16_lossy(&class[..n]) == "Grovr" && GetPropW(hwnd, PROP).0 as isize == f.key { f.found = hwnd; return FALSE; }
        TRUE
    }
    let find = || { let mut f = Find { key: lib_key(dir), found: HWND::default() }; let _ = EnumWindows(Some(each), LPARAM(&mut f as *mut Find as isize)); f.found };
    // the first launch for this library holds this name while it runs (kept open until it ends)
    let name = HSTRING::from(format!("Local\\GrovrStarting{:x}", lib_key(dir)));
    let first = match CreateMutexW(None, false, &name) { Ok(h) => { let fresh = GetLastError() != ERROR_ALREADY_EXISTS; if !fresh { let _ = CloseHandle(h); } fresh } Err(_) => true };
    let mut found = find();
    if found.0.is_null() && !first {
        for _ in 0..100 { std::thread::sleep(std::time::Duration::from_millis(50)); found = find(); if !found.0.is_null() { break; } }
    }
    let f = Find { key: 0, found };
    if f.found.0.is_null() { return false; }
    let mut lines: Vec<String> = l.paths.iter().map(|p| p.to_string_lossy().into_owned()).collect();
    if l.queue { lines.insert(0, QUEUE_MARK.into()); }
    let data: Vec<u16> = lines.join("\n").encode_utf16().collect();
    let cds = COPYDATASTRUCT { dwData: COPY_ID, cbData: (data.len() * 2) as u32, lpData: data.as_ptr() as *mut c_void };
    // it may bring itself to the front (Windows lets only the app in front hand that on)
    let mut pid = 0u32;
    GetWindowThreadProcessId(f.found, Some(&mut pid));
    let _ = AllowSetForegroundWindow(pid);
    let mut r = 0usize;
    SendMessageTimeoutW(f.found, WM_COPYDATA, WPARAM(0), LPARAM(&cds as *const _ as isize), SMTO_ABORTIFHUNG, 5000, Some(&mut r as *mut usize)).0 != 0
}

/// The first line of a hand-over that queues instead of playing (no path starts with it).
const QUEUE_MARK: &str = "\u{1}queue";
/// What a second launch handed over (None: not ours).
pub unsafe fn received(lp: LPARAM) -> Option<Launch> {
    let cds = &*(lp.0 as *const COPYDATASTRUCT);
    if cds.dwData != COPY_ID { return None; }
    let s = String::from_utf16_lossy(std::slice::from_raw_parts(cds.lpData as *const u16, cds.cbData as usize / 2));
    let queue = s.starts_with(QUEUE_MARK);
    Some(Launch { paths: s.split('\n').filter(|x| !x.is_empty() && *x != QUEUE_MARK).map(PathBuf::from).collect(), queue })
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
    /// Paths from a launch. To queue: they join the queue. To play: the first launch's play at once; Explorer starts
    /// one launch per chosen file, so those that follow within a moment (GATHER_MS after the last) join them: the
    /// queue becomes all of them in order, around the song already playing (it isn't started again).
    pub(crate) fn gather(&mut self, l: Launch) {
        if l.paths.is_empty() { return; }
        if l.queue {
            let ids = self.ids_of(&expand(&l.paths));
            if !ids.is_empty() { self.enqueue(ids, false); }
            self.read_outside();
            return;
        }
        match &mut self.burst {
            Some((_, more)) => more.extend(l.paths),
            None => { self.open_paths(l.paths.clone()); self.burst = Some((l.paths, Vec::new())); }
        }
        unsafe { SetTimer(self.hwnd, GATHER_TIMER, GATHER_MS, None); }
    }
    /// The moment after an open is over: launches that came in it join the song playing.
    pub(crate) fn take_gathered(&mut self) {
        unsafe { let _ = KillTimer(self.hwnd, GATHER_TIMER); }
        let Some((mut all, more)) = self.burst.take() else { return };
        if more.is_empty() { return; }
        all.extend(more);
        all.sort_by_key(|p| p.to_string_lossy().to_lowercase());
        all.dedup();
        let mut ids = self.ids_of(&expand(&all));
        ids.sort_by_key(|&t| (library::is_outside(t), if library::is_outside(t) { 0 } else { t }));
        let cur = self.cur();
        match ids.iter().position(|&t| t == cur) {
            Some(i) if self.shuffle => { ids.remove(i); let mut v = vec![cur]; v.extend(self.spread(ids, Some(cur))); self.queue = Queue::List(v); self.qi = 0; }
            Some(i) => { self.queue = Queue::List(ids); self.qi = i as u64; }
            None => { self.play_list(ids, 0); self.read_outside(); return; }
        }
        self.send_next();
        self.read_outside();
    }
    /// The tracks of these files: the library's, else songs from outside (as file names: their tags come after).
    fn ids_of(&self, files: &[PathBuf]) -> Vec<u64> { files.iter().filter_map(|p| self.lib.track_by_path(p).or_else(|| self.lib.outside_track(p, false))).collect() }

    /// Plays files and folders from outside: one file plays with the rest of its album after it (a song the library
    /// doesn't have plays alone), several play in the order given (the library's in its order). Music the library
    /// doesn't have plays from memory: opening never adds folders to the library (Settings does that).
    pub(crate) fn open_paths(&mut self, paths: Vec<PathBuf>) {
        let ids = self.ids_of(&expand(&paths));
        match (paths.as_slice(), ids.as_slice()) {
            ([one], [t]) if one.is_file() && !library::is_outside(*t) => {
                let album = self.lib.album_tracks(self.lib.track(*t).album);
                let i = album.iter().position(|x| x == t).unwrap_or(0);
                self.play_list(album, i);
            }
            _ if !ids.is_empty() => {
                let mut ids = ids;
                if paths.len() > 1 { ids.sort_by_key(|&t| (library::is_outside(t), if library::is_outside(t) { 0 } else { t })); }
                self.play_list(ids, 0);
            }
            _ => {}
        }
        self.read_outside();
    }

    /// Reads the tags of the songs from outside still shown by their file names, on a thread of its own; the window
    /// fills them in as they come (WM_OUTSIDE).
    pub(crate) fn read_outside(&mut self) {
        let list = self.lib.outside_unread();
        if list.is_empty() { return; }
        let (done, hwnd) = (self.outside_done.clone(), self.hwnd.0 as isize);
        let _ = std::thread::Builder::new().name("outside tags".into()).spawn(move || {
            for (k, (id, p)) in list.iter().enumerate() {
                if let Some(t) = crate::scan::tags(p) { done.lock().unwrap().push((*id, t)); }
                if k % 50 == 49 || k + 1 == list.len() { unsafe { let _ = PostMessageW(HWND(hwnd as _), WM_OUTSIDE, WPARAM(0), LPARAM(0)); } }
            }
        });
    }
    /// Tags that came in: the rows show them.
    pub(crate) fn outside_arrived(&mut self) {
        let got = std::mem::take(&mut *self.outside_done.lock().unwrap());
        for (id, t) in got { self.lib.outside_fill(id, t); }
    }
}
/// Posted when a batch of outside songs' tags is read.
pub const WM_OUTSIDE: u32 = 0x8000 + 15;
