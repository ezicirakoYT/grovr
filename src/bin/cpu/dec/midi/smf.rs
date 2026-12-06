//! Standard MIDI Files: the "MThd" header then "MTrk" chunks of delta-timed events (running status, SysEx, meta
//! events). Format 0 is one track, format 1 several tracks played together, format 2 independent songs (we play
//! track 0). Time is either ticks per quarter note (scaled by the tempo map, which may change mid-song) or SMPTE
//! frames × ticks per frame (absolute; tempo events don't apply). A RIFF "RMID" file wraps an SMF in a "data" chunk.
//! Everything is turned into one list of channel / SysEx events stamped with their output frame (at 44.1 kHz),
//! so the synthesizer never sees ticks.
use super::RATE;

/// One event for the synthesizer: a channel message (status, data1, data2) or a SysEx body (`sx` indexes
/// `Song::sysex`, status 0xF0).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ev { pub frame: u64, pub st: u8, pub a: u8, pub b: u8, pub sx: u32 }

#[derive(Default, Debug)]
pub struct Song {
    pub events: Vec<Ev>,
    pub sysex: Vec<Vec<u8>>,
    /// The frame just after the last event (where the release tail starts).
    pub end: u64,
    pub title: String,
    pub copyright: String,
}

/// Longest song we render (anything past it is a corrupt delta time, not music).
const MAX_SECS: f64 = 2.0 * 3600.0;
/// A silence this long between events is a corrupt delta time too: the song ends before it.
const MAX_GAP: u64 = 5 * 60 * RATE as u64;
/// Most events kept (a 1 MB file holds at most ~350k; this bounds memory on garbage).
const MAX_EVENTS: usize = 4_000_000;

fn be32(d: &[u8], o: usize) -> Option<u32> { d.get(o..o + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]])) }
fn le32(d: &[u8], o: usize) -> Option<u32> { d.get(o..o + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])) }

/// The SMF bytes inside a file: plain "MThd…", or the "data" chunk of a RIFF RMID (also its INFO title / artist).
pub fn unwrap(d: &[u8]) -> Option<(&[u8], String, String)> {
    if d.starts_with(b"MThd") { return Some((d, String::new(), String::new())); }
    if d.len() >= 12 && &d[0..4] == b"RIFF" && &d[8..12] == b"RMID" {
        let (mut smf, mut name, mut art) = (None, String::new(), String::new());
        let mut o = 12usize;
        while o + 8 <= d.len() {
            let id = &d[o..o + 4];
            let sz = le32(d, o + 4)? as usize;
            let body = &d[o + 8..(o + 8).saturating_add(sz).min(d.len())];
            if id == b"data" && smf.is_none() { smf = Some(body); }
            if id == b"LIST" && body.len() >= 4 && &body[0..4] == b"INFO" {
                let mut p = 4usize;
                while p + 8 <= body.len() {
                    let sid = &body[p..p + 4];
                    let ssz = le32(body, p + 4).unwrap_or(0) as usize;
                    let sb = &body[p + 8..(p + 8).saturating_add(ssz).min(body.len())];
                    if sid == b"INAM" { name = text(sb); }
                    if sid == b"IART" { art = text(sb); }
                    p = p.saturating_add(8 + ssz + (ssz & 1));
                }
            }
            o = o.saturating_add(8 + sz + (sz & 1));
        }
        let s = smf?;
        // the SMF may not start the chunk exactly (some writers pad): look a little way in
        let at = s.windows(4).take(64).position(|w| w == b"MThd")?;
        return Some((&s[at..], name, art));
    }
    // a few bytes of junk (a MacBinary header, say) before the SMF
    let at = d.windows(4).take(256).position(|w| w == b"MThd")?;
    Some((&d[at..], String::new(), String::new()))
}

/// Meta text: UTF-8 when it is, else Latin-1; trimmed of spaces and NULs.
pub fn text(b: &[u8]) -> String {
    let s = match std::str::from_utf8(b) { Ok(s) => s.to_string(), Err(_) => b.iter().map(|&c| c as char).collect() };
    s.trim_matches(|c: char| c.is_whitespace() || c == '\0' || c.is_control()).to_string()
}

/// A raw event in ticks, before the tempo map turns it into frames.
struct Raw { tick: u64, st: u8, a: u8, b: u8, sx: u32 }

/// Reads one track's events. Tempo changes go to `tempos` as (tick, µs per quarter note).
fn track(d: &[u8], raws: &mut Vec<Raw>, sysex: &mut Vec<Vec<u8>>, tempos: &mut Vec<(u64, u32)>, name: &mut Option<String>, copy: &mut Option<String>, max_tick: &mut u64) {
    let mut p = 0usize;
    let mut tick = 0u64;
    let mut run = 0u8;
    let var = |p: &mut usize| -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..4 {
            let b = *d.get(*p)?;
            *p += 1;
            v = (v << 7) | (b & 0x7F) as u32;
            if b & 0x80 == 0 { return Some(v); }
        }
        Some(v)
    };
    while p < d.len() {
        let Some(dt) = var(&mut p) else { break };
        tick += dt as u64;
        let Some(&s) = d.get(p) else { break };
        let st = if s & 0x80 != 0 { p += 1; s } else { run };
        match st {
            0x80..=0xEF => {
                if st < 0xF0 { run = st; }
                let n = if matches!(st & 0xF0, 0xC0 | 0xD0) { 1 } else { 2 };
                let Some(bytes) = d.get(p..p + n) else { break };
                p += n;
                let (a, b) = (bytes[0] & 0x7F, if n == 2 { bytes[1] & 0x7F } else { 0 });
                if raws.len() < MAX_EVENTS { raws.push(Raw { tick, st, a, b, sx: 0 }); }
                *max_tick = (*max_tick).max(tick);
            }
            0xF0 | 0xF7 => {
                // SysEx (F7: a continuation / escape packet; only whole F0 messages are acted on)
                run = 0;
                let Some(len) = var(&mut p) else { break };
                let end = p.saturating_add(len as usize).min(d.len());
                if st == 0xF0 && raws.len() < MAX_EVENTS && sysex.len() < 100_000 {
                    sysex.push(d[p..end].to_vec());
                    raws.push(Raw { tick, st: 0xF0, a: 0, b: 0, sx: (sysex.len() - 1) as u32 });
                }
                *max_tick = (*max_tick).max(tick);
                p = end;
            }
            0xFF => {
                run = 0;
                let Some(&ty) = d.get(p) else { break };
                p += 1;
                let Some(len) = var(&mut p) else { break };
                let end = p.saturating_add(len as usize).min(d.len());
                let body = &d[p..end];
                match ty {
                    0x2F => { *max_tick = (*max_tick).max(tick); break; }
                    0x51 if body.len() >= 3 => {
                        let us = (body[0] as u32) << 16 | (body[1] as u32) << 8 | body[2] as u32;
                        if us > 0 { tempos.push((tick, us)); }
                    }
                    0x03 if name.is_none() => { let t = text(body); if !t.is_empty() { *name = Some(t); } }
                    0x02 if copy.is_none() => { let t = text(body); if !t.is_empty() { *copy = Some(t); } }
                    _ => {}
                }
                p = end;
            }
            // system common / real-time bytes don't belong in a file: skip them (with their data bytes)
            0xF1 | 0xF3 => { p += 1; }
            0xF2 => { p += 2; }
            0xF4..=0xFE => {}
            // a data byte with no running status: garbage, skip it
            _ => { p += 1; }
        }
    }
}

/// Parses an SMF (or RMID) into events stamped with output frames.
pub fn parse(file: &[u8]) -> Result<Song, String> {
    let (d, info_name, info_art) = unwrap(file).ok_or("not a MIDI file")?;
    let hlen = be32(d, 4).ok_or("truncated MIDI header")? as usize;
    if hlen < 6 || d.len() < 14 { return Err("bad MIDI header".into()); }
    let format = u16::from_be_bytes([d[8], d[9]]);
    let ntracks = u16::from_be_bytes([d[10], d[11]]) as usize;
    let div = u16::from_be_bytes([d[12], d[13]]);
    if format > 2 { return Err(format!("unsupported MIDI format {format}")); }
    // ticks → seconds: SMPTE time is fixed, PPQ time follows the tempo map
    let smpte = div & 0x8000 != 0;
    let (ppq, smpte_tps) = if smpte {
        let fps = match (-((div >> 8) as u8 as i8)) as i32 { 29 => 29.97, f if f > 0 => f as f64, _ => 30.0 };
        let tpf = (div & 0xFF).max(1) as f64;
        (0u32, fps * tpf)
    } else {
        (div.max(1) as u32, 0.0)
    };
    let mut raws: Vec<Raw> = Vec::new();
    let mut sysex = Vec::new();
    let mut tempos: Vec<(u64, u32)> = Vec::new();
    let (mut name0, mut copy) = (None, None);
    let mut max_tick = 0u64;
    let mut o = 8 + hlen;
    let mut ti = 0usize;
    // walk the chunks: "MTrk" ones are tracks (others skipped); a declared length past the end is clamped
    while o + 8 <= d.len() && ti < ntracks.max(1).min(65535) {
        let id = &d[o..o + 4];
        let len = be32(d, o + 4).unwrap_or(0) as usize;
        let body = &d[o + 8..(o + 8).saturating_add(len).min(d.len())];
        if id == b"MTrk" {
            if format != 2 || ti == 0 {
                let mut name = None;
                track(body, &mut raws, &mut sysex, &mut tempos, &mut name, &mut copy, &mut max_tick);
                if ti == 0 { name0 = name; }
            }
            ti += 1;
        } else if !id.iter().all(|c| c.is_ascii_graphic() || *c == b' ') {
            break; // not a chunk header: the file is corrupt from here
        }
        o = o.saturating_add(8 + len);
    }
    if ti == 0 { return Err("MIDI file has no tracks".into()); }
    raws.sort_by_key(|r| r.tick); // stable: same-tick events keep track order, then file order
    tempos.sort_by_key(|t| t.0);
    // the tempo map, walked alongside the events
    let mut events = Vec::with_capacity(raws.len());
    let mut ti = 0usize;
    let (mut seg_tick, mut seg_secs, mut us) = (0u64, 0.0f64, 500_000u32);
    let secs_at = |tick: u64, seg_tick: u64, seg_secs: f64, us: u32| -> f64 {
        if smpte { tick as f64 / smpte_tps } else { seg_secs + (tick - seg_tick) as f64 * us as f64 / (ppq as f64 * 1e6) }
    };
    let advance = |tick: u64, ti: &mut usize, seg_tick: &mut u64, seg_secs: &mut f64, us: &mut u32| {
        while *ti < tempos.len() && tempos[*ti].0 <= tick {
            let (tt, nu) = tempos[*ti];
            *seg_secs = secs_at(tt, *seg_tick, *seg_secs, *us);
            *seg_tick = tt;
            *us = nu;
            *ti += 1;
        }
    };
    for r in &raws {
        advance(r.tick, &mut ti, &mut seg_tick, &mut seg_secs, &mut us);
        let s = secs_at(r.tick, seg_tick, seg_secs, us);
        if s > MAX_SECS { break; }
        events.push(Ev { frame: (s * RATE as f64).round() as u64, st: r.st, a: r.a, b: r.b, sx: r.sx });
    }
    let mut prev = 0;
    if let Some(i) = events.iter().position(|e| { let gap = e.frame - prev > MAX_GAP; prev = e.frame; gap }) { events.truncate(i); }
    let last = events.last().map_or(0, |e| e.frame);
    // the end-of-track time counts too when it is close after the last note (a closing rest), not when absurd
    advance(max_tick, &mut ti, &mut seg_tick, &mut seg_secs, &mut us);
    let eot = (secs_at(max_tick, seg_tick, seg_secs, us).min(MAX_SECS) * RATE as f64).round() as u64;
    let end = if eot > last && eot - last <= 4 * RATE as u64 { eot } else { last };
    debug_assert!(end <= (MAX_SECS * RATE as f64) as u64 + 1);
    let title = if !info_name.is_empty() { info_name } else { name0.unwrap_or_default() };
    let copyright = if !info_art.is_empty() { info_art } else { copy.unwrap_or_default() };
    Ok(Song { events, sysex, end, title, copyright })
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A tiny SMF writer for tests: tracks of (delta, bytes) with an end-of-track appended.
    pub fn smf(format: u16, div: u16, tracks: &[Vec<(u32, Vec<u8>)>]) -> Vec<u8> {
        let mut d = b"MThd".to_vec();
        d.extend(6u32.to_be_bytes());
        d.extend(format.to_be_bytes());
        d.extend((tracks.len() as u16).to_be_bytes());
        d.extend(div.to_be_bytes());
        for t in tracks {
            let mut b = Vec::new();
            for (dt, ev) in t.iter().chain(std::iter::once(&(0, vec![0xFF, 0x2F, 0]))) {
                vlq(&mut b, *dt);
                b.extend(ev);
            }
            d.extend(b"MTrk");
            d.extend((b.len() as u32).to_be_bytes());
            d.extend(b);
        }
        d
    }
    pub fn vlq(b: &mut Vec<u8>, v: u32) {
        let mut s = [0u8; 5];
        let mut n = 0;
        let mut x = v;
        loop { s[n] = (x & 0x7F) as u8; n += 1; x >>= 7; if x == 0 { break; } }
        for i in (0..n).rev() { b.push(s[i] | if i > 0 { 0x80 } else { 0 }); }
    }
    pub fn tempo(us: u32) -> Vec<u8> { vec![0xFF, 0x51, 3, (us >> 16) as u8, (us >> 8) as u8, us as u8] }

    #[test]
    fn tempo_map_and_running_status() {
        // 480 ppq; 120 bpm for a beat, then 60 bpm; running status note-ons (velocity 0 = off)
        let t0 = vec![(0, tempo(500_000)), (480, tempo(1_000_000))];
        let t1 = vec![(0, vec![0x90, 60, 100]), (480, vec![60, 0]), (0, vec![62, 100]), (480, vec![62, 0])];
        let s = parse(&smf(1, 480, &[t0, t1])).unwrap();
        let on: Vec<u64> = s.events.iter().filter(|e| e.st == 0x90).map(|e| e.frame).collect();
        assert_eq!(on, vec![0, 22050, 22050, 66150]);
        assert_eq!(s.end, 66150);
    }

    #[test]
    fn absurd_gaps_end_the_song() {
        // a corrupt delta time (an hour at 120 bpm) after the first note: the song is just that note
        let t = vec![(0, vec![0x90, 60, 100]), (96, vec![0x80, 60, 0]), (0x0FFF_FFFF, vec![0x90, 62, 100]), (96, vec![0x80, 62, 0])];
        let s = parse(&smf(0, 96, &[t])).unwrap();
        assert_eq!(s.events.len(), 2);
        assert_eq!(s.end, 22050);
    }

    #[test]
    fn smpte_division() {
        // 25 fps × 40 ticks = 1000 ticks / s; tempo is ignored
        let t = vec![(0, tempo(250_000)), (500, vec![0x90, 60, 100]), (1500, vec![0x80, 60, 0])];
        let s = parse(&smf(0, ((-25i8 as u8 as u16) << 8) | 40, &[t])).unwrap();
        let f: Vec<u64> = s.events.iter().map(|e| e.frame).collect();
        assert_eq!(f, vec![22050, 88200]);
    }

    #[test]
    fn format2_plays_track0() {
        let a = vec![(0, vec![0xFF, 3, 3, b'A', b'b', b'c']), (0, vec![0x90, 60, 100]), (96, vec![0x80, 60, 0])];
        let b = vec![(0, vec![0x90, 70, 100]), (960, vec![0x80, 70, 0])];
        let s = parse(&smf(2, 96, &[a, b])).unwrap();
        assert_eq!(s.events.len(), 2);
        assert_eq!(s.title, "Abc");
    }

    #[test]
    fn rmid_and_junk() {
        let m = smf(0, 96, &[vec![(0, vec![0x90, 60, 100]), (96, vec![0x80, 60, 0])]]);
        let mut r = b"RIFF".to_vec();
        r.extend(((m.len() + 12) as u32).to_le_bytes());
        r.extend(b"RMIDdata");
        r.extend((m.len() as u32).to_le_bytes());
        r.extend(&m);
        assert_eq!(parse(&r).unwrap().events.len(), 2);
        assert!(parse(b"RIFF\0\0\0\0RMID").is_err());
        assert!(parse(&[0xFF, 0xF3, 0x50, 0xCC]).is_err());
        // every truncation and some bit flips parse without panicking
        for n in 0..m.len() { let _ = parse(&m[..n]); }
        let mut x = 7u32;
        for _ in 0..2000 {
            let mut c = m.clone();
            for _ in 0..3 { x ^= x << 13; x ^= x >> 17; x ^= x << 5; let i = x as usize % c.len(); c[i] = (x >> 8) as u8; }
            let _ = parse(&c);
        }
    }
}
