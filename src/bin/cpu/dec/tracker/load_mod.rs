//! ProTracker-family MOD (M.K., xCHN, xxCH, FLT4/8, 15-sample Soundtracker) and Scream Tracker 3 S3M loaders.
use super::song::*;
use super::tables::PT_PERIODS;

/// MOD / XM effect nibble → command (`Dxx` decimal; `Fxx` speed below 0x20, else tempo).
pub fn mod_cmd(fx: u8, p: u8, xm: bool) -> (Cmd, u8) {
    match fx {
        0x0 => if p != 0 { (Cmd::Arpeggio, p) } else { (Cmd::None, 0) },
        0x1 => (Cmd::PortaUp, p),
        0x2 => (Cmd::PortaDown, p),
        0x3 => (Cmd::TonePorta, p),
        0x4 => (Cmd::Vibrato, p),
        0x5 => (Cmd::TonePortaVol, p),
        0x6 => (Cmd::VibratoVol, p),
        0x7 => (Cmd::Tremolo, p),
        0x8 => (Cmd::Pan8, p),
        0x9 => (Cmd::Offset, p),
        0xA => (Cmd::VolSlide, p),
        0xB => (Cmd::PosJump, p),
        0xC => (Cmd::Volume, p),
        0xD => (Cmd::PatBreak, ((p >> 4) * 10 + (p & 15)).min(255)),
        0xE => (Cmd::ModEx, p),
        0xF => if p == 0 && !xm { (Cmd::None, 0) } else if p < 0x20 { (Cmd::Speed, p) } else { (Cmd::Tempo, p) },
        _ => (Cmd::None, 0),
    }
}

/// 8-bit signed PCM → normalized.
fn pcm8s(b: &[u8]) -> Vec<f32> { b.iter().map(|&x| x as i8 as f32 / 128.0).collect() }

pub fn load_mod(d: &[u8]) -> Option<Song> {
    let r = Rd { d };
    if d.len() < 600 { return None; }
    let mut magic = [0u8; 4];
    magic[..r.bytes(1080, 4).len()].copy_from_slice(r.bytes(1080, 4));
    let magic = &magic;
    let pt_magic = matches!(&magic[..], b"M.K." | b"M!K!" | b"M&K!" | b"N.T.");
    let flt = matches!(&magic[..], b"FLT4" | b"FLT8");
    let (chans, nsmp, flt8) = {
        let m = magic;
        let digit = |c: u8| c.is_ascii_digit();
        match m {
            b"M.K." | b"M!K!" | b"M&K!" | b"N.T." | b"FLT4" | b"4CHN" | b"NSMS" | b"LARD" | b"PATT" => (4, 31, false),
            b"FLT8" => (8, 31, true),
            b"OKTA" | b"OCTA" | b"CD81" => (8, 31, false),
            _ if digit(m[0]) && &m[1..4] == b"CHN" => ((m[0] - b'0') as usize, 31, false),
            _ if digit(m[0]) && digit(m[1]) && (&m[2..4] == b"CH" || &m[2..4] == b"CN") => (((m[0] - b'0') * 10 + (m[1] - b'0')) as usize, 31, false),
            _ if &m[0..3] == b"TDZ" && digit(m[3]) => ((m[3] - b'0') as usize, 31, false),
            _ => (4, 15, false),
        }
    };
    if chans == 0 || chans > 64 { return None; }
    let mut song = Song::new(Kind::Mod);
    song.title = r.text(0, 20);
    song.chans = chans;
    let hdr = 20 + nsmp * 30;
    let songlen = r.u8(hdr) as usize;
    song.restart = r.u8(hdr + 1) as usize;
    let ord = r.bytes(hdr + 2, 128).to_vec();
    if ord.len() < 128 { return None; }
    let songlen = songlen.clamp(1, 128);
    if nsmp == 15 {
        // Soundtracker: check the header is plausible (it has no magic)
        for i in 0..15 {
            let o = 20 + i * 30;
            if r.u8(o + 25) > 64 || r.u16be(o + 22) > 32768 { return None; }
            for &c in r.bytes(o, 22) { if c != 0 && (c < 32 || c > 126) { return None; } }
        }
        if ord.iter().any(|&o| o > 63) { return None; }
        if r.u8(hdr) == 0 || r.u8(hdr) > 128 { return None; }
    }
    let mut npat = 0usize;
    for &o in &ord { npat = npat.max(o as usize + 1); }
    if flt8 { npat = npat.div_ceil(2) * 2; }
    let pat_at = hdr + 2 + 128 + if nsmp == 31 { 4 } else { 0 };
    let pat_bytes = 64 * 4 * chans;
    // samples
    let mut smp_at = pat_at + npat * pat_bytes;
    // trust the order list unless the file is too short for that many patterns
    if smp_at > d.len() { npat = (d.len().saturating_sub(pat_at)) / pat_bytes; smp_at = pat_at + npat * pat_bytes; }
    for i in 0..nsmp {
        let o = 20 + i * 30;
        let mut s = Sample::default();
        let len = r.u16be(o + 22) as usize * 2;
        // (Soundtracker has no finetune)
        s.finetune = if nsmp == 15 { 0 } else { ((r.u8(o + 24) & 15) as i32) << 28 >> 28 };
        s.vol = r.u8(o + 25).min(64) as u16;
        let mut ls = r.u16be(o + 26) as usize * 2;
        let ll = r.u16be(o + 28) as usize * 2;
        if nsmp == 15 { ls /= 2; }
        if ll > 2 && ls + ll > len && ls / 2 + ll <= len { ls /= 2; }
        s.gvol = 64;
        s.c5 = 8363;
        let data = r.bytes(smp_at, len);
        smp_at += len;
        s.set_mono(pcm8s(data));
        if ll > 2 {
            s.loop_on = true;
            s.ls = ls.min(s.len);
            s.le = (ls + ll).min(s.len);
        }
        s.sanitize();
        song.samples.push(s);
    }
    // patterns
    let mut panning = false;
    for p in 0..npat {
        let mut cells = vec![Cell::default(); 64 * chans];
        for row in 0..64 {
            for c in 0..chans {
                let o = if flt8 {
                    // two 4-channel patterns side by side
                    let half = c / 4;
                    pat_at + ((p & !1) + half) * 64 * 16 + row * 16 + (c % 4) * 4
                } else { pat_at + p * pat_bytes + row * chans * 4 + c * 4 };
                let b = r.bytes(o, 4);
                if b.len() < 4 { continue; }
                let period = (((b[0] & 0x0F) as u16) << 8) | b[1] as u16;
                let ins = (b[0] & 0xF0) | (b[2] >> 4);
                let fx = b[2] & 0x0F;
                let prm = b[3];
                let mut note = 0u8;
                if period > 0 && period != 0xFFF {
                    note = (72 + 23 + 1) as u8;
                    for (i, &pp) in PT_PERIODS.iter().enumerate() {
                        if period >= pp {
                            if period != pp && i != 0 {
                                let p1 = PT_PERIODS[i - 1];
                                if p1 - period < period - pp { note = (i + 23 + 1) as u8; break; }
                            }
                            note = (i + 24 + 1) as u8;
                            break;
                        }
                    }
                }
                let (cmd, param) = mod_cmd(fx, prm, false);
                // Startrekker: Fxx is always speed (at most 31)
                let (cmd, param) = if flt && fx == 0xF { if prm == 0 { (Cmd::None, 0) } else { (Cmd::Speed, prm.min(0x1F)) } }
                    // Soundtracker: Fxx sets the speed from its low nibble
                    else if nsmp == 15 && fx == 0xF { if prm & 15 == 0 { (Cmd::None, 0) } else { (Cmd::Speed, prm & 15) } }
                    else { (cmd, param) };
                if fx == 0x8 || (fx == 0xE && prm >> 4 == 8) { panning = true; }
                cells[row * chans + c] = Cell { note, ins, vcmd: VCmd::None, vol: 0, cmd, param };
            }
        }
        song.patterns.push(Pattern { rows: 64, cells });
    }
    if flt8 {
        // FLT8 orders count pattern pairs
        song.orders = ord[..songlen].iter().map(|&o| (o & !1) as u16).collect();
    } else {
        song.orders = ord[..songlen].iter().map(|&o| o as u16).collect();
    }
    // Amiga panning (softened like OpenMPT's MOD default)
    song.chan_pan = (0..chans).map(|i| if (i & 3) == 1 || (i & 3) == 2 { 0xC0 } else { 0x40 }).collect();
    song.chan_vol = vec![64; chans];
    song.chan_surround = vec![false; chans];
    // a ProTracker file (Amiga period limits and quirks): 4 channels, M.K.-style magic, no panning commands
    song.pt_mode = chans == 4 && (pt_magic || nsmp == 15) && !panning;
    song.speed = 6;
    song.tempo = 125;
    song.gvol = 128;
    Some(song)
}

/// S3M effect letter (1 = A) → command.
pub fn s3m_cmd(c: u8, p: u8, it: bool) -> (Cmd, u8) {
    match c {
        1 => (Cmd::Speed, p),
        2 => (Cmd::PosJump, p),
        3 => (Cmd::PatBreak, if it { p } else { (p >> 4) * 10 + (p & 15) }),
        4 => (Cmd::VolSlide, p),
        5 => (Cmd::PortaDown, p),
        6 => (Cmd::PortaUp, p),
        7 => (Cmd::TonePorta, p),
        8 => (Cmd::Vibrato, p),
        9 => (Cmd::Tremor, p),
        10 => (Cmd::Arpeggio, p),
        11 => (Cmd::VibratoVol, p),
        12 => (Cmd::TonePortaVol, p),
        13 => (Cmd::ChanVol, p),
        14 => (Cmd::ChanVolSlide, p),
        15 => (Cmd::Offset, p),
        16 => (Cmd::PanSlide, p),
        17 => (Cmd::Retrig, p),
        18 => (Cmd::Tremolo, p),
        19 => (Cmd::S3mEx, p),
        20 => (Cmd::Tempo, p),
        21 => (Cmd::FineVibrato, p),
        22 => (Cmd::GlobalVol, p),
        23 => (Cmd::GlobalVolSlide, p),
        24 => if it { (Cmd::Pan8, p) } else if p == 0xA4 { (Cmd::S3mEx, 0x91) } else if p <= 0x80 { (Cmd::Pan8, (p as u16 * 2).min(255) as u8) } else { (Cmd::None, 0) },
        25 => (Cmd::Panbrello, p),
        26 => (Cmd::Midi, p),
        _ => (Cmd::None, 0),
    }
}

pub fn load_s3m(d: &[u8]) -> Option<Song> {
    let r = Rd { d };
    if d.len() < 0x60 || r.bytes(0x2C, 4) != b"SCRM" || r.u8(0x1D) != 16 { return None; }
    let mut song = Song::new(Kind::S3m);
    song.title = r.text(0, 28);
    let ordnum = r.u16le(0x20) as usize;
    let insnum = r.u16le(0x22) as usize;
    let patnum = r.u16le(0x24) as usize;
    let flags = r.u16le(0x26);
    let cwtv = r.u16le(0x28);
    let ffi = r.u16le(0x2A);
    song.cwtv = cwtv;
    song.st3 = cwtv >> 12 == 1;
    song.gvol = (r.u8(0x30).min(64) as u32) * 2;
    song.speed = if r.u8(0x31) == 0 || r.u8(0x31) == 255 { 6 } else { r.u8(0x31) as u32 };
    song.tempo = if r.u8(0x32) < 33 { 125 } else { r.u8(0x32) as u32 };
    let mv = r.u8(0x33);
    song.mixvol = mv as u32;
    let stereo = mv & 0x80 != 0;
    let dp = r.u8(0x35);
    song.fast_slides = flags & 0x40 != 0 || cwtv == 0x1300;
    song.amiga_limits = flags & 0x10 != 0;
    // channels
    let mut map = [None; 32];
    let mut nch = 0;
    let mut pans = Vec::new();
    for i in 0..32 {
        let cs = r.u8(0x40 + i);
        if cs < 16 {
            map[i] = Some(nch);
            nch += 1;
            pans.push(if !stereo { 128 } else if cs & 8 != 0 { 0xCC } else { 0x33 });
        }
    }
    if nch == 0 { return None; }
    // orders and parapointers
    let mut at = 0x60;
    let ords = r.bytes(at, ordnum).to_vec();
    at += ordnum;
    let ins_ptr: Vec<usize> = (0..insnum).map(|i| r.u16le(at + i * 2) as usize * 16).collect();
    at += insnum * 2;
    let pat_ptr: Vec<usize> = (0..patnum).map(|i| r.u16le(at + i * 2) as usize * 16).collect();
    at += patnum * 2;
    if dp == 252 {
        let mut k = 0;
        for i in 0..32 {
            if let Some(ci) = map[i] {
                let b = r.u8(at + i);
                if b & 0x20 != 0 && stereo { pans[ci] = (((b & 15) as u32 * 256 + 8) / 15) as u16; }
                k += 1;
            }
        }
        let _ = k;
    }
    song.chans = nch;
    song.chan_pan = pans;
    song.chan_vol = vec![64; nch];
    song.chan_surround = vec![false; nch];
    song.orders = ords.iter().map(|&o| match o { 255 => 0xFFFF, 254 => 0xFFFE, o => o as u16 }).collect();
    // samples
    for &p in &ins_ptr {
        let mut s = Sample::default();
        s.gvol = 64;
        if r.u8(p) == 1 && r.bytes(p + 0x4C, 4) == b"SCRS" {
            let mem = ((r.u8(p + 0x0D) as usize) << 16 | r.u16le(p + 0x0E) as usize) * 16;
            let len = (r.u32le(p + 0x10) as usize).min(1 << 26);
            let fl = r.u8(p + 0x1F);
            s.vol = r.u8(p + 0x1C).min(64) as u16;
            s.c5 = r.u32le(p + 0x20).min(0xFFFF_F);
            if s.c5 == 0 { s.c5 = 8363; }
            let w16 = fl & 4 != 0;
            let st = fl & 2 != 0;
            let bps = if w16 { 2 } else { 1 };
            let data = r.bytes(mem, len * bps * if st { 2 } else { 1 });
            let n = data.len() / bps / if st { 2 } else { 1 };
            let conv = |b: &[u8], i: usize| -> f32 {
                if w16 {
                    let v = u16::from_le_bytes([b[i * 2], b[i * 2 + 1]]);
                    if ffi == 1 { v as i16 as f32 / 32768.0 } else { (v as i32 - 32768) as f32 / 32768.0 }
                } else if ffi == 1 { b[i] as i8 as f32 / 128.0 } else { (b[i] as i32 - 128) as f32 / 128.0 }
            };
            if st {
                let l: Vec<f32> = (0..n).map(|i| conv(data, i)).collect();
                let rr: Vec<f32> = (0..n).map(|i| conv(data, n + i)).collect();
                s.set_stereo(l, rr);
            } else {
                s.set_mono((0..n).map(|i| conv(data, i)).collect());
            }
            if fl & 1 != 0 {
                s.loop_on = true;
                s.ls = r.u32le(p + 0x14) as usize;
                s.le = r.u32le(p + 0x18) as usize;
            }
        }
        s.sanitize();
        song.samples.push(s);
    }
    // patterns
    for &p in &pat_ptr {
        let mut cells = vec![Cell::default(); 64 * nch];
        if p != 0 {
            let plen = r.u16le(p) as usize;
            let mut o = p + 2;
            let end = (p + 2 + plen.max(0)).min(d.len()).max(o);
            let end = if plen == 0 { d.len() } else { end };
            let mut row = 0;
            while row < 64 && o < end {
                let b = r.u8(o);
                o += 1;
                if b == 0 { row += 1; continue; }
                let ch = map.get((b & 31) as usize).copied().flatten();
                let mut cell = Cell::default();
                if b & 0x20 != 0 {
                    let n = r.u8(o);
                    let i = r.u8(o + 1);
                    o += 2;
                    cell.note = match n { 255 => 0, 254 => NOTE_CUT, n if (n & 15) < 12 && (n >> 4) < 10 => ((n >> 4) * 12 + (n & 15) + 12 + 1).min(120), _ => 0 };
                    cell.ins = i;
                }
                if b & 0x40 != 0 {
                    let v = r.u8(o);
                    o += 1;
                    if v <= 64 { cell.vcmd = VCmd::Volume; cell.vol = v; }
                    else if (128..=192).contains(&v) { cell.vcmd = VCmd::Pan; cell.vol = v - 128; }
                }
                if b & 0x80 != 0 {
                    let (c, pr) = s3m_cmd(r.u8(o), r.u8(o + 1), false);
                    o += 2;
                    cell.cmd = c;
                    cell.param = pr;
                }
                if let Some(ch) = ch { cells[row * nch + ch] = cell; }
            }
        }
        song.patterns.push(Pattern { rows: 64, cells });
    }
    Some(song)
}
