//! Unit tests: small synthetic modules built here (MOD), and env-driven checks over the synthetic module set the
//! test scripts generate (tt/mods: MOD / S3M / XM / IT made to exercise the effects).
use super::*;

/// A 4-channel M.K. MOD: one 64-frame sine sample (looped), patterns as (row, ch, period, sample, fx, param).
fn make_mod(pats: &[Vec<(usize, usize, u16, u8, u8, u8)>], order: &[u8]) -> Vec<u8> {
    let mut d = vec![0u8; 20];
    d[..4].copy_from_slice(b"test");
    for i in 0..31 {
        let mut h = [0u8; 30];
        if i == 0 {
            h[22..24].copy_from_slice(&32u16.to_be_bytes()); // 64 bytes
            h[25] = 64;
            h[28..30].copy_from_slice(&32u16.to_be_bytes()); // loop all of it
        } else {
            h[29] = 1;
        }
        d.extend_from_slice(&h);
    }
    d.push(order.len() as u8);
    d.push(127);
    let mut o = [0u8; 128];
    o[..order.len()].copy_from_slice(order);
    d.extend_from_slice(&o);
    d.extend_from_slice(b"M.K.");
    for p in pats {
        let mut cells = vec![0u8; 64 * 4 * 4];
        for &(r, c, per, s, fx, prm) in p {
            let o = (r * 4 + c) * 4;
            cells[o] = (s & 0xF0) | (per >> 8) as u8;
            cells[o + 1] = per as u8;
            cells[o + 2] = ((s & 15) << 4) | fx;
            cells[o + 3] = prm;
        }
        d.extend_from_slice(&cells);
    }
    for i in 0..64 { d.push(((i as f64 / 64.0 * std::f64::consts::TAU).sin() * 100.0) as i8 as u8); }
    d
}

fn render_all(d: &[u8], max_frames: usize) -> Vec<f32> {
    let mut t = Trk::new(load(d).expect("loads"));
    let mut out = Vec::new();
    while out.len() / 2 < max_frames { if t.render(CHUNK, Some(&mut out)) == 0 { break; } }
    out
}

fn tmp_file(name: &str, d: &[u8]) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("grovr_trk_{}_{name}", std::process::id()));
    std::fs::write(&p, d).unwrap();
    p
}

#[test]
fn mod_length_and_pitch() {
    // C-2 (period 428) for a pattern at speed 6 / 125 BPM: 64 rows × 6 ticks × 882 frames, then the 100 ms tail
    let d = make_mod(&[vec![(0, 0, 428, 1, 0, 0)]], &[0]);
    let p = load(&d).unwrap();
    assert_eq!(length(&p), 64 * 6 * 882 + 4410);
    let out = render_all(&d, 1 << 20);
    assert_eq!(out.len() / 2, 64 * 6 * 882 + 4410);
    // 3546895 / 428 / 64 = 129.5 Hz: count rising zero crossings of the left channel over 2 s
    let l: Vec<f32> = out.iter().step_by(2).copied().collect();
    let n = (44100..44100 * 3).filter(|&i| l[i - 1] < 0.0 && l[i] >= 0.0).count();
    assert!((258..=260).contains(&n), "crossings {n}");
    // no hard clipping, all finite
    assert!(out.iter().all(|x| x.is_finite() && x.abs() <= 1.0));
}

#[test]
fn song_ends_at_loop_and_tempo() {
    // B00 on row 15 jumps back to the start: the song ends there (16 rows); F7D / F03 / tempo 0x90 change timing
    let d = make_mod(&[vec![(0, 0, 428, 1, 0xF, 3), (15, 1, 0, 0, 0xB, 0)]], &[0]);
    assert_eq!(length(&load(&d).unwrap()), 16 * 3 * 882 + 4410);
    // 4-channel MODs take a new tempo from the next tick: row 0 = 882 + 5 × 765, row 1 = 6 × 765
    let d = make_mod(&[vec![(0, 0, 428, 1, 0xF, 0x90), (1, 1, 0, 0, 0xB, 0)]], &[0]);
    assert_eq!(length(&load(&d).unwrap()), 882 + 11 * 765 + 4410);
}

#[test]
fn pattern_loops_terminate() {
    // E60 / E6F nested over two channels plus a jump back: must end (and not hang)
    let d = make_mod(&[vec![(0, 0, 428, 1, 0xE, 0x60), (1, 0, 0, 0, 0xE, 0x6F), (0, 1, 0, 0, 0xE, 0x60), (1, 1, 0, 0, 0xE, 0x6F), (2, 2, 0, 0, 0xB, 0)]], &[0]);
    let n = length(&load(&d).unwrap());
    assert!(n > 0 && n < RATE as u64 * 60 * 91, "length {n}");
}

#[test]
fn seek_lands_on_the_continuous_decode() {
    let d = make_mod(&[vec![(0, 0, 428, 1, 4, 0x48), (8, 1, 214, 1, 1, 2), (16, 2, 856, 1, 0xA, 2), (32, 0, 320, 1, 0, 0x37)], vec![(0, 3, 300, 1, 3, 4), (4, 3, 400, 1, 3, 0)]], &[0, 1]);
    let path = tmp_file("seek.mod", &d);
    let full = render_all(&d, 1 << 22);
    for at in [0.5f64, 3.21, 7.0, 9.999] {
        let (mut s, start) = open(&path, at).unwrap();
        assert_eq!(start, (at * 44100.0).round() as u64);
        let mut v = Vec::new();
        while v.len() < 20000 { if !s.read(&mut v) { break; } }
        let off = start as usize * 2;
        let n = v.len().min(full.len() - off);
        let max = (0..n).map(|i| (v[i] - full[off + i]).abs()).fold(0f32, f32::max);
        assert!(max < 1e-5, "seek {at}: max diff {max}");
    }
    let _ = std::fs::remove_file(path);
}

/// Mutates module bytes (xorshift) and renders: nothing may panic or run away.
fn fuzz(d: &[u8], seed: u32, rounds: usize) {
    let mut x = seed | 1;
    let mut rnd = || { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x };
    for k in 0..rounds {
        let mut m = d.to_vec();
        match k % 4 {
            0 => { let n = rnd() as usize % (m.len().max(1)); m.truncate(n); }
            1 => for _ in 0..8 { let i = rnd() as usize % m.len().max(1); if let Some(b) = m.get_mut(i) { *b = rnd() as u8; } },
            2 => for _ in 0..64 { let i = rnd() as usize % m.len().max(1); if let Some(b) = m.get_mut(i) { *b ^= 1 << (rnd() % 8); } },
            _ => { let i = rnd() as usize % m.len().max(1); for b in m.iter_mut().skip(i).take(32) { *b = 0xFF; } }
        }
        if let Some(p) = load(&m) {
            let _ = length(&p);
            let mut t = Trk::new(p);
            let mut out = Vec::new();
            // up to ~10 s of audio
            for _ in 0..60 { out.clear(); if t.render(CHUNK, Some(&mut out)) == 0 { break; } }
            assert!(out.iter().all(|v| v.is_finite()));
        }
    }
}

#[test]
fn corrupt_mod_doesnt_panic() {
    let d = make_mod(&[vec![(0, 0, 428, 1, 4, 0x48), (8, 1, 214, 1, 0xE, 0x93), (16, 2, 856, 1, 0xD, 0x32)], vec![(0, 3, 300, 1, 9, 0x80)]], &[0, 1, 0]);
    fuzz(&d, 0x1234_5678, 400);
    // garbage that claims to be each format
    for magic in [&b"IMPM"[..], b"Extended Module: ", b"SCRM"] {
        let mut g = vec![0u8; 4096];
        let mut x = 0x9E37_79B9u32;
        for b in g.iter_mut() { x ^= x << 13; x ^= x >> 17; x ^= x << 5; *b = x as u8; }
        if magic == b"SCRM" { g[0x2C..0x30].copy_from_slice(magic); g[0x1D] = 16; } else { g[..magic.len()].copy_from_slice(magic); }
        fuzz(&g, 7, 200);
    }
}

/// TRK_FUZZ_DIR=<dir of modules>: mutation fuzzing over real / generated modules of every format.
#[test]
fn corrupt_files_env() {
    let Ok(dir) = std::env::var("TRK_FUZZ_DIR") else { return };
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let d = std::fs::read(e.path()).unwrap();
        let t = std::time::Instant::now();
        fuzz(&d, d.len() as u32, 120);
        println!("{}: 120 mutations in {:.1} s", e.path().display(), t.elapsed().as_secs_f64());
    }
}

/// TRK_PROBE=<file>;<file>… prints what probe finds (run with --nocapture)
#[test]
fn probe_env() {
    let Ok(v) = std::env::var("TRK_PROBE") else { return };
    for p in v.split(';').filter(|p| !p.is_empty()) {
        let i = probe(Path::new(p));
        println!("{p}: {:?}", i.map(|i| (i.secs, (i.secs * 44100.0).round() as u64, i.title)));
    }
}

/// TRK_ITC_DIR=<dir with c16.raw, c16_1.bin, c16_2.bin, c8.raw, c8_1.bin, c8_2.bin>: IT2.14 / 2.15 decompression
/// against the original samples.
#[test]
fn it_decompress_env() {
    let Ok(dir) = std::env::var("TRK_ITC_DIR") else { return };
    for (name, w16) in [("c16", true), ("c8", false)] {
        let raw = std::fs::read(format!("{dir}/{name}.raw")).unwrap();
        let orig: Vec<i16> = raw.chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect();
        for mode in [1, 2] {
            let blob = std::fs::read(format!("{dir}/{name}_{mode}.bin")).unwrap();
            let (x, _) = load_it::it_decompress(&blob, orig.len(), w16, mode == 2);
            let scale = if w16 { 32768.0 } else { 128.0 };
            let bad = x.iter().zip(&orig).position(|(a, &b)| (a * scale).round() as i32 != b as i32);
            println!("{name} mode {mode}: first mismatch {bad:?} of {}", orig.len());
            assert!(bad.is_none());
        }
    }
}

#[test]
fn midi_macro_parse() {
    assert_eq!(play::Midi::parse("F0F000z"), (1, -1));
    assert_eq!(play::Midi::parse("F0 F0 01 40"), (2, 0x40));
    assert_eq!(play::Midi::parse("F0F0\u{e9}0z"), (0, 0));
    assert_eq!(play::Midi::parse(""), (0, 0));
}

