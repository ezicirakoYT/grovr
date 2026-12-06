//! Downloadable Sounds (DLS Level 1 / 2) banks, such as Windows' gm.dls (the Roland GS sound set).
//! RIFF "DLS " holds "lins" (instruments: "insh" bank / program, "lrgn" regions with "rgnh" ranges, "wsmp"
//! tuning + loop, "wlnk" wave link, and "lart"/"lar2" articulations: connection blocks routing a source
//! (LFO, EG2, velocity, key number, CC1…) to a destination (pitch, gain, pan, EG times…)), "ptbl" (wave
//! offsets) and "wvpl" (the waves: "fmt " + "data", optionally their own "wsmp").
//! Only the structure is read here; wave data is read when a song first plays it.
use super::bank::{self, chunks, Bank, Env, LoopMode, Region, Sample};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;

fn u16le(d: &[u8], o: usize) -> u16 { d.get(o..o + 2).map_or(0, |b| u16::from_le_bytes([b[0], b[1]])) }
fn u32le(d: &[u8], o: usize) -> u32 { d.get(o..o + 4).map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])) }

fn read_at(f: &mut File, at: u64, n: usize) -> Option<Vec<u8>> {
    f.seek(SeekFrom::Start(at)).ok()?;
    let mut v = vec![0u8; n];
    f.read_exact(&mut v).ok()?;
    Some(v)
}

/// A wave in the pool: where its samples are, and the wave's own wsmp (tuning / loop) if it has one.
struct Wave { sample: u32, rate: u32, wsmp: Option<Vec<u8>> }

/// One articulation connection, applied to a region's parameters.
fn apply(r: &mut Region, src: u16, ctl: u16, dst: u16, scale: i32) {
    let v = scale as f32 / 65536.0;
    // timecents: 0x80000000 means "zero time"
    let tc = if scale == i32::MIN { Env::INSTANT } else { v };
    match (src, ctl) {
        (0, 0) => match dst {
            0x0001 => r.gain_db += v / 10.0,
            0x0003 => r.tune += v,
            0x0004 => r.pan = (v / 500.0).clamp(-1.0, 1.0),
            0x0080 => r.chorus = (v / 1000.0).clamp(0.0, 1.0),
            0x0081 => r.reverb = (v / 1000.0).clamp(0.0, 1.0),
            0x0104 => r.mod_lfo.freq = abs_hz(v),
            0x0105 => r.mod_lfo.delay = bank::secs(tc),
            0x0114 => r.vib_lfo.freq = abs_hz(v),
            0x0115 => r.vib_lfo.delay = bank::secs(tc),
            0x0206 => r.vol.attack = tc,
            0x0207 => r.vol.decay = tc,
            0x0209 => r.vol.release = tc,
            0x020A => r.vol.sustain = (1.0 - (v / 1000.0).clamp(0.0, 1.0)) * 96.0,
            0x020B => r.vol.delay = tc,
            0x020C => r.vol.hold = tc,
            0x030A => r.modenv.attack = tc,
            0x030B => r.modenv.decay = tc,
            0x030D => r.modenv.release = tc,
            0x030E => r.modenv.sustain = (v / 1000.0).clamp(0.0, 1.0),
            0x030F => r.modenv.delay = tc,
            0x0310 => r.modenv.hold = tc,
            0x0500 => r.fc = v,
            0x0501 => r.q_db = (v / 10.0).clamp(0.0, 22.5),
            _ => {}
        },
        // the LFO (DLS1's only one) and DLS2's vibrato LFO, directly or through the mod wheel
        (1, 0) => match dst { 0x0003 => r.mod_lfo_pitch = v, 0x0001 => r.mod_lfo_vol = v / 10.0, 0x0500 => r.mod_lfo_fc = v, _ => {} },
        (1, 0x81) if dst == 0x0003 => { r.cc1_pitch = v; r.cc1_vib = false; }
        (9, 0) if dst == 0x0003 => r.vib_lfo_pitch = v,
        (9, 0x81) if dst == 0x0003 => { r.cc1_pitch = v; r.cc1_vib = true; }
        // EG2 → pitch / cutoff
        (5, 0) => match dst { 0x0003 => r.modenv_pitch = v, 0x0500 => r.modenv_fc = v, _ => {} },
        // velocity → attack times
        (2, 0) => match dst { 0x0206 => r.vol.vel_attack = v, 0x030A => r.modenv.vel_attack = v, _ => {} },
        // key number → hold / decay times (scaled by key/128), and → pitch (the key's tuning slope)
        (3, 0) => match dst {
            0x0207 => r.vol.key_decay = v / 128.0,
            0x020C => r.vol.key_hold = v / 128.0,
            0x030B => r.modenv.key_decay = v / 128.0,
            0x0310 => r.modenv.key_hold = v / 128.0,
            0x0003 => r.scale_tune = v / 128.0,
            _ => {}
        },
        _ => {}
    }
}
/// DLS absolute pitch (cents, 6900 = 440 Hz) as a frequency.
fn abs_hz(pc: f32) -> f32 { (440.0 * ((pc - 6900.0) / 1200.0).exp2()).clamp(0.01, 100.0) }

/// Applies every connection of a "lart" / "lar2" list.
fn articulate(d: &[u8], from: usize, to: usize, r: &mut Region) {
    for (id, o, len) in chunks(d, from, to) {
        if &id != b"art1" && &id != b"art2" { continue; }
        let cb = u32le(d, o) as usize;
        let n = u32le(d, o + 4) as usize;
        for i in 0..n {
            let c = o + cb + 12 * i;
            if c + 12 > o + len { break; }
            apply(r, u16le(d, c), u16le(d, c + 2), u16le(d, c + 4), u32le(d, c + 8) as i32);
        }
    }
}

/// Applies a wsmp chunk: unity note, fine tune, gain, loop.
fn wsmp(d: &[u8], r: &mut Region, frames: u32) {
    let cb = u32le(d, 0) as usize;
    r.root = (u16le(d, 4) as u8).min(127);
    r.tune += u16le(d, 6) as i16 as f32;
    let g = u32le(d, 8) as i32;
    r.gain_db += if g == i32::MIN { -200.0 } else { g as f32 / 655360.0 };
    let nloops = u32le(d, 16);
    if nloops > 0 && d.len() >= cb + 16 {
        let (ty, st, ln) = (u32le(d, cb + 4), u32le(d, cb + 8), u32le(d, cb + 12));
        let end = st.saturating_add(ln).min(frames);
        if ln > 0 && st < end {
            r.loop_mode = if ty == 1 { LoopMode::UntilRelease } else { LoopMode::Loop };
            r.loop_start = st;
            r.loop_end = end;
        }
    }
}

pub fn load(path: &Path) -> Result<Bank, String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let flen = f.metadata().map_err(|e| e.to_string())?.len();
    let h = read_at(&mut f, 0, 12).ok_or("DLS too short")?;
    let end = (u32le(&h, 4) as u64 + 8).min(flen);
    // the top-level chunks
    let (mut lins, mut ptbl, mut wvpl) = (None, None, None);
    let mut o = 12u64;
    while o + 8 <= end {
        let Some(c) = read_at(&mut f, o, 12.min((end - o) as usize)) else { break };
        let sz = u32le(&c, 4) as u64;
        let body = o + 8;
        let blen = sz.min(end - body);
        match &c[0..4] {
            b"LIST" if c.len() >= 12 && &c[8..12] == b"lins" => lins = read_at(&mut f, body, blen as usize),
            b"LIST" if c.len() >= 12 && &c[8..12] == b"wvpl" => wvpl = Some((body + 4, body + blen)),
            b"ptbl" => ptbl = read_at(&mut f, body, blen as usize),
            _ => {}
        }
        o = body + sz + (sz & 1);
    }
    let lins = lins.ok_or("DLS has no instruments")?;
    let (wv_at, wv_end) = wvpl.ok_or("DLS has no wave pool")?;
    // the wave offsets: from the pool table, or every wave in order
    let mut offs: Vec<u64> = Vec::new();
    if let Some(p) = &ptbl {
        let cb = u32le(p, 0) as usize;
        let n = u32le(p, 4) as usize;
        for i in 0..n.min(1 << 20) {
            if cb + 4 * i + 4 > p.len() { break; }
            offs.push(wv_at + u32le(p, cb + 4 * i) as u64);
        }
    } else {
        let mut o = wv_at;
        while o + 8 <= wv_end {
            offs.push(o);
            let Some(c) = read_at(&mut f, o, 8) else { break };
            let sz = u32le(&c, 4) as u64;
            o += 8 + sz + (sz & 1);
        }
    }
    let mut samples = Vec::new();
    let mut waves: Vec<Option<Wave>> = Vec::with_capacity(offs.len());
    for &w in &offs {
        waves.push(wave(&mut f, w, wv_end, &mut samples));
    }
    // instruments
    let d = &lins[..];
    let mut presets = HashMap::new();
    let mut names = HashMap::new();
    // (the list's body starts with its type, "lins")
    for (id, io, ilen) in chunks(d, 4, d.len()) {
        if &id != b"LIST" || d.get(io..io + 4) != Some(b"ins ") { continue; }
        let (mut bankv, mut prog, mut drum) = (0u8, 0u8, false);
        let mut base = Region::new();
        let mut name = String::new();
        let mut rgn_lists = Vec::new();
        for (cid, co, clen) in chunks(d, io + 4, io + ilen) {
            match &cid {
                b"insh" => {
                    let b = u32le(d, co + 4);
                    drum = b & 0x8000_0000 != 0;
                    bankv = ((b >> 8) & 0x7F) as u8;
                    prog = (u32le(d, co + 8) & 0x7F) as u8;
                }
                b"LIST" => match d.get(co..co + 4) {
                    Some(b"lart") | Some(b"lar2") => articulate(d, co + 4, co + clen, &mut base),
                    Some(b"lrgn") => rgn_lists.push((co + 4, co + clen)),
                    Some(b"INFO") => for (nid, no, nlen) in chunks(d, co + 4, co + clen) {
                        if &nid == b"INAM" { name = super::smf::text(&d[no..no + nlen]); }
                    },
                    _ => {}
                },
                _ => {}
            }
        }
        let mut regions = Vec::new();
        for (ro, rend) in rgn_lists {
            for (rid, rgo, rglen) in chunks(d, ro, rend) {
                if &rid != b"LIST" || !matches!(d.get(rgo..rgo + 4), Some(b"rgn ") | Some(b"rgn2")) { continue; }
                let mut r = base.clone();
                let (mut ws, mut link) = (None, None);
                let mut own_art = Vec::new();
                for (cid, co, clen) in chunks(d, rgo + 4, rgo + rglen) {
                    match &cid {
                        b"rgnh" => {
                            r.key_lo = u16le(d, co).min(127) as u8;
                            r.key_hi = u16le(d, co + 2).min(127) as u8;
                            r.vel_lo = u16le(d, co + 4).min(127) as u8;
                            r.vel_hi = u16le(d, co + 6).min(127) as u8;
                            if r.vel_hi == 0 { r.vel_hi = 127; } // DLS1 writers often leave the velocity range 0
                            r.excl = u16le(d, co + 10);
                        }
                        b"wsmp" => ws = Some(d[co..co + clen].to_vec()),
                        b"wlnk" => link = Some(u32le(d, co + 8) as usize),
                        b"LIST" if matches!(d.get(co..co + 4), Some(b"lart") | Some(b"lar2")) => own_art.push((co + 4, co + clen)),
                        _ => {}
                    }
                }
                for (a, b) in own_art { articulate(d, a, b, &mut r); }
                let Some(Some(w)) = link.and_then(|i| waves.get(i)) else { continue };
                let frames = samples[w.sample as usize].frames;
                if frames == 0 { continue; }
                r.sample = w.sample;
                r.rate = w.rate;
                r.end = frames;
                match ws.as_ref().or(w.wsmp.as_ref()) { Some(s) => wsmp(s, &mut r, frames), None => {} }
                if r.gain_db < -90.0 || r.key_lo > r.key_hi { continue; }
                regions.push(r);
            }
        }
        if regions.is_empty() { continue; }
        let k = bank::key(drum, bankv, prog);
        names.entry(k).or_insert(name);
        presets.entry(k).or_insert_with(|| Arc::new(regions));
    }
    if presets.is_empty() { return Err("DLS has no usable instruments".into()); }
    Ok(Bank { path: path.to_path_buf(), samples, presets, names })
}

/// Reads a wave's headers at `at` ("LIST" size "wave" …) and registers its sample data.
fn wave(f: &mut File, at: u64, end: u64, samples: &mut Vec<Sample>) -> Option<Wave> {
    let h = read_at(f, at, 12)?;
    if &h[0..4] != b"LIST" || &h[8..12] != b"wave" { return None; }
    let wend = (at + 8 + u32le(&h, 4) as u64).min(end);
    let mut o = at + 12;
    let (mut fmt, mut ws, mut data) = (None, None, None);
    while o + 8 <= wend {
        let c = read_at(f, o, 8)?;
        let sz = u32le(&c, 4) as u64;
        let blen = sz.min(wend - (o + 8));
        match &c[0..4] {
            b"fmt " => fmt = read_at(f, o + 8, blen.min(64) as usize),
            b"wsmp" => ws = read_at(f, o + 8, blen.min(1024) as usize),
            b"data" => data = Some((o + 8, blen)),
            _ => {}
        }
        o += 8 + sz + (sz & 1);
    }
    let fmt = fmt?;
    let (tag, ch, rate, align, bits) = (u16le(&fmt, 0), u16le(&fmt, 2), u32le(&fmt, 4), u16le(&fmt, 12), u16le(&fmt, 14));
    if !(tag == 1 || tag == 0xFFFE) || !(bits == 8 || bits == 16) || ch == 0 || rate == 0 { return None; }
    let (dat, dlen) = data?;
    let align = align.max(ch * bits / 8).max(1);
    let frames = (dlen / align as u64).min(u32::MAX as u64 - 8) as u32;
    samples.push(Sample::new(dat, frames, bits as u8, align.min(255) as u8));
    Some(Wave { sample: (samples.len() - 1) as u32, rate, wsmp: ws })
}
