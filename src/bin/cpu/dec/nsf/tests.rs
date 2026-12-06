//! Tests on synthetic NSF / NSFe files built here: tiny init routines that program one chip for a steady tone (pitch
//! checked against the chip's frequency formula), metadata and playlists, seeking, and broken files.
use super::*;
use std::path::PathBuf;
use std::time::Instant;

/// 6502 code: LDA #v / STA addr for each write, then RTS.
fn writes(w: &[(u16, u8)]) -> Vec<u8> {
    let mut c = Vec::new();
    for &(a, v) in w { c.extend_from_slice(&[0xA9, v, 0x8D, a as u8, (a >> 8) as u8]); }
    c.push(0x60);
    c
}

/// An NSF v1: init at $8000 (`init`), play at $8F00 (`play`, an RTS if empty).
fn nsf(chips: u8, songs: u8, init: &[u8], play: &[u8]) -> Vec<u8> {
    let mut h = vec![0u8; 128];
    h[0..5].copy_from_slice(b"NESM\x1A");
    h[5] = 1;
    h[6] = songs;
    h[7] = 1;
    h[8..10].copy_from_slice(&0x8000u16.to_le_bytes());
    h[10..12].copy_from_slice(&0x8000u16.to_le_bytes());
    h[12..14].copy_from_slice(&0x8F00u16.to_le_bytes());
    h[0x0E..0x0E + 9].copy_from_slice(b"Test Game");
    h[0x2E..0x2E + 6].copy_from_slice(b"Tester");
    h[0x4E..0x4E + 13].copy_from_slice(b"1989 Somebody");
    h[0x6E..0x70].copy_from_slice(&16666u16.to_le_bytes());
    h[0x78..0x7A].copy_from_slice(&20000u16.to_le_bytes());
    h[0x7B] = chips;
    let mut d = vec![0u8; 0x1000];
    d[..init.len()].copy_from_slice(init);
    d[0xF00] = 0x60;
    d[0xF00..0xF00 + play.len()].copy_from_slice(play);
    h.extend_from_slice(&d);
    h
}

fn file(name: &str, bytes: &[u8]) -> PathBuf {
    let p = std::env::temp_dir().join(format!("grovr_nsf_test_{}_{name}", std::process::id()));
    std::fs::write(&p, bytes).unwrap();
    p
}

fn decode(path: &Path, at: f64, frames: usize) -> Vec<f32> {
    let (mut s, _) = open(path, at).unwrap();
    let mut out = Vec::new();
    while out.len() < frames && s.read(&mut out) {}
    out.truncate(frames);
    out
}

/// The frequency of a steady tone: rising crossings of its mean (with hysteresis, so a staircase's ripple doesn't
/// count twice), over the samples after a settling second.
fn freq(x: &[f32]) -> f64 {
    let x = &x[44100..];
    let mean = x.iter().map(|&v| v as f64).sum::<f64>() / x.len() as f64;
    let h = 0.3 * (x.iter().map(|&v| (v as f64 - mean).powi(2)).sum::<f64>() / x.len() as f64).sqrt();
    let (mut first, mut last, mut n, mut low) = (None, 0, 0, false);
    for (i, &v) in x.iter().enumerate() {
        let v = v as f64 - mean;
        if v < -h { low = true; }
        if low && v > h {
            low = false;
            if first.is_none() { first = Some(i) } else { n += 1; last = i; }
        }
    }
    n as f64 * 44100.0 / (last - first.unwrap()) as f64
}

fn rms(x: &[f32]) -> f64 { (x.iter().map(|&v| (v as f64).powi(2)).sum::<f64>() / x.len() as f64).sqrt() }

fn tone(name: &str, chips: u8, w: &[(u16, u8)], expect: f64) {
    let p = file(name, &nsf(chips, 1, &writes(w), &[]));
    let x = decode(&with_sub(&p), 0.0, 44100 * 3);
    let f = freq(&x);
    assert!(rms(&x[44100..]) > 0.005, "{name}: silent ({})", rms(&x[44100..]));
    assert!((f - expect).abs() < expect * 0.003 + 0.5, "{name}: {f:.2} Hz, expected {expect:.2}");
    assert!(x.iter().all(|v| v.abs() <= 1.0));
    let _ = std::fs::remove_file(p);
}

fn with_sub(p: &Path) -> PathBuf { super::super::with_sub(p, 1) }

const CLK: f64 = NTSC_CLOCK;

#[test]
fn apu_pulse_and_triangle_pitch() {
    let p = 253u16; // 440.4 Hz
    tone("pulse", 0, &[(0x4015, 1), (0x4000, 0xBF), (0x4002, p as u8), (0x4003, (p >> 8) as u8 | 0x08)], CLK / (16.0 * (p as f64 + 1.0)));
    let t = 400u16;
    tone("tri", 0, &[(0x4015, 4), (0x4008, 0xFF), (0x400A, t as u8), (0x400B, (t >> 8) as u8 | 0x08)], CLK / (32.0 * (t as f64 + 1.0)));
}

#[test]
fn expansion_pitches() {
    let p = 300u16;
    tone("vrc6_pulse", VRC6, &[(0x9000, 0x7F), (0x9001, p as u8), (0x9002, 0x80 | (p >> 8) as u8)], CLK / (16.0 * (p as f64 + 1.0)));
    tone("vrc6_saw", VRC6, &[(0xB000, 0x2A), (0xB001, p as u8), (0xB002, 0x80 | (p >> 8) as u8)], CLK / (14.0 * (p as f64 + 1.0)));
    tone("mmc5", MMC5, &[(0x5015, 1), (0x5000, 0xBF), (0x5002, p as u8), (0x5003, (p >> 8) as u8 | 0x08)], CLK / (16.0 * (p as f64 + 1.0)));
    let tp = 127u16;
    tone("5b", S5B, &[(0xC000, 7), (0xE000, 0x3E), (0xC000, 0), (0xE000, tp as u8), (0xC000, 1), (0xE000, 0), (0xC000, 8), (0xE000, 15)], CLK / (32.0 * tp as f64));
    // N163: one channel, a 16-sample square wave at nibble 0
    let mut w = vec![(0xF800u16, 0x80u8)];
    for i in 0..8 { w.push((0x4800, if i < 4 { 0xFF } else { 0x00 })); }
    let f = 0x8000u32;
    w.extend_from_slice(&[(0xF800, 0x78), (0x4800, f as u8), (0xF800, 0x7A), (0x4800, (f >> 8) as u8), (0xF800, 0x7C), (0x4800, ((256 - 16) as u8) | (f >> 16) as u8), (0xF800, 0x7E), (0x4800, 0), (0xF800, 0x7F), (0x4800, 0x0F)]);
    tone("n163", N163, &w, CLK * f as f64 / (15.0 * 65536.0 * 16.0));
    // FDS: a square wave table, frequency register 1000
    let mut w = vec![(0x4089u16, 0x80u8)];
    for i in 0..64u16 { w.push((0x4040 + i, if i < 32 { 63 } else { 0 })); }
    w.extend_from_slice(&[(0x4089, 0), (0x4080, 0x80 | 32), (0x4087, 0x80), (0x4082, 1000u16 as u8), (0x4083, (1000u16 >> 8) as u8)]);
    tone("fds", FDS, &w, CLK * 1000.0 / (65536.0 * 64.0));
    // VRC7: a user patch that is a plain sine (modulator silent), fnum 300 block 4
    let mut w = Vec::new();
    for (r, v) in [(0u8, 0x21u8), (1, 0x21), (2, 0x3F), (3, 0), (4, 0xF0), (5, 0xF0), (6, 0x0F), (7, 0x0F), (0x30, 0x00), (0x10, 44), (0x20, 0x10 | (4 << 1) | 1)] {
        w.push((0x9010, r));
        w.push((0x9030, v));
    }
    tone("vrc7", VRC7, &w, 3579545.0 / 72.0 * 300.0 / (1u32 << (19 - 4)) as f64);
}

#[test]
fn metadata_playlist_and_lengths() {
    let mut b = b"NSFE".to_vec();
    let mut chunk = |id: &[u8], body: &[u8]| { b.extend_from_slice(&(body.len() as u32).to_le_bytes()); b.extend_from_slice(id); b.extend_from_slice(body); };
    let mut info = Vec::new();
    for a in [0x8000u16, 0x8000, 0x8F00] { info.extend_from_slice(&a.to_le_bytes()); }
    info.extend_from_slice(&[0, 0, 3, 0]);
    chunk(b"INFO", &info);
    chunk(b"auth", b"My Game\0Composer\x00\xC2\xA91990 Co\0ripper\0");
    let mut time = Vec::new();
    for t in [30000i32, -1, 45000] { time.extend_from_slice(&t.to_le_bytes()); }
    chunk(b"time", &time);
    let mut fade = Vec::new();
    for t in [2000i32, -1] { fade.extend_from_slice(&t.to_le_bytes()); }
    chunk(b"fade", &fade);
    chunk(b"tlbl", "Intro\0Ünder\0Boss\0".as_bytes());
    chunk(b"plst", &[2, 0, 1]);
    let mut data = writes(&[(0x4015, 1), (0x4000, 0xBF), (0x4002, 0xFD), (0x4003, 0x08)]);
    data.resize(0x1000, 0x60);
    chunk(b"DATA", &data);
    chunk(b"NEND", &[]);
    let p = file("meta.nsfe", &b);
    assert_eq!(songs(&p), 3);
    let i1 = probe(&super::super::with_sub(&p, 1)).unwrap();
    assert_eq!((i1.title.as_str(), i1.album.as_str(), i1.artist.as_str(), i1.track, i1.year.as_str()), ("Boss", "My Game", "Composer", 1, "1990"));
    assert!((i1.secs - 53.0).abs() < 1e-9, "{}", i1.secs); // song 2: 45 s + default 8 s fade
    let i2 = probe(&super::super::with_sub(&p, 2)).unwrap();
    assert_eq!(i2.title, "Intro");
    assert!((i2.secs - 32.0).abs() < 1e-9);
    let i3 = probe(&super::super::with_sub(&p, 3)).unwrap();
    assert_eq!(i3.title, "Ünder");
    assert!((i3.secs - 158.0).abs() < 1e-9);
    assert!(probe(&super::super::with_sub(&p, 4)).is_none());
    // the stream ends exactly at the length, faded to silence
    let (mut s, _) = open(&super::super::with_sub(&p, 2), 31.0).unwrap();
    let mut out = Vec::new();
    while s.read(&mut out) {}
    assert_eq!(out.len(), 44100);
    assert!(out[out.len() - 100..].iter().all(|v| v.abs() < 1e-3));
    // plain NSF: "<game> – Track n", year from the copyright
    let q = file("plain.nsf", &nsf(0, 5, &writes(&[]), &[]));
    assert_eq!(songs(&q), 5);
    let i = probe(&super::super::with_sub(&q, 4)).unwrap();
    assert_eq!((i.title.as_str(), i.track, i.year.as_str()), ("Test Game – Track 4", 4, "1989"));
    assert!((i.secs - 158.0).abs() < 1e-9);
    let _ = std::fs::remove_file(p);
    let _ = std::fs::remove_file(q);
}

#[test]
fn seek_matches_continuous() {
    // a play routine that changes the pulse's pitch and volume every frame (INC $10; LDA $10; STA $4002; ...)
    let init = writes(&[(0x4015, 0x0F), (0x4000, 0xB8), (0x4003, 0x08), (0x4008, 0xFF), (0x400A, 0x80), (0x400B, 0x08), (0x400C, 0x3F), (0x400E, 0x04), (0x400F, 0x08)]);
    let play = [0xE6, 0x10, 0xA5, 0x10, 0x8D, 0x02, 0x40, 0x29, 0x0F, 0x09, 0xB0, 0x8D, 0x00, 0x40, 0xA5, 0x10, 0x4A, 0x8D, 0x0E, 0x40, 0x60];
    let p = file("seek.nsf", &nsf(0, 1, &init, &play));
    let tp = with_sub(&p);
    let all = decode(&tp, 0.0, 44100 * 8);
    for at in [0.5, 3.217, 7.0] {
        let k = (at * 44100.0f64).round() as usize;
        let (mut s, f) = open(&tp, at).unwrap();
        assert_eq!(f as usize, k);
        let mut out = Vec::new();
        while out.len() < 44100 * 8 - k && s.read(&mut out) {}
        assert_eq!(&out[..44100 * 8 - k], &all[k..], "seek to {at}");
    }
    let _ = std::fs::remove_file(p);
}

#[test]
fn broken_files_dont_hang_or_panic() {
    let t0 = Instant::now();
    // init that never returns (JMP $8000), a JAM, garbage code, an infinite play routine
    for (name, init, play) in [
        ("loop", vec![0x4C, 0x00, 0x80], vec![]),
        ("jam", vec![0x02], vec![0x12]),
        ("garbage", (0..4096u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect::<Vec<_>>(), vec![]),
        ("playloop", writes(&[(0x4015, 1)]), vec![0x4C, 0x00, 0x8F]),
    ] {
        let p = file(name, &nsf(0x3F, 2, &init[..init.len().min(0xF00)], &play));
        let x = decode(&with_sub(&p), 100.0, 44100 * 5);
        assert!(x.iter().all(|v| v.is_finite() && v.abs() <= 1.0), "{name}");
        let _ = std::fs::remove_file(p);
    }
    // truncated / malformed headers
    let good = nsf(0, 1, &writes(&[]), &[]);
    for (name, b) in [
        ("short", good[..100].to_vec()),
        ("nodata", good[..128].to_vec()),
        ("zero_songs", { let mut b = good.clone(); b[6] = 0; b }),
        ("low_load", { let mut b = good.clone(); b[9] = 0x10; b }),
        ("nsfe_bad", b"NSFE\xFF\xFF\xFF\x7FINFOxx".to_vec()),
        ("nsfe_short_info", b"NSFE\x02\0\0\0INFO\0\0\x04\0\0\0DATA\x60\0\0\0\0\0\0\0NEND".to_vec()),
    ] {
        let p = file(name, &b);
        assert!(open(&with_sub(&p), 0.0).is_err(), "{name}");
        assert!(probe(&with_sub(&p)).is_none(), "{name}");
        let _ = std::fs::remove_file(p);
    }
    assert!(t0.elapsed().as_secs() < 60, "{:?}", t0.elapsed());
}

#[test]
fn bank_switching_maps_4k_banks() {
    // three banks: bank 0 has init/play code; init switches $9000 to bank 2, reads a byte there into the pulse period
    let mut h = nsf(0, 1, &[], &[]);
    h.truncate(128);
    h[0x70..0x78].copy_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]);
    let mut d = vec![0u8; 0x3000];
    let code = [0xA9, 0x02, 0x8D, 0xF9, 0x5F, 0xAD, 0x00, 0x90, 0x8D, 0x02, 0x40, 0xA9, 0x01, 0x8D, 0x15, 0x40, 0xA9, 0xBF, 0x8D, 0x00, 0x40, 0xA9, 0x08, 0x8D, 0x03, 0x40, 0x60];
    d[..code.len()].copy_from_slice(&code);
    d[0xF00] = 0x60;
    d[0x1000] = 0x40; // bank 1 at $9000: not used
    d[0x2000] = 0xC8; // bank 2 at $9000 after the switch: period 200
    h.extend_from_slice(&d);
    let p = file("bank.nsf", &h);
    let x = decode(&with_sub(&p), 0.0, 44100 * 3);
    let f = freq(&x);
    let expect = CLK / (16.0 * 201.0);
    assert!((f - expect).abs() < 1.0, "{f} vs {expect}");
    let _ = std::fs::remove_file(p);
}
