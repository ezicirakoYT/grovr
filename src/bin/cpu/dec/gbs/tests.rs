//! GBS tests: CPU instructions, APU pitch / channels, seeking, songs / probe, corrupt files. The GBS files here are
//! synthetic (hand-assembled drivers), written to the temp folder.
//! GBS_RENDER="<file>?<n>=<out.f32>" with `cargo test --release gbs::tests::render_gme_timing -- --ignored` renders
//! a song with Game_Music_Emu's CPU timing (every instruction 4 clocks), for comparisons against libgme.
use super::cpu::Machine;
use super::*;

/// A GBS file: header + code loaded at $0400.
fn gbs_file(songs: u8, init: u16, play: u16, tma: u8, tac: u8, code: &[u8]) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(b"GBS\x01");
    b.push(songs);
    b.push(1);
    for v in [0x0400u16, init, play, 0xFFFE] { b.extend_from_slice(&v.to_le_bytes()); }
    b.push(tma);
    b.push(tac);
    for s in ["Test Game", "Someone", "1999 Somebody"] { let mut f = s.as_bytes().to_vec(); f.resize(32, 0); b.extend_from_slice(&f); }
    b.extend_from_slice(code);
    b
}

/// A little driver: init powers the APU up; play counts frames and every 16th triggers square 1 (pitch from the
/// counter), the noise channel and the wave channel.
fn tune() -> Vec<u8> {
    let mut c = vec![
        0x3E, 0x80, 0xE0, 0x26, 0x3E, 0x77, 0xE0, 0x24, 0x3E, 0xFF, 0xE0, 0x25, 0xC9, // init ($0400)
        // play ($040D)
        0xFA, 0x00, 0xC0, 0x3C, 0xEA, 0x00, 0xC0, 0xE6, 0x0F, 0xC0, //
        0xFA, 0x00, 0xC0, 0xE0, 0x13, 0x3E, 0x80, 0xE0, 0x11, 0x3E, 0xF3, 0xE0, 0x12, 0x3E, 0x86, 0xE0, 0x14, //
        0x3E, 0x22, 0xE0, 0x22, 0x3E, 0xA1, 0xE0, 0x21, 0x3E, 0x80, 0xE0, 0x23, //
        0x3E, 0x80, 0xE0, 0x1A, 0x3E, 0x20, 0xE0, 0x1C, 0x3E, 0x40, 0xE0, 0x1D, 0x3E, 0x87, 0xE0, 0x1E, 0xC9,
    ];
    c.resize(0x100, 0);
    gbs_file(4, 0x0400, 0x040D, 0, 0, &c)
}

fn temp(name: &str, bytes: &[u8]) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("grovr_gbs_test_{}_{name}", std::process::id()));
    std::fs::write(&p, bytes).unwrap();
    p
}

fn decode(path: &Path, at: f64, frames: usize) -> (Vec<f32>, u64) {
    let (mut s, first) = open(path, at).unwrap();
    let mut out = Vec::new();
    let mut v = Vec::new();
    while out.len() < frames * 2 {
        v.clear();
        if !s.read(&mut v) { break; }
        assert!(v.len() <= 16384 * 2);
        out.extend_from_slice(&v);
    }
    out.truncate(frames * 2);
    (out, first)
}

/// A machine running `code` at $0400 from init.
fn cpu(code: &[u8]) -> Machine {
    let mut c = code.to_vec();
    c.resize(0x200, 0);
    let mut m = Machine::new(&c, 0x0400, 0x0400, 0x0400, 0xFFFE, 0, 0, 0);
    m.synth.on = false;
    m
}

#[test]
fn cpu_alu_and_flags() {
    // ld a,$15; add a,$27; daa  -> $42
    let mut m = cpu(&[0x3E, 0x15, 0xC6, 0x27, 0x27]);
    for _ in 0..3 { m.step(); }
    assert_eq!(m.a, 0x42);
    // ld a,$42; sub $15; daa -> $27 (N set)
    let mut m = cpu(&[0x3E, 0x42, 0xD6, 0x15, 0x27]);
    for _ in 0..3 { m.step(); }
    assert_eq!((m.a, m.f & 0x40), (0x27, 0x40));
    // ld a,$99; add a,$01; daa -> $00, Z and C
    let mut m = cpu(&[0x3E, 0x99, 0xC6, 0x01, 0x27]);
    for _ in 0..3 { m.step(); }
    assert_eq!((m.a, m.f), (0x00, 0x90));
    // ld a,$0F; scf; adc a,$00 -> $10, H
    let mut m = cpu(&[0x3E, 0x0F, 0x37, 0xCE, 0x00]);
    for _ in 0..3 { m.step(); }
    assert_eq!((m.a, m.f), (0x10, 0x20));
    // ld a,$10; scf; sbc a,$01 -> $0E, N H
    let mut m = cpu(&[0x3E, 0x10, 0x37, 0xDE, 0x01]);
    for _ in 0..3 { m.step(); }
    assert_eq!((m.a, m.f), (0x0E, 0x60));
    // cp: ld a,$05; cp $06 -> C N H, a unchanged
    let mut m = cpu(&[0x3E, 0x05, 0xFE, 0x06]);
    for _ in 0..2 { m.step(); }
    assert_eq!((m.a, m.f), (0x05, 0x70));
    // inc keeps carry: scf; ld b,$FF; inc b -> 0, Z H C
    let mut m = cpu(&[0x37, 0x06, 0xFF, 0x04]);
    for _ in 0..3 { m.step(); }
    assert_eq!((m.b, m.f), (0x00, 0xB0));
}

#[test]
fn cpu_16bit_stack_and_cb() {
    // ld sp,$FFF8; add sp,-1 (e = $FF): H and C from the low byte; ld hl,sp+2
    let mut m = cpu(&[0x31, 0xF8, 0xFF, 0xE8, 0xFF, 0xF8, 0x02]);
    for _ in 0..3 { m.step(); }
    assert_eq!(m.sp, 0xFFF7);
    assert_eq!(m.hl(), 0xFFF9);
    assert_eq!(m.f, 0x00); // $F7 + $02: no carries
    let mut m = cpu(&[0x31, 0xF8, 0xFF, 0xE8, 0xFF]);
    for _ in 0..2 { m.step(); }
    assert_eq!(m.f, 0x30);
    // ld bc,$12FF; push bc; pop af -> a=$12, f=$F0
    let mut m = cpu(&[0x01, 0xFF, 0x12, 0xC5, 0xF1]);
    for _ in 0..3 { m.step(); }
    assert_eq!((m.a, m.f), (0x12, 0xF0));
    // ld hl,$8FFF; ld bc,$7001; add hl,bc -> $0000 with H C, Z untouched
    let mut m = cpu(&[0x21, 0xFF, 0x8F, 0x01, 0x01, 0x70, 0x09]);
    for _ in 0..3 { m.step(); }
    assert_eq!((m.hl(), m.f), (0x0000, 0x30));
    // ld a,$F1; swap a; bit 7,a; rlca; rr a (via CB 1F); sra
    let mut m = cpu(&[0x3E, 0xF1, 0xCB, 0x37, 0xCB, 0x7F, 0x37, 0xCB, 0x1F, 0xCB, 0x2F]);
    m.step(); m.step();
    assert_eq!((m.a, m.f), (0x1F, 0x00));
    m.step();
    assert_eq!(m.f & 0xE0, 0xA0); // bit 7 of $1F is 0: Z, H
    m.step(); m.step();
    assert_eq!((m.a, m.f & 0x10), (0x8F, 0x10)); // scf; rr a: carry in at the top, bit 0 out
    m.step();
    assert_eq!((m.a, m.f), (0xC7, 0x10));
    // (hl) operations: ld hl,$C000; ld (hl),$81; rlc (hl); res 0,(hl); set 7,(hl)
    let mut m = cpu(&[0x21, 0x00, 0xC0, 0x36, 0x81, 0xCB, 0x06, 0xCB, 0x86, 0xCB, 0xFE, 0x7E]);
    for _ in 0..6 { m.step(); }
    assert_eq!(m.a, 0x82);
}

#[test]
fn cpu_timing_and_rst() {
    // ld b,3; dec b; jr nz,-3 (taken twice: 12, once not: 8) -> 8 + 3×4 + 12 + 12 + 8
    let mut m = cpu(&[0x06, 0x03, 0x05, 0x20, 0xFD, 0x00]);
    let t0 = m.time;
    for _ in 0..7 { m.step(); }
    assert_eq!(m.time - t0, 8 + 12 + 24 + 8);
    // rst $08 goes to load + 8
    let mut m = cpu(&[0xCF]);
    m.step();
    assert_eq!(m.pc, 0x0408);
    // call nz (taken: 24), ret (16)
    let mut c = vec![0xAF, 0xC4, 0x10, 0x04]; // xor a (Z set) -> call nz not taken
    c.resize(0x10, 0);
    c.push(0xC9);
    let mut m = cpu(&c);
    let t0 = m.time;
    m.step(); m.step();
    assert_eq!((m.time - t0, m.pc), (4 + 12, 0x0404));
}

#[test]
fn bank_switching() {
    // code: ld a,2; ld ($2000),a; ld a,($4000) -> bank 2's first byte
    let mut code = vec![0x3E, 0x02, 0xEA, 0x00, 0x20, 0xFA, 0x00, 0x40];
    code.resize(0x8000 - 0x400 + 3 * 0x4000, 0);
    code[0x4000 - 0x400] = 0x11; // bank 1
    code[2 * 0x4000 - 0x400] = 0x22;
    code[3 * 0x4000 - 0x400] = 0x33;
    let mut m = Machine::new(&code, 0x400, 0x400, 0x400, 0xFFFE, 0, 0, 0);
    m.synth.on = false;
    for _ in 0..3 { m.step(); }
    assert_eq!(m.a, 0x22);
}

#[test]
fn lfsr_skip_matches_stepping() {
    for (seed, mask) in [(0x7FFFu32, !0x4000u32), (0x1234, !0x4040), (0x0001, !0x4000), (0x7F00, !0x4040)] {
        for count in [0u64, 1, 50, 127, 300, 32767, 40000, 100_003] {
            let mut b = seed;
            for _ in 0..count {
                let fb = (b ^ (b >> 1)) & 1;
                b = (b >> 1) & mask;
                if fb != 0 { b |= !mask; }
            }
            assert_eq!(super::apu::run_lfsr_for_test(seed, mask, count), b & 0x7FFF, "seed {seed:x} count {count}");
        }
    }
}

#[test]
fn square_pitch() {
    let p = temp("pitch.gbs", &tune());
    // the first note: frame counter 16 -> freq $610 = 1552: 131072 / (2048 - 1552) = 264.3 Hz
    let (pcm, _) = decode(&p, 0.0, 44100);
    let l: Vec<f32> = pcm.iter().step_by(2).copied().collect();
    let seg = &l[(0.30 * 44100.0) as usize..(0.40 * 44100.0) as usize];
    // dominant frequency by DFT over 50..2000 Hz
    let best = (50..2000).step_by(1).map(|f| {
        let w = 2.0 * std::f64::consts::PI * f as f64 / 44100.0;
        let (mut re, mut im) = (0.0, 0.0);
        for (i, &x) in seg.iter().enumerate() { re += x as f64 * (w * i as f64).cos(); im += x as f64 * (w * i as f64).sin(); }
        (f, re * re + im * im)
    }).max_by(|a, b| a.1.total_cmp(&b.1)).unwrap().0;
    assert!((best as f64 - 264.3).abs() < 3.0, "peak {best} Hz");
    let _ = std::fs::remove_file(p);
}

#[test]
fn seeks_match_continuous_decode() {
    let p = temp("seek.gbs", &tune());
    let path = with_sub(&p, 2);
    let (all, _) = decode(&path, 0.0, 44100 * 12);
    assert!(all.iter().any(|&x| x.abs() > 0.01));
    for at in [0.0, 0.25, 1.0, 3.3337, 7.9, 11.0] {
        let (part, first) = decode(&path, at, 20000.min(44100 * 12 - (at * 44100.0f64).round() as usize));
        assert_eq!(first, (at * 44100.0f64).round() as u64);
        let off = first as usize * 2;
        assert!(part.len() > 0);
        assert_eq!(&all[off..off + part.len()], &part[..], "seek to {at}");
    }
    let _ = std::fs::remove_file(p);
}

fn with_sub(p: &Path, n: u32) -> std::path::PathBuf { super::super::with_sub(p, n) }

#[test]
fn songs_probe_and_length() {
    let p = temp("probe.gbs", &tune());
    assert_eq!(songs(&p), 4);
    let i = probe(&with_sub(&p, 3)).unwrap();
    assert_eq!((i.title.as_str(), i.album.as_str(), i.artist.as_str(), i.track, i.year.as_str()), ("Test Game – Track 3", "Test Game", "Someone", 3, "1999"));
    assert_eq!(i.secs, 150.0);
    assert!(probe(&with_sub(&p, 5)).is_none());
    assert!(open(&with_sub(&p, 0), 0.0).is_err());
    // the whole song: exactly 150 s, ending faded
    let (pcm, _) = decode(&with_sub(&p, 1), 0.0, usize::MAX / 4);
    assert_eq!(pcm.len(), 150 * 44100 * 2);
    assert!(pcm[pcm.len() - 2000..].iter().all(|x| x.abs() < 0.01));
    // a seek past the end lands at the end
    let (rest, first) = decode(&with_sub(&p, 1), 200.0, 10);
    assert_eq!((rest.len(), first), (0, 150 * 44100));
    let _ = std::fs::remove_file(p);
}

#[test]
fn corrupt_files_dont_panic_or_hang() {
    // not GBS / truncated / bad header values
    for (name, b) in [("short", b"GBS\x01".to_vec()), ("zero", { let mut t = tune(); t[4] = 0; t }), ("load", { let mut t = tune(); t[7] = 0x90; t })] {
        let p = temp(name, &b);
        assert!(open(&p, 0.0).is_err(), "{name}");
        let _ = std::fs::remove_file(p);
    }
    // a driver that never returns from init (jr -2), one that halts, and pseudo-random code everywhere
    let mut seeds = vec![gbs_file(1, 0x400, 0x400, 0, 0, &[0x18, 0xFE]), gbs_file(1, 0x400, 0x400, 0x00, 0x04, &[0x76, 0x18, 0xFD])];
    let mut x = 0x1234_5678u32;
    for k in 0..12 {
        let mut c = Vec::new();
        for _ in 0..(200 + k * 3000) { x ^= x << 13; x ^= x >> 17; x ^= x << 5; c.push(x as u8); }
        let init = 0x400 + (x as u16 % 0x100);
        let play = 0x400 + ((x >> 8) as u16 % 0x100);
        seeds.push(gbs_file(1 + (x % 7) as u8, init, play, (x >> 16) as u8, (x >> 24) as u8, &c));
    }
    for (k, b) in seeds.iter().enumerate() {
        let p = temp(&format!("junk{k}.gbs"), b);
        let t = std::time::Instant::now();
        let (pcm, _) = decode(&p, 0.0, 44100 * 5);
        assert_eq!(pcm.len(), 44100 * 5 * 2);
        assert!(pcm.iter().all(|x| x.is_finite() && x.abs() <= 1.0));
        let (_, first) = decode(&p, 30.0, 100);
        assert_eq!(first, 30 * 44100);
        assert!(t.elapsed().as_secs() < 60, "junk {k} took {:?}", t.elapsed());
        let _ = std::fs::remove_file(p);
    }
}

#[test]
#[ignore]
fn render_gme_timing() {
    let Ok(v) = std::env::var("GBS_RENDER") else { return };
    for job in v.split(';') {
        let (src, out) = job.rsplit_once('=').unwrap();
        let path = Path::new(src);
        let (file, _) = split_sub(path);
        let bytes = std::fs::read(&file).unwrap();
        let h = header(&bytes).unwrap();
        let song = song_of(path, &h).unwrap();
        let data = &bytes[0x70..];
        let mut m = Machine::new(data, h.load, h.init, h.play, h.sp, h.tma, h.tac, (song - 1) as u8);
        m.flat = std::env::var("GBS_FLAT").map_or(true, |v| v != "0");
        // Blip_Buffer's 16-bit resampling ratio: 689 / 65536 samples per clock (0.009 % fast)
        m.synth.ratio = 689 << 16;
        let base = m.synth.base();
        let t = m.synth.clock_for(0);
        m.run(t);
        m.synth.take((-base) as usize, None);
        let mut g = Gbs { m, frame: 0, total: SONG_SECS * RATE as u64 };
        let mut pcm = Vec::new();
        while g.read(&mut pcm) {}
        std::fs::write(out, pcm.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>()).unwrap();
    }
}
