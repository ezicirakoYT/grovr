//! Grovr in Windows, for the user who installs it (all of it under HKEY_CURRENT_USER: no admin, nobody else's
//! settings touched): "Open with" for every format it plays and its place among Settings' Default apps (Windows lets
//! only the user pick the default player), "Play in Grovr" and "Add to Grovr queue" on audio files and folders,
//! AutoPlay for music on a drive that's plugged in, and "grovr" in the Run box. The installer writes it
//! (Grovr.exe --register), the uninstaller takes it away again (--unregister), each exactly what's listed here.
use crate::*;
use windows::Win32::System::Registry::{RegCloseKey, RegCreateKeyExW, RegDeleteKeyValueW, RegDeleteTreeW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ};

const PROGID: &str = "Grovr.Audio"; // what an audio file opened with Grovr is
const AUTOPLAY_PROGID: &str = "Grovr.AutoPlay";
const AUTOPLAY: &str = "GrovrPlayMusicFilesOnArrival";
const CLASSES: &str = r"Software\Classes";
const CAPS: &str = r"Software\Grovr\Capabilities";
const APP_PATHS: &str = r"Software\Microsoft\Windows\CurrentVersion\App Paths\Grovr.exe";
const HANDLERS: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\AutoplayHandlers";
// video containers Grovr can play the sound of, but isn't offered for
const NOT_OFFERED: [&str; 3] = ["mp4", "mkv", "webm"];

/// Where keys go: HKCU itself, or (testing: RT_REGROOT=<key>) a key of its own under it.
fn root(path: &str) -> String { match std::env::var("RT_REGROOT") { Ok(r) if path.is_empty() => r, Ok(r) => format!("{r}\\{path}"), Err(_) => path.to_string() } }

/// Sets a value (None: the key's default) to text, creating the key.
fn set(path: &str, name: Option<&str>, value: &str) -> Result<()> {
    unsafe {
        let mut k = HKEY::default();
        RegCreateKeyExW(HKEY_CURRENT_USER, &HSTRING::from(root(path)), 0, None, REG_OPTION_NON_VOLATILE, KEY_WRITE, None, &mut k, None).ok()?;
        let data: Vec<u8> = value.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
        let n = name.map(HSTRING::from);
        let r = RegSetValueExW(k, n.as_ref().map_or(PCWSTR::null(), |n| PCWSTR(n.as_ptr())), 0, REG_SZ, Some(&data));
        let _ = RegCloseKey(k);
        r.ok()
    }
}
fn delete_tree(path: &str) { unsafe { let _ = RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(root(path))); let _ = windows::Win32::System::Registry::RegDeleteKeyW(HKEY_CURRENT_USER, &HSTRING::from(root(path))); } }
/// Deletes a key that holds nothing (no values, no keys): the ones register made that nobody else uses.
fn delete_if_empty(path: &str) {
    use windows::Win32::System::Registry::{RegDeleteKeyW, RegOpenKeyExW, RegQueryInfoKeyW, KEY_READ};
    unsafe {
        let mut k = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, &HSTRING::from(root(path)), 0, KEY_READ, &mut k).is_err() { return; }
        let (mut keys, mut values) = (0u32, 0u32);
        let r = RegQueryInfoKeyW(k, PWSTR::null(), None, None, Some(&mut keys), None, None, Some(&mut values), None, None, None, None);
        let _ = RegCloseKey(k);
        if r.is_ok() && keys == 0 && values == 0 { let _ = RegDeleteKeyW(HKEY_CURRENT_USER, &HSTRING::from(root(path))); }
    }
}
fn delete_value(path: &str, name: &str) { unsafe { let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, &HSTRING::from(root(path)), &HSTRING::from(name)); } }

/// The formats Grovr is offered for.
fn offered() -> Vec<&'static str> { scan::audio_exts().into_iter().filter(|e| !NOT_OFFERED.contains(e)).collect() }

/// Writes the integration for this Grovr.exe.
pub fn register() -> Result<()> {
    let exe = std::env::current_exe().map_err(|e| Error::new(E_FAIL, e.to_string()))?;
    let exe_s = exe.to_string_lossy().into_owned();
    let dir = exe.parent().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
    let (play, queue) = (format!("\"{exe_s}\" \"%1\""), format!("\"{exe_s}\" --queue \"%1\""));
    let icon = format!("\"{exe_s}\",0");
    // what an audio file opened with Grovr is: plays, or joins the queue
    let pid = format!(r"{CLASSES}\{PROGID}");
    set(&pid, None, "Audio file")?;
    set(&format!(r"{pid}\DefaultIcon"), None, &icon)?;
    set(&format!(r"{pid}\shell"), None, "open")?;
    set(&format!(r"{pid}\shell\open"), None, "Play in Grovr")?;
    set(&format!(r"{pid}\shell\open\command"), None, &play)?;
    set(&format!(r"{pid}\shell\queue"), None, "Add to Grovr queue")?;
    set(&format!(r"{pid}\shell\queue\command"), None, &queue)?;
    // the program itself (the "Open with" list's name and icon, the types it takes)
    let app = format!(r"{CLASSES}\Applications\Grovr.exe");
    set(&app, Some("FriendlyAppName"), "Grovr")?;
    set(&format!(r"{app}\DefaultIcon"), None, &icon)?;
    set(&format!(r"{app}\shell\open\command"), None, &play)?;
    // its place in Settings > Default apps
    set(CAPS, Some("ApplicationName"), "Grovr")?;
    set(CAPS, Some("ApplicationDescription"), "A music player for big libraries")?;
    set(CAPS, Some("ApplicationIcon"), &icon)?;
    set(r"Software\RegisteredApplications", Some("Grovr"), CAPS)?;
    for e in offered() {
        set(&format!(r"{CLASSES}\.{e}\OpenWithProgids"), Some(PROGID), "")?;
        set(&format!(r"{app}\SupportedTypes"), Some(&format!(".{e}")), "")?;
        set(&format!(r"{CAPS}\FileAssociations"), Some(&format!(".{e}")), PROGID)?;
    }
    // on every audio file and folder, whatever plays them by default
    for base in [r"SystemFileAssociations\audio", "Directory"] {
        let sh = format!(r"{CLASSES}\{base}\shell");
        set(&format!(r"{sh}\Grovr.Play"), None, "Play in Grovr")?;
        set(&format!(r"{sh}\Grovr.Play"), Some("Icon"), &icon)?;
        set(&format!(r"{sh}\Grovr.Play\command"), None, &play)?;
        set(&format!(r"{sh}\Grovr.Queue"), None, "Add to Grovr queue")?;
        set(&format!(r"{sh}\Grovr.Queue"), Some("Icon"), &icon)?;
        set(&format!(r"{sh}\Grovr.Queue\command"), None, &queue)?;
    }
    // AutoPlay: "Play music · Grovr" for a drive with music on it (Grovr plays what's on it)
    let ap = format!(r"{CLASSES}\{AUTOPLAY_PROGID}");
    set(&format!(r"{ap}\shell\play\command"), None, &play)?;
    let h = format!(r"{HANDLERS}\Handlers\{AUTOPLAY}");
    set(&h, Some("Action"), "Play music")?;
    set(&h, Some("Provider"), "Grovr")?;
    set(&h, Some("DefaultIcon"), &icon)?;
    set(&h, Some("InvokeProgID"), AUTOPLAY_PROGID)?;
    set(&h, Some("InvokeVerb"), "play")?;
    set(&format!(r"{HANDLERS}\EventHandlers\PlayMusicFilesOnArrival"), Some(AUTOPLAY), "")?;
    // "grovr" in the Run box
    set(APP_PATHS, None, &exe_s)?;
    set(APP_PATHS, Some("Path"), &dir)?;
    changed();
    Ok(())
}

/// Takes away everything register wrote (other programs' entries in the same keys stay).
pub fn unregister() {
    delete_tree(&format!(r"{CLASSES}\{PROGID}"));
    delete_tree(&format!(r"{CLASSES}\{AUTOPLAY_PROGID}"));
    delete_tree(&format!(r"{CLASSES}\Applications\Grovr.exe"));
    delete_tree(r"Software\Grovr");
    delete_value(r"Software\RegisteredApplications", "Grovr");
    for e in offered() {
        delete_value(&format!(r"{CLASSES}\.{e}\OpenWithProgids"), PROGID);
        delete_if_empty(&format!(r"{CLASSES}\.{e}\OpenWithProgids"));
        delete_if_empty(&format!(r"{CLASSES}\.{e}"));
    }
    for base in [r"SystemFileAssociations\audio", "Directory"] {
        delete_tree(&format!(r"{CLASSES}\{base}\shell\Grovr.Play"));
        delete_tree(&format!(r"{CLASSES}\{base}\shell\Grovr.Queue"));
        delete_if_empty(&format!(r"{CLASSES}\{base}\shell"));
        delete_if_empty(&format!(r"{CLASSES}\{base}"));
    }
    delete_tree(&format!(r"{HANDLERS}\Handlers\{AUTOPLAY}"));
    delete_value(&format!(r"{HANDLERS}\EventHandlers\PlayMusicFilesOnArrival"), AUTOPLAY);
    delete_if_empty(&format!(r"{HANDLERS}\EventHandlers\PlayMusicFilesOnArrival"));
    delete_tree(APP_PATHS);
    changed();
}

/// Explorer re-reads what opens what.
fn changed() {
    if std::env::var("RT_REGROOT").is_ok() { return; }
    unsafe { windows::Win32::UI::Shell::SHChangeNotify(windows::Win32::UI::Shell::SHCNE_ASSOCCHANGED, windows::Win32::UI::Shell::SHCNF_IDLIST, None, None); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Registry::{RegGetValueW, RRF_RT_REG_SZ};

    fn get(path: &str, name: Option<&str>) -> Option<String> {
        unsafe {
            let mut buf = [0u16; 1024];
            let mut n = (buf.len() * 2) as u32;
            let nm = name.map(HSTRING::from);
            RegGetValueW(HKEY_CURRENT_USER, &HSTRING::from(root(path)), nm.as_ref().map_or(PCWSTR::null(), |n| PCWSTR(n.as_ptr())), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as *mut _), Some(&mut n)).ok().ok()?;
            Some(String::from_utf16_lossy(&buf[..(n as usize / 2).saturating_sub(1)]))
        }
    }

    fn key_exists(path: &str) -> bool {
        use windows::Win32::System::Registry::{RegOpenKeyExW, KEY_READ};
        unsafe { let mut k = HKEY::default(); let ok = RegOpenKeyExW(HKEY_CURRENT_USER, &HSTRING::from(root(path)), 0, KEY_READ, &mut k).is_ok(); if ok { let _ = RegCloseKey(k); } ok }
    }

    /// Everything goes in, reads back, and comes out again — in a test key of its own, never the user's own settings.
    #[test]
    fn register_and_unregister() {
        std::env::set_var("RT_REGROOT", r"Software\GrovrRegisterTest");
        delete_tree("");
        register().unwrap();
        let exe = std::env::current_exe().unwrap().to_string_lossy().into_owned();
        assert_eq!(get(r"Software\Classes\Grovr.Audio\shell\open\command", None), Some(format!("\"{exe}\" \"%1\"")));
        assert_eq!(get(r"Software\Classes\Grovr.Audio\shell\queue\command", None), Some(format!("\"{exe}\" --queue \"%1\"")));
        assert_eq!(get(r"Software\Classes\.flac\OpenWithProgids", Some("Grovr.Audio")), Some(String::new()));
        assert_eq!(get(r"Software\Classes\.spc\OpenWithProgids", Some("Grovr.Audio")), Some(String::new()));
        assert_eq!(get(r"Software\Classes\.mp4\OpenWithProgids", Some("Grovr.Audio")), None);
        assert_eq!(get(r"Software\Grovr\Capabilities\FileAssociations", Some(".mp3")), Some("Grovr.Audio".into()));
        assert_eq!(get(r"Software\RegisteredApplications", Some("Grovr")), Some(CAPS.into()));
        assert_eq!(get(r"Software\Classes\Directory\shell\Grovr.Queue", None), Some("Add to Grovr queue".into()));
        assert_eq!(get(APP_PATHS, None), Some(exe));
        unregister();
        assert_eq!(get(r"Software\Classes\.flac\OpenWithProgids", Some("Grovr.Audio")), None);
        assert!(!key_exists(r"Software\Classes\.flac"), "empty keys register made are gone");
        assert_eq!(get(r"Software\Classes\Grovr.Audio\shell\open\command", None), None);
        assert_eq!(get(r"Software\RegisteredApplications", Some("Grovr")), None);
        assert_eq!(get(APP_PATHS, None), None);
        delete_tree("");
    }
}
