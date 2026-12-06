//! Watching the music folders: Windows tells a thread per folder about every file added, removed, renamed or
//! written under it (ReadDirectoryChangesW, the whole tree). Changes to music files, playlists or folders are posted
//! to the window, which rescans once things have been quiet for a few seconds (copying an album is hundreds of
//! changes: one scan after them, not hundreds).
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use windows::core::HSTRING;
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, WPARAM};
use windows::Win32::Storage::FileSystem::{CreateFileW, ReadDirectoryChangesW, FILE_FLAG_BACKUP_SEMANTICS, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_DIR_NAME,
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_NOTIFY_INFORMATION, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

/// Posted to the window when something under a music folder changed.
pub const WM_CHANGED: u32 = 0x8000 + 13;

/// The watchers started last: older ones stop at their next change (they can't be woken before it).
static GEN: AtomicU64 = AtomicU64::new(0);

/// Whether a changed path matters: music the library can play, a playlist, or a folder (no extension: a folder
/// moved in or out takes its music with it). Grovr's own library folder is left out.
fn matters(rel: &str, own: &Path, root: &Path) -> bool {
    let p = root.join(rel);
    if p.starts_with(own) { return false; }
    match p.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()) {
        None => true,
        Some(e) => e == "m3u" || e == "m3u8" || crate::scan::is_audio(&p),
    }
}

/// Watches these folders from now on (the ones watched before are let go).
pub fn start(hwnd: HWND, folders: &[PathBuf], own: &Path) {
    let gen = GEN.fetch_add(1, Relaxed) + 1;
    for root in folders {
        let (root, own, hwnd) = (root.clone(), own.to_path_buf(), hwnd.0 as isize);
        let _ = std::thread::Builder::new().name("watch".into()).stack_size(256 << 10).spawn(move || unsafe {
            let Ok(h) = CreateFileW(&HSTRING::from(root.as_os_str()), FILE_LIST_DIRECTORY.0, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, None, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS, None) else { return };
            let mut buf = vec![0u32; 16 << 10]; // 64 KB, DWORD-aligned as the call needs
            let filter = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME | FILE_NOTIFY_CHANGE_LAST_WRITE | FILE_NOTIFY_CHANGE_SIZE;
            loop {
                let mut got = 0u32;
                let ok = ReadDirectoryChangesW(h, buf.as_mut_ptr() as *mut _, (buf.len() * 4) as u32, true, filter, Some(&mut got), None, None).is_ok();
                if !ok || GEN.load(Relaxed) != gen { break; }
                // got = 0: more changed than the buffer held (a big copy): that is a change too
                let mut hit = got == 0;
                let mut off = 0usize;
                let bytes = std::slice::from_raw_parts(buf.as_ptr() as *const u8, got as usize);
                while !hit && off + 12 <= bytes.len() {
                    let info = &*(bytes.as_ptr().add(off) as *const FILE_NOTIFY_INFORMATION);
                    let n = info.FileNameLength as usize / 2;
                    let name = String::from_utf16_lossy(std::slice::from_raw_parts(info.FileName.as_ptr(), n));
                    hit = matters(&name, &own, &root);
                    if info.NextEntryOffset == 0 { break; }
                    off += info.NextEntryOffset as usize;
                }
                if hit { let _ = PostMessageW(HWND(hwnd as _), WM_CHANGED, WPARAM(0), LPARAM(0)); }
            }
            let _ = CloseHandle(h);
        });
    }
}
