#![windows_subsystem = "windows"]
//! GrovrSetup.exe: installs Grovr for the user running it (no administrator rights) in
//! %LOCALAPPDATA%\Programs\Grovr: Grovr.exe, the C runtime it needs, the licence notices, and a copy of itself as
//! uninstall.exe. It adds Grovr to the Start menu (and, if asked, the desktop) and to Apps & features, and has
//! Grovr write its own place in Windows (Grovr.exe --register: "Open with", Default apps, the files' and folders'
//! menus, AutoPlay). Run again, it updates Grovr in place (closing a running Grovr first, when allowed to).
//!
//! uninstall.exe /uninstall removes all of it; Grovr's library (play counts, ratings, playlists) stays unless the
//! user asks for it to go. Music files are never touched. /S does either without asking anything.
//!
//! Testing: RT_SETUP_DIR=<folder> installs there, RT_SETUP_LINKS=<folder> puts the shortcuts there, RT_REGROOT=<key>
//! keeps every registry key under HKCU\<key> (Grovr.exe --register takes it too).
use std::path::{Path, PathBuf};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const VERSION: &str = env!("CARGO_PKG_VERSION");
static GROVR: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/Grovr.exe"));
static FILES: [(&str, &[u8]); 4] = [
    ("vcruntime140.dll", include_bytes!(concat!(env!("OUT_DIR"), "/vcruntime140.dll"))),
    (r"licenses\THIRD_PARTY_NOTICES.md", include_bytes!(concat!(env!("OUT_DIR"), "/THIRD_PARTY_NOTICES.md"))),
    (r"licenses\Apache-2.0.txt", include_bytes!(concat!(env!("OUT_DIR"), "/Apache-2.0.txt"))),
    (r"licenses\libopus-BSD.txt", include_bytes!(concat!(env!("OUT_DIR"), "/libopus-BSD.txt"))),
];
const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Grovr";
const TITLE: &str = "Grovr Setup";

fn main() {
    unsafe { let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED); }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let silent = args.iter().any(|a| a.eq_ignore_ascii_case("/S"));
    let r = if args.iter().any(|a| a.eq_ignore_ascii_case("/uninstall")) {
        let dir = args.iter().find_map(|a| a.strip_prefix("/dir=")).map(PathBuf::from);
        uninstall(silent, dir)
    } else { install(silent) };
    if let Err(e) = r {
        if !silent { ask(&Ask { main: "Something went wrong", content: &e, buttons: &[], check: None, error: true }); }
        std::process::exit(1);
    }
}

// ---------- where things go

fn install_dir() -> PathBuf {
    if let Ok(d) = std::env::var("RT_SETUP_DIR") { return PathBuf::from(d); }
    PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join("Programs").join("Grovr")
}
/// The Start menu's programs folder and the desktop.
fn link_dirs() -> (PathBuf, PathBuf) {
    if let Ok(d) = std::env::var("RT_SETUP_LINKS") { return (PathBuf::from(&d), PathBuf::from(d)); }
    let known = |id: &GUID| unsafe { SHGetKnownFolderPath(id, KNOWN_FOLDER_FLAG(0), None).ok().map(|p| { let s = p.to_string().unwrap_or_default(); CoTaskMemFree(Some(p.0 as *const _)); PathBuf::from(s) }).unwrap_or_default() };
    (known(&FOLDERID_Programs), known(&FOLDERID_Desktop))
}
/// Grovr's own library when it lives in the user's app data (the one the uninstaller may delete).
fn library_dir() -> PathBuf { PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join("Grovr").join("library") }
fn reg_path(path: &str) -> String { match std::env::var("RT_REGROOT") { Ok(r) => format!("{r}\\{path}"), Err(_) => path.to_string() } }

// ---------- the dialogs (Windows' own task dialog)

struct Ask<'a> { main: &'a str, content: &'a str, buttons: &'a [(i32, &'a str)], check: Option<&'a str>, error: bool }
/// Shows a dialog: the button chosen (IDCANCEL when closed) and whether its checkbox was ticked.
fn ask(a: &Ask) -> (i32, bool) {
    let h = |s: &str| HSTRING::from(s);
    let (title, main, content) = (h(TITLE), h(a.main), h(a.content));
    let texts: Vec<HSTRING> = a.buttons.iter().map(|b| h(b.1)).collect();
    let buttons: Vec<TASKDIALOG_BUTTON> = a.buttons.iter().zip(&texts).map(|(b, t)| TASKDIALOG_BUTTON { nButtonID: b.0, pszButtonText: PCWSTR(t.as_ptr()) }).collect();
    let check = a.check.map(h);
    unsafe {
        let inst = windows::Win32::System::LibraryLoader::GetModuleHandleW(None).unwrap_or_default();
        let mut cfg = TASKDIALOGCONFIG { cbSize: std::mem::size_of::<TASKDIALOGCONFIG>() as u32, hInstance: inst.into(), ..Default::default() };
        // (the struct is packed: its fields are set whole, never through a reference)
        if a.error {
            cfg.dwFlags = TDF_ALLOW_DIALOG_CANCELLATION | TDF_SIZE_TO_CONTENT;
            cfg.Anonymous1.pszMainIcon = TD_ERROR_ICON;
        } else {
            cfg.dwFlags = TDF_ALLOW_DIALOG_CANCELLATION | TDF_SIZE_TO_CONTENT | TDF_USE_HICON_MAIN;
            cfg.Anonymous1.hMainIcon = LoadIconW(inst, PCWSTR(1 as *const u16)).unwrap_or_default();
        }
        cfg.dwCommonButtons = if buttons.is_empty() { TDCBF_CLOSE_BUTTON } else { TDCBF_CANCEL_BUTTON };
        cfg.pszWindowTitle = PCWSTR(title.as_ptr());
        cfg.pszMainInstruction = PCWSTR(main.as_ptr());
        cfg.pszContent = PCWSTR(content.as_ptr());
        cfg.cButtons = buttons.len() as u32;
        cfg.pButtons = buttons.as_ptr();
        cfg.nDefaultButton = a.buttons.first().map_or(0, |b| b.0);
        if let Some(c) = &check { cfg.pszVerificationText = PCWSTR(c.as_ptr()); }
        let (mut b, mut checked) = (IDCANCEL.0, BOOL(0));
        if TaskDialogIndirect(&cfg, Some(&mut b), None, Some(&mut checked)).is_err() { return (IDCANCEL.0, false); }
        (b, checked.as_bool())
    }
}

// ---------- installing

fn install(silent: bool) -> std::result::Result<(), String> {
    let dir = install_dir();
    let have = read_value(UNINSTALL_KEY, "DisplayVersion");
    let (main, verb) = match &have { Some(v) if v != VERSION => (format!("Update Grovr {v} to {VERSION}"), "Update"), Some(_) => (format!("Reinstall Grovr {VERSION}"), "Reinstall"), None => (format!("Install Grovr {VERSION}"), "Install") };
    let mut desktop = false;
    if !silent {
        let content = format!("Grovr will be installed for you in\n{}\n\nNo administrator rights are needed. It joins the Start menu and \"Open with\" for audio files; your music isn't moved or changed.", dir.display());
        let (b, d) = ask(&Ask { main: &main, content: &content, buttons: &[(100, verb)], check: Some("Create a desktop shortcut"), error: false });
        if b != 100 { return Ok(()); }
        desktop = d;
    }
    if !close_grovr(&dir, silent) { return Ok(()); }
    let exe = dir.join("Grovr.exe");
    let files = || -> std::io::Result<u64> {
        std::fs::create_dir_all(dir.join("licenses"))?;
        write(&exe, GROVR)?;
        for (name, data) in FILES { write(&dir.join(name), data)?; }
        let me = std::env::current_exe()?;
        let un = dir.join("uninstall.exe");
        if me != un { std::fs::copy(&me, &un)?; }
        Ok(GROVR.len() as u64 + FILES.iter().map(|f| f.1.len() as u64).sum::<u64>() + std::fs::metadata(&un)?.len())
    };
    let size = files().map_err(|e| format!("Couldn't write Grovr's files in {}: {e}", dir.display()))?;
    // Grovr's place in Windows, written by Grovr (it knows the formats it plays)
    let ok = std::process::Command::new(&exe).arg("--register").status().map(|s| s.success()).unwrap_or(false);
    if !ok { return Err("Grovr couldn't add itself to Windows (\"Open with\" and Default apps).".into()); }
    let (start, desk) = link_dirs();
    shortcut(&start.join("Grovr.lnk"), &exe, &dir).map_err(|e| format!("Couldn't add Grovr to the Start menu: {e}"))?;
    if desktop { shortcut(&desk.join("Grovr.lnk"), &exe, &dir).map_err(|e| format!("Couldn't make the desktop shortcut: {e}"))?; }
    // Apps & features
    let un = dir.join("uninstall.exe").to_string_lossy().into_owned();
    let today = { let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() }; format!("{:04}{:02}{:02}", t.wYear, t.wMonth, t.wDay) };
    for (k, v) in [("DisplayName", "Grovr".to_string()), ("DisplayVersion", VERSION.into()), ("Publisher", "Grovr".into()),
        ("DisplayIcon", format!("{},0", exe.display())), ("InstallLocation", dir.to_string_lossy().into_owned()),
        ("UninstallString", format!("\"{un}\" /uninstall")), ("QuietUninstallString", format!("\"{un}\" /uninstall /S")),
        ("URLInfoAbout", "https://github.com/ezicirakoYT/grovr".into()), ("InstallDate", today)] {
        set_str(UNINSTALL_KEY, k, &v).map_err(|e| format!("Couldn't add Grovr to Apps & features: {e}"))?;
    }
    for (k, v) in [("NoModify", 1u32), ("NoRepair", 1), ("EstimatedSize", (size / 1024) as u32)] { let _ = set_dword(UNINSTALL_KEY, k, v); }
    if silent { return Ok(()); }
    let (b, _) = ask(&Ask { main: "Grovr is installed", content: "Find it in the Start menu. To have your audio files open in Grovr when you double-click them, choose it in Default apps.", buttons: &[(100, "Open Grovr"), (101, "Default apps")], check: None, error: false });
    match b {
        100 => { let _ = std::process::Command::new(&exe).current_dir(&dir).spawn(); }
        101 => unsafe { let _ = ShellExecuteW(None, w!("open"), w!("ms-settings:defaultapps?registeredAppUser=Grovr"), None, None, SW_SHOWNORMAL); },
        _ => {}
    }
    Ok(())
}

/// Writes a file (an old one that's in use, like a Grovr still closing, is moved aside first).
fn write(p: &Path, data: &[u8]) -> std::io::Result<()> {
    if std::fs::write(p, data).is_ok() { return Ok(()); }
    let old = p.with_extension("old");
    let _ = std::fs::remove_file(&old);
    std::fs::rename(p, &old)?;
    std::fs::write(p, data)
}

/// A shortcut to Grovr.
fn shortcut(lnk: &Path, exe: &Path, dir: &Path) -> Result<()> {
    unsafe {
        let l: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        l.SetPath(&HSTRING::from(exe.as_os_str()))?;
        l.SetWorkingDirectory(&HSTRING::from(dir.as_os_str()))?;
        l.SetDescription(w!("Play your music"))?;
        l.SetIconLocation(&HSTRING::from(exe.as_os_str()), 0)?;
        if let Some(p) = lnk.parent() { let _ = std::fs::create_dir_all(p); }
        l.cast::<IPersistFile>()?.Save(&HSTRING::from(lnk.as_os_str()), true)
    }
}

/// A Grovr running from the install folder (its files can't be replaced while it runs) closes first: asked, unless
/// silent. A Grovr elsewhere is left alone. False: the user would rather not.
fn close_grovr(dir: &Path, silent: bool) -> bool {
    let wins = grovr_windows(dir);
    if wins.is_empty() { return true; }
    if !silent {
        let (b, _) = ask(&Ask { main: "Grovr is open", content: "Close it to go on. Your queue and settings are kept.", buttons: &[(100, "Close Grovr")], check: None, error: false });
        if b != 100 { return false; }
    }
    unsafe {
        let procs: Vec<HANDLE> = wins.iter().filter_map(|&w| { let mut pid = 0; GetWindowThreadProcessId(w, Some(&mut pid)); OpenProcess(PROCESS_SYNCHRONIZE, false, pid).ok() }).collect();
        for &w in &wins { let _ = PostMessageW(w, WM_CLOSE, WPARAM(0), LPARAM(0)); }
        for p in procs { WaitForSingleObject(p, 10_000); let _ = CloseHandle(p); }
    }
    true
}
/// Grovr's windows whose program is in this folder.
fn grovr_windows(dir: &Path) -> Vec<HWND> {
    unsafe extern "system" fn each(w: HWND, l: LPARAM) -> BOOL {
        let mut class = [0u16; 16];
        let n = GetClassNameW(w, &mut class) as usize;
        if String::from_utf16_lossy(&class[..n]) == "Grovr" { (*(l.0 as *mut Vec<HWND>)).push(w); }
        TRUE
    }
    let mut v: Vec<HWND> = Vec::new();
    unsafe { let _ = EnumWindows(Some(each), LPARAM(&mut v as *mut _ as isize)); }
    let want = dir.to_string_lossy().to_lowercase();
    v.into_iter().filter(|&w| unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(w, Some(&mut pid));
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return false };
        let mut b = [0u16; 1024];
        let mut n = b.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(b.as_mut_ptr()), &mut n).is_ok();
        let _ = CloseHandle(h);
        ok && Path::new(&String::from_utf16_lossy(&b[..n as usize])).parent().is_some_and(|p| p.to_string_lossy().to_lowercase() == want)
    }).collect()
}

// ---------- uninstalling

fn uninstall(silent: bool, dir: Option<PathBuf>) -> std::result::Result<(), String> {
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = dir.unwrap_or_else(|| me.parent().map(Path::to_path_buf).unwrap_or_else(install_dir));
    // a program can't delete the folder it runs from: a copy in the temp folder does the work
    if me.parent() == Some(dir.as_path()) {
        let tmp = std::env::temp_dir().join("GrovrUninstall.exe");
        std::fs::copy(&me, &tmp).map_err(|e| e.to_string())?;
        let mut c = std::process::Command::new(&tmp);
        c.arg("/uninstall").arg(format!("/dir={}", dir.display()));
        if silent { c.arg("/S"); }
        c.spawn().map_err(|e| e.to_string())?;
        return Ok(());
    }
    let mut wipe = false;
    if !silent {
        let (b, w) = ask(&Ask { main: "Uninstall Grovr?", content: "Grovr will be removed from this PC. Your music files stay where they are.", buttons: &[(100, "Uninstall")], check: Some("Also delete Grovr's library (play counts, ratings, playlists)"), error: false });
        if b != 100 { return Ok(()); }
        wipe = w;
    }
    if !close_grovr(&dir, silent) { return Ok(()); }
    let exe = dir.join("Grovr.exe");
    if exe.exists() { let _ = std::process::Command::new(&exe).arg("--unregister").status(); }
    let (start, desk) = link_dirs();
    for l in [start.join("Grovr.lnk"), desk.join("Grovr.lnk")] { let _ = std::fs::remove_file(l); }
    unsafe { let _ = RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(reg_path(UNINSTALL_KEY))); let _ = RegDeleteKeyW(HKEY_CURRENT_USER, &HSTRING::from(reg_path(UNINSTALL_KEY))); }
    // only the folder setup made, only the files it put there
    for f in ["Grovr.exe", "Grovr.old", "uninstall.exe", "vcruntime140.dll", "vcruntime140.old"].iter().map(|f| dir.join(f)).chain(FILES.iter().map(|f| dir.join(f.0))) { let _ = std::fs::remove_file(f); }
    let _ = std::fs::remove_dir(dir.join("licenses"));
    let _ = std::fs::remove_dir(&dir);
    if wipe { let _ = std::fs::remove_dir_all(library_dir()); }
    if !silent { ask(&Ask { main: "Grovr is uninstalled", content: if wipe { "Its library was deleted too." } else { "Its library is kept, in case you install it again." }, buttons: &[], check: None, error: false }); }
    // this copy goes once it has ended
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("cmd").raw_arg(format!("/c ping -n 3 127.0.0.1 >nul & del \"{}\"", me.display())).creation_flags(CREATE_NO_WINDOW.0).spawn();
    Ok(())
}

// ---------- the registry

fn create(path: &str) -> Result<HKEY> {
    let mut k = HKEY::default();
    unsafe { RegCreateKeyExW(HKEY_CURRENT_USER, &HSTRING::from(reg_path(path)), 0, None, REG_OPTION_NON_VOLATILE, KEY_WRITE, None, &mut k, None).ok()?; }
    Ok(k)
}
fn set_str(path: &str, name: &str, v: &str) -> Result<()> {
    let k = create(path)?;
    let data: Vec<u8> = v.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
    let r = unsafe { RegSetValueExW(k, &HSTRING::from(name), 0, REG_SZ, Some(&data)) };
    unsafe { let _ = RegCloseKey(k); }
    r.ok()
}
fn set_dword(path: &str, name: &str, v: u32) -> Result<()> {
    let k = create(path)?;
    let r = unsafe { RegSetValueExW(k, &HSTRING::from(name), 0, REG_DWORD, Some(&v.to_le_bytes())) };
    unsafe { let _ = RegCloseKey(k); }
    r.ok()
}
fn read_value(path: &str, name: &str) -> Option<String> {
    let mut buf = [0u16; 256];
    let mut n = (buf.len() * 2) as u32;
    unsafe { RegGetValueW(HKEY_CURRENT_USER, &HSTRING::from(reg_path(path)), &HSTRING::from(name), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as *mut _), Some(&mut n)).ok().ok()?; }
    Some(String::from_utf16_lossy(&buf[..(n as usize / 2).saturating_sub(1)]))
}
