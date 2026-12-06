//! Windows' media integration (System Media Transport Controls): the keyboard's and headphones' media keys, the media
//! flyout by the volume indicator and the lock screen show the playing track (title, artist, album, its art, playing or
//! paused, where it is) and drive Grovr with their buttons and seek bar.
//!
//! The controls are told about playback from the window procedure's sync hook, outside with_app (WinRT calls may send
//! messages back to the window), and only when the track, play state or position (a seek, every 5 s of playing)
//! changed. Their buttons fire on other threads: they post WM_SMTC, handled on the window's thread.
use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Mutex;
use std::time::Instant;
use windows::core::*;
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Media::*;
use windows::Storage::Streams::*;
use windows::Win32::Foundation::*;
use windows::Win32::System::WinRT::ISystemMediaTransportControlsInterop;
use windows::Win32::UI::WindowsAndMessaging::*;

/// A button of the controls (wparam), a seek (lparam: milliseconds), or the track's art read (ART).
pub const WM_SMTC: u32 = 0x8000 + 10;
const PLAY: usize = 1;
const PAUSE: usize = 2;
const TOGGLE: usize = 3;
const NEXT: usize = 4;
const PREV: usize = 5;
const STOP: usize = 6;
const SEEK: usize = 7;
const ART: usize = 8;

/// What the controls were last told: the track, playing, the engine's generation (a seek or restart), any queue, and
/// the 5 s step of the position while playing.
type Key = (u64, bool, u32, bool, u32);
/// The track's text, waiting for its art so both change together.
struct Text { title: HSTRING, artist: HSTRING, album: HSTRING, album_artist: HSTRING }
struct Smtc { c: SystemMediaTransportControls, key: Option<Key>, text: Option<(u64, Text)> }
thread_local! {
    static SMTC: RefCell<Option<Smtc>> = const { RefCell::new(None) };
    /// The last button acted on: (kind, source, when, already matched). A media key pressed while the window is
    /// focused can arrive twice, as WM_APPCOMMAND and through the controls; the second one is dropped.
    static LAST: Cell<Option<(u8, bool, Instant, bool)>> = const { Cell::new(None) };
}
/// The art read for a track on its thread (the file's own picture, else the album's cover), and the track it is for.
static ART_DONE: Mutex<Option<(u64, Option<Vec<u8>>)>> = Mutex::new(None);
static ART_WANT: AtomicU64 = AtomicU64::new(u64::MAX);

fn post(hwnd: isize, wp: usize, lp: isize) { unsafe { let _ = PostMessageW(HWND(hwnd as _), WM_SMTC, WPARAM(wp), LPARAM(lp)); } }
fn span(secs: f64) -> TimeSpan { TimeSpan { Duration: (secs.max(0.0) * 1e7) as i64 } }

/// The window's controls, enabled with their buttons and handlers (once, after the app exists).
pub unsafe fn init(hwnd: HWND) {
    let Ok(interop) = factory::<SystemMediaTransportControls, ISystemMediaTransportControlsInterop>() else { return };
    let Ok(c) = interop.GetForWindow::<_, SystemMediaTransportControls>(hwnd) else { return };
    let _ = c.SetIsEnabled(true);
    let _ = c.SetIsPlayEnabled(true);
    let _ = c.SetIsPauseEnabled(true);
    let _ = c.SetIsNextEnabled(true);
    let _ = c.SetIsPreviousEnabled(true);
    let _ = c.SetIsStopEnabled(true);
    let h = hwnd.0 as isize;
    let _ = c.ButtonPressed(&TypedEventHandler::<SystemMediaTransportControls, SystemMediaTransportControlsButtonPressedEventArgs>::new(move |_, args| {
        if let Some(a) = args {
            let b = match a.Button()? {
                SystemMediaTransportControlsButton::Play => PLAY,
                SystemMediaTransportControlsButton::Pause => PAUSE,
                SystemMediaTransportControlsButton::Next => NEXT,
                SystemMediaTransportControlsButton::Previous => PREV,
                SystemMediaTransportControlsButton::Stop => STOP,
                _ => return Ok(()),
            };
            post(h, b, 0);
        }
        Ok(())
    }));
    let _ = c.PlaybackPositionChangeRequested(&TypedEventHandler::<SystemMediaTransportControls, PlaybackPositionChangeRequestedEventArgs>::new(move |_, args| {
        if let Some(a) = args { post(h, SEEK, (a.RequestedPlaybackPosition()?.Duration / 10_000) as isize); }
        Ok(())
    }));
    SMTC.with(|s| *s.borrow_mut() = Some(Smtc { c, key: None, text: None }));
}

/// After every message: the controls follow playback (WinRT only when something they show changed).
pub unsafe fn sync() {
    let Some(old) = SMTC.with(|s| s.borrow().as_ref().map(|m| m.key)) else { return };
    let Some(key) = crate::with_app(|a| (a.cur(), a.playing, a.gen, a.queue.len() > 0, if a.playing { (a.pos_s / 5.0) as u32 } else { 0 })) else { return };
    if old == Some(key) { return; }
    let (track, playing, _, any, _) = key;
    let new_track = old.map_or(true, |o| o.0 != track || o.3 != any);
    // what they show, read from the app; the art on a thread when the track changed
    let info = crate::with_app(|a| {
        let tr = a.lib.track(track);
        let pos = a.now().min(tr.secs);
        let text = new_track.then(|| {
            let al = a.lib.album(tr.album);
            let (path, cover) = (a.lib.path(track), al.cover.map(|c| a.lib.cover_path(c)));
            ART_WANT.store(track, Relaxed);
            let h = a.hwnd.0 as isize;
            let _ = std::thread::Builder::new().name("smtc art".into()).spawn(move || {
                let bytes = crate::scan::art(&path).or_else(|| cover.and_then(|p| std::fs::read(p).ok()));
                if ART_WANT.load(Relaxed) == track { *ART_DONE.lock().unwrap() = Some((track, bytes)); post(h, ART, 0); }
            });
            Text { title: HSTRING::from(&tr.title), artist: HSTRING::from(&tr.artist), album: HSTRING::from(&al.title), album_artist: HSTRING::from(&al.artist) }
        });
        (tr.secs, pos, text)
    });
    let Some((secs, pos, text)) = info else { return };
    let Some(c) = SMTC.with(|s| s.borrow_mut().as_mut().map(|m| { m.key = Some(key); if let Some(t) = text { m.text = Some((track, t)); } m.c.clone() })) else { return };
    if !any {
        let _ = c.SetPlaybackStatus(MediaPlaybackStatus::Closed);
        if let Ok(du) = c.DisplayUpdater() { let _ = du.ClearAll(); let _ = du.Update(); }
        return;
    }
    let _ = c.SetPlaybackStatus(if playing { MediaPlaybackStatus::Playing } else { MediaPlaybackStatus::Paused });
    if let Ok(tl) = SystemMediaTransportControlsTimelineProperties::new() {
        let end = span(secs as f64);
        let _ = tl.SetStartTime(span(0.0));
        let _ = tl.SetEndTime(end);
        let _ = tl.SetMinSeekTime(span(0.0));
        let _ = tl.SetMaxSeekTime(end);
        let _ = tl.SetPosition(span(pos as f64));
        let _ = c.UpdateTimelineProperties(&tl);
    }
}

/// The track's text and art, together, once its art was read.
unsafe fn show_art() {
    let Some((track, bytes)) = ART_DONE.lock().unwrap().take() else { return };
    let Some((c, t)) = SMTC.with(|s| s.borrow_mut().as_mut().and_then(|m| if m.text.as_ref().map(|t| t.0) == Some(track) { m.text.take().map(|t| (m.c.clone(), t.1)) } else { None })) else { return };
    let Ok(du) = c.DisplayUpdater() else { return };
    let _ = du.SetType(MediaPlaybackType::Music);
    if let Ok(mp) = du.MusicProperties() {
        let _ = mp.SetTitle(&t.title);
        let _ = mp.SetArtist(&t.artist);
        let _ = mp.SetAlbumTitle(&t.album);
        let _ = mp.SetAlbumArtist(&t.album_artist);
    }
    let art = bytes.and_then(|b| stream_of(&b).ok());
    let _ = du.SetThumbnail(art.as_ref());
    let _ = du.Update();
}

/// The picture's bytes as a stream the controls can read.
fn stream_of(bytes: &[u8]) -> Result<RandomAccessStreamReference> {
    let s = InMemoryRandomAccessStream::new()?;
    let w = DataWriter::CreateDataWriter(&s)?;
    w.WriteBytes(bytes)?;
    w.StoreAsync()?.get()?;
    let _ = w.DetachStream()?;
    s.Seek(0)?;
    RandomAccessStreamReference::CreateFromStream(&s)
}

/// WM_SMTC. True when the frame was redrawn (the window repaints).
pub unsafe fn message(wp: WPARAM, lp: LPARAM) -> bool {
    if wp.0 == ART { show_art(); return false; }
    act(wp.0, lp.0, false)
}

/// WM_APPCOMMAND: the media keys while the window has the keyboard. Some(redrawn) when it was one of them (the
/// message is handled, so it doesn't reach the shell and the controls a second time).
pub unsafe fn app_command(lp: LPARAM) -> Option<bool> {
    let b = match ((lp.0 >> 16) & 0xffff) as u32 & !FAPPCOMMAND_MASK {
        14 => TOGGLE, // APPCOMMAND_MEDIA_PLAY_PAUSE
        46 => PLAY,
        47 => PAUSE,
        11 => NEXT,
        12 => PREV,
        13 => STOP,
        _ => return None,
    };
    Some(act(b, 0, true))
}

/// The media keys: WM_KEYDOWN passes them on to DefWindowProc, which makes them WM_APPCOMMAND.
pub fn is_media_key(vk: usize) -> bool { (0xB0..=0xB3).contains(&vk) }

unsafe fn act(b: usize, arg: isize, key: bool) -> bool {
    let kind = match b { PLAY | PAUSE | TOGGLE => 1u8, NEXT => 2, PREV => 3, STOP => 4, _ => 0 };
    if kind != 0 {
        let now = Instant::now();
        let twin = LAST.with(|l| l.get()).is_some_and(|(k, src, at, matched)| k == kind && src != key && !matched && now.duration_since(at).as_millis() < 400);
        LAST.with(|l| l.set(Some((kind, key, now, twin))));
        if twin { return false; }
    }
    if std::env::var("RT_MEDIALOG").is_ok() { eprintln!("media: button {b} ({}) {arg}", if key { "key" } else { "controls" }); } // testing
    crate::with_app(|a| {
        match b {
            PLAY => if !a.playing { a.toggle_play() },
            PAUSE => if a.playing { a.toggle_play() },
            TOGGLE => a.toggle_play(),
            NEXT => a.next(),
            PREV => a.prev(),
            STOP => a.stop(),
            SEEK => a.seek(arg as f32 / 1000.0),
            _ => return false,
        }
        let _ = a.render();
        true
    }).unwrap_or(false)
}
