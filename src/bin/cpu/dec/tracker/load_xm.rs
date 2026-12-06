//! FastTracker 2 XM loader: packed patterns, instruments with envelopes and auto-vibrato, delta-coded 8/16-bit samples.
use super::load_mod::mod_cmd;
use super::song::*;

fn xm_fx(fx: u8, p: u8) -> (Cmd, u8) {
    match fx {
        0..=0xF => mod_cmd(fx, p, true),
        16 => (Cmd::GlobalVol, p),
        17 => (Cmd::GlobalVolSlide, p),
        20 => (Cmd::KeyOff, p),
        21 => (Cmd::EnvPos, p),
        25 => (Cmd::PanSlide, p),
        27 => (Cmd::Retrig, p),
        29 => (Cmd::Tremor, p),
        33 => match p >> 4 { 1 | 2 => (Cmd::XFinePorta, p), _ => (Cmd::None, 0) },
        _ => (Cmd::None, 0),
    }
}

fn xm_vol(v: u8) -> (VCmd, u8) {
    match v {
        0x10..=0x50 => (VCmd::Volume, v - 0x10),
        0x60..=0x6F => (VCmd::VolDown, v & 15),
        0x70..=0x7F => (VCmd::VolUp, v & 15),
        0x80..=0x8F => (VCmd::FineVolDown, v & 15),
        0x90..=0x9F => (VCmd::FineVolUp, v & 15),
        0xA0..=0xAF => (VCmd::VibSpeed, v & 15),
        0xB0..=0xBF => (VCmd::VibDepth, v & 15),
        0xC0..=0xCF => (VCmd::Pan, (v & 15) * 4),
        0xD0..=0xDF => (VCmd::PanLeft, v & 15),
        0xE0..=0xEF => (VCmd::PanRight, v & 15),
        0xF0..=0xFF => (VCmd::TonePorta, v & 15),
        _ => (VCmd::None, 0),
    }
}

fn env(r: &Rd, o: usize, n: u8, sus: u8, lb: u8, le: u8, ty: u8, pan: bool) -> Env {
    let n = (n as usize).min(12);
    let mut e = Env::default();
    for i in 0..n {
        let t = r.u16le(o + i * 4);
        let v = r.u16le(o + i * 4 + 2).min(64) as i16;
        e.pts.push((t, if pan { v - 32 } else { v }));
    }
    // ticks must not go backwards
    for i in 1..e.pts.len() { if e.pts[i].0 < e.pts[i - 1].0 { e.pts[i].0 = e.pts[i - 1].0; } }
    e.on = ty & 1 != 0 && !e.pts.is_empty();
    e.sus_on = ty & 2 != 0;
    e.loop_on = ty & 4 != 0;
    let last = e.pts.len().saturating_sub(1);
    e.sb = (sus as usize).min(last);
    e.se = e.sb;
    e.lb = (lb as usize).min(last);
    e.le = (le as usize).min(last);
    if e.lb > e.le { e.loop_on = false; }
    e
}

pub fn load_xm(d: &[u8]) -> Option<Song> {
    let r = Rd { d };
    if d.len() < 80 || r.bytes(0, 17) != b"Extended Module: " { return None; }
    let mut song = Song::new(Kind::Xm);
    song.title = r.text(17, 20);
    let tracker = r.text(38, 20);
    song.ft2 = tracker.starts_with("FastTracker v2.00") || tracker.starts_with("FastTracker v 2.00");
    let hsize = r.u32le(60) as usize;
    let songlen = (r.u16le(64) as usize).min(256);
    song.restart = r.u16le(66) as usize;
    let chans = r.u16le(68) as usize;
    let npat = r.u16le(70) as usize;
    let nins = r.u16le(72) as usize;
    let flags = r.u16le(74);
    if chans == 0 || chans > 64 || npat > 256 || nins > 256 { return None; }
    song.chans = chans;
    song.linear = flags & 1 != 0;
    song.speed = (r.u16le(76) as u32).clamp(1, 31);
    song.tempo = (r.u16le(78) as u32).clamp(32, 999);
    song.orders = r.bytes(80, songlen).iter().map(|&o| o as u16).collect();
    let mut at = 60 + hsize;
    // patterns
    for _ in 0..npat {
        let plen = r.u32le(at) as usize;
        let rows = r.u16le(at + 5) as usize;
        let psize = r.u16le(at + 7) as usize;
        let rows = if rows == 0 || rows > 1024 { 64 } else { rows };
        let mut cells = vec![Cell::default(); rows * chans];
        let mut o = at + plen.max(9);
        let end = (o + psize).min(d.len());
        if psize > 0 {
            'rows: for row in 0..rows {
                for c in 0..chans {
                    if o >= end { break 'rows; }
                    let b = r.u8(o);
                    let (mut n, mut i, mut v, mut f, mut p) = (0u8, 0u8, 0u8, 0u8, 0u8);
                    if b & 0x80 != 0 {
                        o += 1;
                        if b & 1 != 0 { n = r.u8(o); o += 1; }
                        if b & 2 != 0 { i = r.u8(o); o += 1; }
                        if b & 4 != 0 { v = r.u8(o); o += 1; }
                        if b & 8 != 0 { f = r.u8(o); o += 1; }
                        if b & 16 != 0 { p = r.u8(o); o += 1; }
                    } else {
                        n = b; i = r.u8(o + 1); v = r.u8(o + 2); f = r.u8(o + 3); p = r.u8(o + 4);
                        o += 5;
                    }
                    let note = match n { 1..=96 => n + 12, 97 => NOTE_OFF, _ => 0 };
                    let (vcmd, vol) = xm_vol(v);
                    let (cmd, param) = xm_fx(f, p);
                    cells[row * chans + c] = Cell { note, ins: i, vcmd, vol, cmd, param };
                }
            }
        }
        song.patterns.push(Pattern { rows, cells });
        at += plen.max(9) + psize;
        if at > d.len() { break; }
    }
    // instruments
    song.instruments.push(Instrument::default());
    for _ in 0..nins {
        if at + 29 > d.len() { song.instruments.push(Instrument::default()); continue; }
        let isize = r.u32le(at) as usize;
        let ns = r.u16le(at + 27) as usize;
        let mut ins = Instrument::default();
        let first = song.samples.len();
        if ns > 0 && ns <= 256 {
            let o = at;
            let shsize = r.u32le(o + 29) as usize;
            for k in 0..96 {
                let sm = r.u8(o + 33 + k) as usize;
                let note = (k + 13) as u8;
                ins.keymap[(note - 1) as usize] = (note, if sm < ns { (first + sm) as u16 } else { 0 });
            }
            for k in 0..120 { if ins.keymap[k].0 == 0 { ins.keymap[k] = ((k + 1) as u8, 0); } }
            let nv = r.u8(o + 225);
            let np = r.u8(o + 226);
            ins.venv = env(&r, o + 129, nv, r.u8(o + 227), r.u8(o + 228), r.u8(o + 229), r.u8(o + 233), false);
            ins.penv = env(&r, o + 177, np, r.u8(o + 230), r.u8(o + 231), r.u8(o + 232), r.u8(o + 234), true);
            let vib = (r.u8(o + 235), r.u8(o + 236), r.u8(o + 237), r.u8(o + 238));
            ins.fadeout = r.u16le(o + 239) as u32 * 2;
            at += isize.max(29);
            let shsize = if shsize == 0 { 40 } else { shsize };
            // sample headers, then their data
            let mut hdrs = Vec::new();
            for _ in 0..ns {
                hdrs.push(at);
                at += shsize;
            }
            for h in hdrs {
                let mut len = r.u32le(h) as usize;
                let mut ls = r.u32le(h + 4) as usize;
                let mut ll = r.u32le(h + 8) as usize;
                let mut s = Sample::default();
                s.vol = r.u8(h + 12).min(64) as u16;
                s.finetune = r.u8(h + 13) as i8 as i32;
                let ty = r.u8(h + 14);
                s.pan = Some(r.u8(h + 15) as u16);
                s.relnote = r.u8(h + 16) as i8 as i32;
                s.gvol = 64;
                s.c5 = 8363;
                s.vib = vib;
                let w16 = ty & 16 != 0;
                let bytes = len.min(d.len().saturating_sub(at));
                let raw = r.bytes(at, bytes);
                at += len;
                if w16 { len /= 2; ls /= 2; ll /= 2; }
                let mut v = Vec::with_capacity(len);
                if w16 {
                    let mut acc = 0i16;
                    for c in raw.chunks_exact(2) { acc = acc.wrapping_add(i16::from_le_bytes([c[0], c[1]])); v.push(acc as f32 / 32768.0); }
                } else {
                    let mut acc = 0i8;
                    for &b in raw { acc = acc.wrapping_add(b as i8); v.push(acc as f32 / 128.0); }
                }
                s.set_mono(v);
                if ty & 3 != 0 && ll > 0 {
                    s.loop_on = true;
                    s.pingpong = ty & 3 == 2;
                    s.ls = ls;
                    s.le = ls + ll;
                }
                s.sanitize();
                song.samples.push(s);
            }
        } else {
            at += isize.max(29);
        }
        song.instruments.push(ins);
    }
    song.chan_pan = vec![128; chans];
    song.chan_vol = vec![64; chans];
    song.chan_surround = vec![false; chans];
    song.gvol = 128;
    Some(song)
}
