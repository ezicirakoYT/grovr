//! "Listening to Grovr" on Discord (Rich Presence): the playing track's title, artist and album, a progress bar,
//! and the album's cover. Off until turned on in Settings (it tells Discord, and Apple's iTunes search for the
//! cover, what is playing).
//!
//! Discord's desktop app listens on a local pipe (\\.\pipe\discord-ipc-0…9) for frames of (opcode u32, length u32,
//! JSON): a handshake naming the application (Discord shows its name and icon), then SET_ACTIVITY commands. A thread
//! of its own does the talking, so a missing, starting or slow Discord never stalls the window: it keeps only the
//! latest status asked for, retries every few seconds while Discord isn't there, and reconnects when Discord
//! restarts. Discord can only show a picture from a web address, so the cover is the album's artwork found by the
//! iTunes search (artist + album name, no account), when one matches; otherwise the application's icon shows.
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

/// Grovr's application on Discord (its name and icon are what the status shows). Empty: no status is ever set.
pub const APP_ID: &str = "1579523411145654474";

/// What is playing, for the status: the times are Unix milliseconds (when the track started, given where it is now,
/// and when it will end), so Discord draws the progress itself.
#[derive(Clone, PartialEq, Debug)]
pub struct Now { pub title: String, pub artist: String, pub album: String, pub album_artist: String, pub start_ms: i64, pub end_ms: i64 }

/// The status's thread, started the first time there is something to show.
#[derive(Default)]
pub struct Presence { tx: Option<Sender<Option<Now>>> }
impl Presence {
    /// Shows this (None: clears the status).
    pub fn set(&mut self, now: Option<Now>) {
        if APP_ID.is_empty() { return; }
        if self.tx.is_none() {
            if now.is_none() { return; } // nothing shown yet: nothing to clear
            let (tx, rx) = channel();
            if std::thread::Builder::new().name("discord".into()).stack_size(256 << 10).spawn(move || run(rx)).is_err() { return; }
            self.tx = Some(tx);
        }
        if let Some(tx) = &self.tx { let _ = tx.send(now); }
    }
}

fn run(rx: Receiver<Option<Now>>) {
    let mut want: Option<Now> = None;
    let mut shown: Option<Option<Now>> = None; // what Discord shows (None: unknown, not connected)
    let mut pipe: Option<File> = None;
    let mut covers: HashMap<String, Option<String>> = HashMap::new();
    let mut nonce = 0u64;
    loop {
        // the next status asked for (only the latest of a burst); while Discord isn't there, a retry every 10 s
        let waiting = pipe.is_none() && want.is_some();
        let got = if waiting { rx.recv_timeout(Duration::from_secs(10)) } else { rx.recv().map_err(|_| RecvTimeoutError::Disconnected) };
        match got {
            Ok(n) => { want = n; while let Ok(n) = rx.try_recv() { want = n; } }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return, // Grovr is closing: Discord clears the status when the pipe closes
        }
        if shown.as_ref() == Some(&want) { continue; }
        if pipe.is_none() {
            if want.is_none() { shown = Some(None); continue; }
            pipe = connect();
        }
        let Some(p) = pipe.as_mut() else { continue };
        let cover = want.as_ref().and_then(|n| cover_for(&mut covers, n));
        nonce += 1;
        match frame(p, 1, &command(want.as_ref(), cover.as_deref(), nonce)) {
            Ok(()) => shown = Some(want.clone()),
            Err(_) => { pipe = None; shown = None; } // Discord quit or restarted: the next status reconnects
        }
    }
}

/// The first of Discord's pipes that takes the handshake.
fn connect() -> Option<File> {
    (0..10).find_map(|i| {
        let mut f = std::fs::OpenOptions::new().read(true).write(true).open(format!(r"\\.\pipe\discord-ipc-{i}")).ok()?;
        frame(&mut f, 0, &format!(r#"{{"v":1,"client_id":"{APP_ID}"}}"#)).ok().map(|_| f)
    })
}

/// Sends one frame and reads Discord's answer (READY to the handshake, the result of a command): read, so its
/// answers don't pile up in the pipe. An error: the pipe broke, or Discord closed the connection (opcode 2).
fn frame(f: &mut File, op: u32, json: &str) -> std::io::Result<()> {
    let mut b = Vec::with_capacity(8 + json.len());
    b.extend(op.to_le_bytes());
    b.extend((json.len() as u32).to_le_bytes());
    b.extend(json.as_bytes());
    f.write_all(&b)?;
    let mut h = [0u8; 8];
    f.read_exact(&mut h)?;
    let (rop, n) = (u32::from_le_bytes([h[0], h[1], h[2], h[3]]), u32::from_le_bytes([h[4], h[5], h[6], h[7]]));
    let mut body = vec![0u8; n.min(1 << 20) as usize];
    f.read_exact(&mut body)?;
    if rop == 2 { return Err(std::io::Error::other(String::from_utf8_lossy(&body).into_owned())); }
    if std::env::var("RT_DISCORD").is_ok() { eprintln!("discord: {}", String::from_utf8_lossy(&body)); }
    Ok(())
}

/// The SET_ACTIVITY command: "Listening" (Discord's progress bar comes with it), "title - artist" over the artist,
/// the album on the cover's tooltip. The short line under the user's name (member list, DMs) shows the top line
/// (status_display_type 2) instead of the app's name: Discord lets an app pick only which of its lines goes there,
/// so the top line carries the artist too. None clears the status.
fn command(now: Option<&Now>, cover: Option<&str>, nonce: u64) -> String {
    let pid = std::process::id();
    let Some(n) = now else { return format!(r#"{{"cmd":"SET_ACTIVITY","args":{{"pid":{pid}}},"nonce":"{nonce}"}}"#) };
    let known = !n.artist.trim().is_empty();
    let artist = if known { n.artist.trim() } else { "Unknown artist" };
    let top = if known { format!("{} - {artist}", n.title.trim()) } else { n.title.clone() };
    let mut a = format!(r#""type":2,"status_display_type":2,"details":{},"state":{}"#, text(&top), text(artist));
    a += &if n.end_ms > n.start_ms { format!(r#","timestamps":{{"start":{},"end":{}}}"#, n.start_ms, n.end_ms) } else { format!(r#","timestamps":{{"start":{}}}"#, n.start_ms) };
    if let Some(url) = cover {
        a += &format!(r#","assets":{{"large_image":{}"#, json_str(url));
        if !n.album.trim().is_empty() { a += &format!(r#","large_text":{}"#, text(&n.album)); }
        a += "}";
    }
    format!(r#"{{"cmd":"SET_ACTIVITY","args":{{"pid":{pid},"activity":{{{a}}}}},"nonce":"{nonce}"}}"#)
}

/// A status line as Discord takes it: 2 to 128 characters (a one-letter title is padded with a blank that shows
/// nothing; a long one is cut).
fn text(s: &str) -> String {
    let s = s.trim();
    let mut t: String = s.chars().take(128).collect();
    if t.chars().count() < 2 { t.push('\u{2800}'); if t.chars().count() < 2 { t.push('\u{2800}'); } }
    json_str(&t)
}

fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c { '"' => o += "\\\"", '\\' => o += "\\\\", c if (c as u32) < 0x20 => o += &format!("\\u{:04x}", c as u32), c => o.push(c) }
    }
    o.push('"');
    o
}

/// The track's cover address, looked up once per track (a failed lookup is tried again next time; "not found"
/// isn't): first the song (its artist and title), which finds soundtracks and compilations whose album names the
/// store spells its own way; then the album by name.
fn cover_for(cache: &mut HashMap<String, Option<String>>, n: &Now) -> Option<String> {
    let artist = if n.album_artist.trim().is_empty() || n.album_artist.eq_ignore_ascii_case("various artists") { &n.artist } else { &n.album_artist };
    let key = format!("{}\u{1}{}\u{1}{}", n.artist, n.album, n.title);
    if let Some(v) = cache.get(&key) { return v.clone(); }
    let song = itunes(&format!("{} {}", n.artist, n.title), "song", |r| song_match(r, n))?;
    let found = match song { Some(u) => Some(u), None if !n.album.trim().is_empty() => itunes(&format!("{artist} {}", n.album), "album", |r| album_match(r, &n.album).then_some(0))?, None => None };
    cache.insert(key, found.clone());
    found
}

/// Two names the same (accents, case and punctuation aside), or one the start of the other and at least half of it
/// ("Hazbin Hotel (Original Soundtrack)" and "Hazbin Hotel (Original Soundtrack, Pt. 3) - EP").
fn same(a: &str, b: &str) -> bool {
    let (a, b) = (crate::library::norm(a), crate::library::norm(b));
    !a.is_empty() && !b.is_empty() && (a == b || ((a.starts_with(&b) || b.starts_with(&a)) && a.len().min(b.len()) * 2 >= a.len().max(b.len())))
}
/// A song result for this track: the same title by an artist who is among its artists (rank 0 when it's also on the
/// same album, 1 otherwise).
fn song_match(r: &str, n: &Now) -> Option<u8> {
    let (title, by) = (field(r, "trackName")?, field(r, "artistName")?);
    let (a, b) = (crate::library::norm(&by), crate::library::norm(&n.artist));
    if !same(&title, &n.title) || b.is_empty() || !(a.contains(&b) || b.contains(&a)) { return None; }
    Some(if field(r, "collectionName").map_or(false, |c| same(&c, &n.album)) { 0 } else { 1 })
}
fn album_match(r: &str, album: &str) -> bool { field(r, "collectionName").map_or(false, |c| same(&c, album)) }

/// The iTunes search: the artwork of the best-ranked result `pick` accepts (lowest rank, then the store's order).
/// Some(None) when none is accepted (a wrong cover is worse than the icon), None when the search failed.
fn itunes(term: &str, entity: &str, pick: impl Fn(&str) -> Option<u8>) -> Option<Option<String>> {
    let q: String = term.bytes().map(|b| match b { b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => (b as char).to_string(), b' ' => "+".into(), b => format!("%{b:02X}") }).collect();
    let body = https_get("itunes.apple.com", &format!("/search?term={q}&media=music&entity={entity}&limit=25"))?;
    let body = String::from_utf8_lossy(&body);
    if !body.contains("\"results\"") { return None; }
    let best = body.split("{\"wrapperType\"").skip(1).filter_map(|r| Some((pick(r)?, field(r, "artworkUrl100")?))).min_by_key(|x| x.0);
    Some(best.map(|(_, art)| art.replace("100x100bb", "512x512bb")))
}

/// A string field of a JSON object's text ("key":"value", with its escapes undone).
fn field(obj: &str, key: &str) -> Option<String> {
    let at = obj.find(&format!("\"{key}\":\""))? + key.len() + 4;
    let mut out = String::new();
    let mut it = obj[at..].chars();
    while let Some(c) = it.next() {
        match c {
            '"' => return Some(out),
            '\\' => match it.next()? {
                'u' => { let h: String = it.by_ref().take(4).collect(); out.push(char::from_u32(u32::from_str_radix(&h, 16).ok()?).unwrap_or('\u{FFFD}')); }
                'n' => out.push('\n'), 't' => out.push('\t'), c => out.push(c),
            },
            c => out.push(c),
        }
    }
    None
}

/// An HTTPS GET with Windows' own HTTP client (its proxy settings and certificates): the body, or None.
fn https_get(host: &str, path: &str) -> Option<Vec<u8>> {
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Networking::WinHttp::*;
    unsafe {
        let s = WinHttpOpen(&HSTRING::from("Grovr"), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, PCWSTR::null(), PCWSTR::null(), 0);
        if s.is_null() { return None; }
        let _ = WinHttpSetTimeouts(s, 5000, 5000, 5000, 5000);
        let c = WinHttpConnect(s, &HSTRING::from(host), INTERNET_DEFAULT_HTTPS_PORT, 0);
        let r = if c.is_null() { std::ptr::null_mut() } else { WinHttpOpenRequest(c, &HSTRING::from("GET"), &HSTRING::from(path), PCWSTR::null(), PCWSTR::null(), std::ptr::null(), WINHTTP_FLAG_SECURE) };
        let mut out = Vec::new();
        let ok = !r.is_null() && WinHttpSendRequest(r, None, None, 0, 0, 0).is_ok() && WinHttpReceiveResponse(r, std::ptr::null_mut()).is_ok() && {
            let mut buf = vec![0u8; 16384];
            loop {
                let mut got = 0u32;
                if WinHttpReadData(r, buf.as_mut_ptr() as *mut _, buf.len() as u32, &mut got).is_err() { break false; }
                if got == 0 { break true; }
                out.extend_from_slice(&buf[..got as usize]);
                if out.len() > 4 << 20 { break false; }
            }
        };
        for h in [r, c, s] { if !h.is_null() { let _ = WinHttpCloseHandle(h); } }
        ok.then_some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn commands() {
        let n = Now { title: "A".into(), artist: "Ann \"Q\"".into(), album: "Best".into(), album_artist: String::new(), start_ms: 1000, end_ms: 5000 };
        let c = command(Some(&n), Some("https://x/y.jpg"), 3);
        assert!(c.contains(r#""type":2,"status_display_type":2,"details":"A - Ann \"Q\"","state":"Ann \"Q\"""#), "{c}");
        let solo = Now { artist: String::new(), ..n.clone() };
        assert!(command(Some(&solo), None, 5).contains(r#""details":"A⠀","state":"Unknown artist""#));
        assert!(c.contains(r#""timestamps":{"start":1000,"end":5000}"#));
        assert!(c.contains(r#""assets":{"large_image":"https://x/y.jpg","large_text":"Best"}"#));
        assert!(command(None, None, 4).ends_with(&format!(r#""args":{{"pid":{}}},"nonce":"4"}}"#, std::process::id())));
        assert_eq!(text(&"x".repeat(200)).len(), 130);
    }
    #[test]
    fn fields() {
        let r = r#"{"wrapperType":"collection","collectionName":"Caf\u00e9 \"Live\"","artworkUrl100":"https:\/\/a\/100x100bb.jpg"}"#;
        assert_eq!(field(r, "collectionName").as_deref(), Some("Café \"Live\""));
        assert_eq!(field(r, "artworkUrl100").as_deref(), Some("https://a/100x100bb.jpg"));
    }
    /// Against the Discord running on this PC: DISCORD_LIVE="title|artist|album|seconds" shows that for 20 s, then
    /// clears it (`cargo test --release discord::tests::live -- --ignored --nocapture`).
    #[test]
    #[ignore]
    fn live() {
        let v = std::env::var("DISCORD_LIVE").unwrap_or_default();
        let p: Vec<&str> = v.split('|').collect();
        let [title, artist, album, secs] = p[..] else { panic!("DISCORD_LIVE=title|artist|album|seconds") };
        let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
        let n = Now { title: title.into(), artist: artist.into(), album: album.into(), album_artist: String::new(), start_ms: now_ms - 30_000, end_ms: now_ms - 30_000 + secs.parse::<i64>().unwrap() * 1000 };
        let cover = cover_for(&mut HashMap::new(), &n);
        eprintln!("cover: {cover:?}");
        let mut pipe = connect().expect("Discord isn't running (no pipe took the handshake)");
        frame(&mut pipe, 1, &command(Some(&n), cover.as_deref(), 1)).expect("SET_ACTIVITY");
        std::thread::sleep(Duration::from_secs(20));
        frame(&mut pipe, 1, &command(None, None, 2)).expect("clear");
    }
}
