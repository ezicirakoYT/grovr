//! Impulse Tracker IT (and OpenMPT's MPTM, read as IT) loader: instruments (new and old format), samples
//! (8/16-bit, signed/unsigned, stereo, IT2.14 / IT2.15 compressed), packed patterns, embedded MIDI macros.
use super::load_mod::s3m_cmd;
use super::play::Midi;
use super::song::*;

/// LSB-first bit reader over one compressed block.
struct Bits<'a> { d: &'a [u8], pos: usize, bit: u32 }
impl<'a> Bits<'a> {
    fn get(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        for i in 0..n {
            let b = *self.d.get(self.pos)?;
            v |= (((b >> self.bit) & 1) as u32) << i;
            self.bit += 1;
            if self.bit == 8 { self.bit = 0; self.pos += 1; }
        }
        Some(v)
    }
}

/// IT2.14 / 2.15 sample decompression (one channel); returns the samples and the bytes used.
pub(super) fn it_decompress(d: &[u8], n: usize, w16: bool, it215: bool) -> (Vec<f32>, usize) {
    // (capacity from what the data could hold: a corrupt length mustn't allocate gigabytes)
    let mut out = Vec::with_capacity(n.min(d.len().saturating_mul(8)));
    let mut at = 0usize;
    let block_len = if w16 { 0x4000 } else { 0x8000 };
    let (fullw, bits_w) = if w16 { (17u32, 4u32) } else { (9u32, 3u32) };
    while out.len() < n {
        if at + 2 > d.len() { break; }
        let clen = u16::from_le_bytes([d[at], d[at + 1]]) as usize;
        at += 2;
        let end = (at + clen).min(d.len());
        let mut b = Bits { d: &d[at..end], pos: 0, bit: 0 };
        at = end;
        let todo = (n - out.len()).min(block_len);
        let mut width = fullw;
        let (mut d1, mut d2) = (0i32, 0i32);
        let mut got = 0;
        while got < todo {
            let Some(mut v) = b.get(width) else { break };
            if width < 7 {
                if v == 1 << (width - 1) {
                    let Some(nv) = b.get(bits_w) else { break };
                    let nv = nv + 1;
                    width = if nv < width { nv } else { nv + 1 };
                    continue;
                }
            } else if width < fullw {
                let border = if w16 { (0xFFFFu32 >> (17 - width)) - 8 } else { (0xFFu32 >> (9 - width)) - 4 };
                if v > border && v <= border + if w16 { 16 } else { 8 } {
                    v -= border;
                    width = if v < width { v } else { v + 1 };
                    continue;
                }
            } else if width == fullw {
                if v & (1 << (fullw - 1)) != 0 {
                    width = (v + 1) & 0xFF;
                    if width == 0 || width > fullw { break; }
                    continue;
                }
            } else {
                break;
            }
            // sign-extend the value from its width
            let val: i32 = if w16 {
                let sh = 32 - width.min(16);
                ((v << sh) as i32) >> sh
            } else {
                let sh = 32 - width.min(8);
                ((v << sh) as i32) >> sh
            };
            d1 = d1.wrapping_add(val);
            d2 = d2.wrapping_add(d1);
            let s = if it215 { d2 } else { d1 };
            out.push(if w16 { s as i16 as f32 / 32768.0 } else { s as i8 as f32 / 128.0 });
            got += 1;
        }
        if got < todo && at >= d.len() {
            // the data ends inside this block: silence for the rest of it, and the sample ends there
            out.resize(out.len() + (todo - got), 0.0);
            break;
        }
    }
    out.truncate(n);
    (out, at)
}

fn it_env(r: &Rd, o: usize, pan: bool) -> Env {
    let fl = r.u8(o);
    let n = (r.u8(o + 1) as usize).min(25);
    let mut e = Env::default();
    for i in 0..n {
        let v = r.u8(o + 6 + i * 3) as i8 as i16;
        let t = r.u16le(o + 7 + i * 3);
        e.pts.push((t, if pan { v.clamp(-32, 32) } else { v.clamp(0, 64) }));
    }
    for i in 1..e.pts.len() { if e.pts[i].0 < e.pts[i - 1].0 { e.pts[i].0 = e.pts[i - 1].0; } }
    let last = e.pts.len().saturating_sub(1);
    e.on = fl & 1 != 0 && !e.pts.is_empty();
    e.loop_on = fl & 2 != 0;
    e.sus_on = fl & 4 != 0;
    e.carry = fl & 8 != 0;
    e.filter = fl & 0x80 != 0;
    e.lb = (r.u8(o + 2) as usize).min(last);
    e.le = (r.u8(o + 3) as usize).min(last);
    e.sb = (r.u8(o + 4) as usize).min(last);
    e.se = (r.u8(o + 5) as usize).min(last);
    if e.lb > e.le { e.loop_on = false; }
    if e.sb > e.se { e.sus_on = false; }
    e
}

fn it_vol(v: u8) -> (VCmd, u8) {
    match v {
        0..=64 => (VCmd::Volume, v),
        65..=74 => (VCmd::FineVolUp, v - 65),
        75..=84 => (VCmd::FineVolDown, v - 75),
        85..=94 => (VCmd::VolUp, v - 85),
        95..=104 => (VCmd::VolDown, v - 95),
        105..=114 => (VCmd::PortaDown, v - 105),
        115..=124 => (VCmd::PortaUp, v - 115),
        128..=192 => (VCmd::Pan, v - 128),
        193..=202 => (VCmd::TonePorta, v - 193),
        203..=212 => (VCmd::VibDepth, v - 203),
        _ => (VCmd::None, 0),
    }
}

pub fn load_it(d: &[u8]) -> Option<(Song, Midi)> {
    let r = Rd { d };
    if d.len() < 0xC0 || r.bytes(0, 4) != b"IMPM" { return None; }
    let mut song = Song::new(Kind::It);
    song.title = r.text(4, 26);
    let ordnum = r.u16le(0x20) as usize;
    let insnum = r.u16le(0x22) as usize;
    let smpnum = r.u16le(0x24) as usize;
    let patnum = r.u16le(0x26) as usize;
    song.cwtv = r.u16le(0x28);
    song.cmwt = r.u16le(0x2A);
    let flags = r.u16le(0x2C);
    let special = r.u16le(0x2E);
    song.gvol = r.u8(0x30).min(128) as u32;
    song.mixvol = r.u8(0x31).min(128) as u32;
    song.speed = if r.u8(0x32) == 0 { 6 } else { r.u8(0x32) as u32 };
    song.tempo = if r.u8(0x33) < 32 { 125 } else { r.u8(0x33) as u32 };
    song.linear = flags & 8 != 0;
    song.old_fx = flags & 16 != 0;
    song.compat_gxx = flags & 32 != 0;
    song.mptm = song.cwtv == 0x0889 || (song.cwtv >> 12) == 5 || r.bytes(d.len().saturating_sub(4), 4) == b"tpm.";
    let stereo = flags & 1 != 0;
    let use_ins = flags & 4 != 0;
    let mut pans = Vec::new();
    let mut vols = Vec::new();
    let mut surr = Vec::new();
    let mut mute = Vec::new();
    for i in 0..64 {
        let p = r.u8(0x40 + i);
        let v = r.u8(0x80 + i).min(64);
        mute.push(p & 0x80 != 0);
        let p = p & 0x7F;
        surr.push(p == 100);
        pans.push(if !stereo || p == 100 { 128 } else { (p.min(64) as u16) * 4 });
        vols.push(v as u16);
    }
    let mut at = 0xC0;
    let ords = r.bytes(at, ordnum).to_vec();
    at += ordnum;
    let ins_ptr: Vec<usize> = (0..insnum).map(|i| r.u32le(at + i * 4) as usize).collect();
    at += insnum * 4;
    let smp_ptr: Vec<usize> = (0..smpnum).map(|i| r.u32le(at + i * 4) as usize).collect();
    at += smpnum * 4;
    let pat_ptr: Vec<usize> = (0..patnum).map(|i| r.u32le(at + i * 4) as usize).collect();
    at += patnum * 4;
    // MIDI macros
    let mut midi = Midi::default_it();
    if special & 2 != 0 {
        let n = r.u16le(at) as usize;
        at += 2 + n * 8;
    }
    if special & 8 != 0 && at + 4896 <= d.len() {
        let s = |o: usize| r.text(o, 32);
        for i in 0..16 { midi.sfx[i] = Midi::parse(&s(at + 9 * 32 + i * 32)); }
        for i in 0..128 { midi.zxx[i] = Midi::parse(&s(at + 25 * 32 + i * 32)); }
    }
    song.orders = ords.iter().map(|&o| match o { 255 => 0xFFFF, 254 => 0xFFFE, o => o as u16 }).collect();
    // samples
    for &p in &smp_ptr {
        let mut s = Sample::default();
        if r.bytes(p, 4) == b"IMPS" {
            s.gvol = r.u8(p + 0x11).min(64) as u16;
            let fl = r.u8(p + 0x12);
            s.vol = r.u8(p + 0x13).min(64) as u16;
            let cvt = r.u8(p + 0x2E);
            let dfp = r.u8(p + 0x2F);
            if dfp & 0x80 != 0 { s.pan = Some(((dfp & 0x7F).min(64) as u16) * 4); }
            let len = (r.u32le(p + 0x30) as usize).min(1 << 26);
            s.ls = r.u32le(p + 0x34) as usize;
            s.le = r.u32le(p + 0x38) as usize;
            s.c5 = r.u32le(p + 0x3C).min(9_999_999);
            if s.c5 == 0 { s.c5 = 8363; }
            s.ss = r.u32le(p + 0x40) as usize;
            s.se = r.u32le(p + 0x44) as usize;
            let sp = r.u32le(p + 0x48) as usize;
            s.vib = (r.u8(p + 0x4F) & 3, r.u8(p + 0x4E), r.u8(p + 0x4D).min(64), r.u8(p + 0x4C).min(64));
            s.loop_on = fl & 0x10 != 0;
            s.sus_on = fl & 0x20 != 0;
            s.pingpong = fl & 0x40 != 0;
            s.sus_pingpong = fl & 0x80 != 0;
            if fl & 1 != 0 && len > 0 && sp < d.len() {
                let w16 = fl & 2 != 0;
                let st = fl & 4 != 0;
                let signed = cvt & 1 != 0;
                let chans: Vec<Vec<f32>> = if fl & 8 != 0 {
                    let mut o = sp;
                    let mut v = Vec::new();
                    for _ in 0..if st { 2 } else { 1 } {
                        let (x, used) = it_decompress(r.bytes(o, d.len()), len, w16, cvt & 4 != 0);
                        o += used;
                        v.push(x);
                    }
                    v
                } else {
                    let bps = if w16 { 2 } else { 1 };
                    let mut v = Vec::new();
                    for c in 0..if st { 2 } else { 1 } {
                        let raw = r.bytes(sp + c * len * bps, len * bps);
                        let x: Vec<f32> = if w16 {
                            raw.chunks_exact(2).map(|b| { let u = u16::from_le_bytes([b[0], b[1]]); if signed { u as i16 as f32 / 32768.0 } else { (u as i32 - 32768) as f32 / 32768.0 } }).collect()
                        } else {
                            raw.iter().map(|&b| if signed { b as i8 as f32 / 128.0 } else { (b as i32 - 128) as f32 / 128.0 }).collect()
                        };
                        v.push(x);
                    }
                    v
                };
                if st && chans.len() == 2 {
                    let mut it = chans.into_iter();
                    let (l, rr) = (it.next().unwrap_or_default(), it.next().unwrap_or_default());
                    s.set_stereo(l, rr);
                } else if let Some(x) = chans.into_iter().next() {
                    s.set_mono(x);
                }
            }
        }
        s.sanitize();
        song.samples.push(s);
    }
    // instruments
    if use_ins {
        song.instruments.push(Instrument::default());
        for &p in &ins_ptr {
            let mut ins = Instrument::default();
            if r.bytes(p, 4) == b"IMPI" {
                if song.cmwt >= 0x200 {
                    ins.nna = r.u8(p + 0x11).min(3);
                    ins.dct = r.u8(p + 0x12).min(3);
                    ins.dca = r.u8(p + 0x13).min(2);
                    ins.fadeout = (r.u16le(p + 0x14).min(1024) as u32) * 64;
                    ins.pps = r.u8(p + 0x16) as i8;
                    ins.ppc = r.u8(p + 0x17).min(119);
                    ins.gvol = (r.u8(p + 0x18).min(128) / 2) as u16;
                    let dfp = r.u8(p + 0x19);
                    if dfp & 0x80 == 0 { ins.pan = Some((dfp.min(64) as u16) * 4); }
                    ins.rv = r.u8(p + 0x1A).min(100);
                    ins.rp = r.u8(p + 0x1B).min(64);
                    ins.cutoff = r.u8(p + 0x3A);
                    ins.reso = r.u8(p + 0x3B);
                    ins.venv = it_env(&r, p + 0x130, false);
                    ins.penv = it_env(&r, p + 0x182, true);
                    ins.fenv = it_env(&r, p + 0x1D4, true);
                } else {
                    // old (IT 1.x) instrument
                    let fl = r.u8(p + 0x10);
                    ins.fadeout = (r.u16le(p + 0x18).min(256) as u32) * 128;
                    ins.nna = r.u8(p + 0x1A).min(3);
                    ins.dct = if r.u8(p + 0x1B) != 0 { 1 } else { 0 };
                    let mut e = Env::default();
                    for i in 0..25 {
                        let t = r.u8(p + 0x1B8 + i * 2);
                        let v = r.u8(p + 0x1B9 + i * 2);
                        if t == 0xFF { break; }
                        e.pts.push((t as u16, v.min(64) as i16));
                    }
                    let last = e.pts.len().saturating_sub(1);
                    e.on = fl & 1 != 0 && !e.pts.is_empty();
                    e.loop_on = fl & 2 != 0;
                    e.sus_on = fl & 4 != 0;
                    e.lb = (r.u8(p + 0x11) as usize).min(last);
                    e.le = (r.u8(p + 0x12) as usize).min(last);
                    e.sb = (r.u8(p + 0x13) as usize).min(last);
                    e.se = (r.u8(p + 0x14) as usize).min(last);
                    ins.venv = e;
                }
                for k in 0..120 {
                    let n = r.u8(p + 0x40 + k * 2);
                    let s = r.u8(p + 0x41 + k * 2) as u16;
                    ins.keymap[k] = (if n < 120 { n + 1 } else { (k + 1) as u8 }, if (s as usize) < song.samples.len() { s } else { 0 });
                }
            }
            song.instruments.push(ins);
        }
    }
    // patterns
    let mut maxch = 0usize;
    let mut raw_pats = Vec::new();
    for &p in &pat_ptr {
        if p == 0 || p + 8 > d.len() { raw_pats.push((64usize, Vec::new())); continue; }
        let len = r.u16le(p) as usize;
        let rows = (r.u16le(p + 2) as usize).clamp(1, 1024);
        let mut o = p + 8;
        let end = (o + len).min(d.len());
        let mut lastmask = [0u8; 64];
        let mut last = [Cell::default(); 64];
        let mut cells: Vec<(usize, usize, Cell)> = Vec::new();
        let mut row = 0;
        while row < rows && o < end {
            let cv = r.u8(o);
            o += 1;
            if cv == 0 { row += 1; continue; }
            let ch = ((cv - 1) & 63) as usize;
            let mask = if cv & 128 != 0 { let m = r.u8(o); o += 1; lastmask[ch] = m; m } else { lastmask[ch] };
            let mut cell = Cell::default();
            if mask & 1 != 0 {
                let n = r.u8(o);
                o += 1;
                // 120..=252: note fade; 253 is an empty note in IT files (MPTM uses it for fade)
                cell.note = match n { 0..=119 => n + 1, 255 => NOTE_OFF, 254 => NOTE_CUT, 253 => if song.mptm { NOTE_FADE } else { 0 }, _ => NOTE_FADE };
                last[ch].note = cell.note;
            }
            if mask & 2 != 0 { cell.ins = r.u8(o); o += 1; last[ch].ins = cell.ins; }
            if mask & 4 != 0 {
                let (vc, vv) = it_vol(r.u8(o));
                o += 1;
                cell.vcmd = vc;
                cell.vol = vv;
                last[ch].vcmd = vc;
                last[ch].vol = vv;
            }
            if mask & 8 != 0 {
                let (c, pr) = s3m_cmd(r.u8(o), r.u8(o + 1), true);
                o += 2;
                cell.cmd = c;
                cell.param = pr;
                last[ch].cmd = c;
                last[ch].param = pr;
            }
            if mask & 16 != 0 { cell.note = last[ch].note; }
            if mask & 32 != 0 { cell.ins = last[ch].ins; }
            if mask & 64 != 0 { cell.vcmd = last[ch].vcmd; cell.vol = last[ch].vol; }
            if mask & 128 != 0 { cell.cmd = last[ch].cmd; cell.param = last[ch].param; }
            maxch = maxch.max(ch + 1);
            cells.push((row, ch, cell));
        }
        raw_pats.push((rows, cells));
    }
    let nch = maxch.max(1);
    song.chans = nch;
    for (rows, cells) in raw_pats {
        let mut v = vec![Cell::default(); rows * nch];
        for (row, ch, cell) in cells { if ch < nch { v[row * nch + ch] = cell; } }
        song.patterns.push(Pattern { rows, cells: v });
    }
    song.chan_pan = pans[..nch].to_vec();
    song.chan_vol = vols[..nch].to_vec();
    song.chan_surround = surr[..nch].to_vec();
    song.chan_mute = mute[..nch].to_vec();
    Some((song, midi))
}
