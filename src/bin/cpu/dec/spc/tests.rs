//! Tests on synthetic SPC files: small SPC700 programs and BRR samples encoded here (no real game data), plus the
//! tag layouts. SPC_DECODE=<file>=<out.f32>;… and SPC_PROBE=<file>;… run the real thing on files (--nocapture).
use super::*;

/// An SPC file: the program at 0x0200, `dsp` register values, `ram` patches, the header's CPU registers.
fn spc(prog: &[u8], dsp: &[(usize, u8)], ram: &[(usize, &[u8])]) -> Vec<u8> {
    let mut f = vec![0u8; 0x10200];
    f[..33].copy_from_slice(b"SNES-SPC700 Sound File Data v0.30");
    f[0x21] = 26;
    f[0x22] = 26;
    f[0x23] = 27; // no ID666
    f[0x24] = 30;
    f[0x25] = 0x00;
    f[0x26] = 0x02; // PC = $0200
    f[0x2B] = 0xEF; // SP
    f[0x100 + 0x200..0x100 + 0x200 + prog.len()].copy_from_slice(prog);
    for &(at, b) in ram { f[0x100 + at..0x100 + at + b.len()].copy_from_slice(b); }
    // $F1: timers off, ROM off
    f[0x100 + 0xF1] = 0;
    // DSP: everything quiet unless set
    f[0x10100 + 0x6C] = 0x20; // FLG: echo writes off
    for &(r, v) in dsp { f[0x10100 + r] = v; }
    f
}

/// BRR blocks of a sine (period 32 samples), looping: filter 0, shift 12.
fn brr_sine(blocks: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for b in 0..blocks {
        let mut hdr = 0xC0u8; // shift 12, filter 0
        if b + 1 == blocks { hdr |= 0x03; } // end + loop
        out.push(hdr);
        for k in 0..8 {
            let s = |i: usize| ((((b * 16 + i) as f64) * std::f64::consts::TAU / 32.0).sin() * 6.0).round() as i32;
            let (h, l) = (s(k * 2), s(k * 2 + 1));
            out.push((((h & 15) << 4) | (l & 15)) as u8);
        }
    }
    out
}

/// A voice-0 tone: DIR at $0300 → sample at $0400, pitch 0x1000, ADSR on, full volumes.
fn tone_regs(extra: &[(usize, u8)]) -> Vec<(usize, u8)> {
    let mut r = vec![
        (0x0C, 0x7F), (0x1C, 0x7F), // main volume
        (0x00, 0x60), (0x01, 0x60), (0x02, 0x00), (0x03, 0x10), (0x04, 0x00), (0x05, 0x8F), (0x06, 0xE0), // voice 0
        (0x5D, 0x03), // DIR = $0300
    ];
    r.extend_from_slice(extra);
    r
}
fn tone_ram() -> Vec<(usize, Vec<u8>)> { vec![(0x300, vec![0x00, 0x04, 0x00, 0x04]), (0x400, brr_sine(4))] }

fn render(file: &[u8], frames: usize) -> Vec<i16> {
    let t = parse_tags(&file[..0x100], &[]);
    let (l, f) = timing(&t);
    let mut e = Emu::new(file, l, f);
    let mut out = Vec::new();
    let mut step = [0i16; STEP * 2];
    while out.len() < frames * 2 {
        e.play(&mut step);
        out.extend_from_slice(&step);
    }
    out.truncate(frames * 2);
    out
}

fn build(prog: &[u8], dsp: &[(usize, u8)], ram: &[(usize, Vec<u8>)]) -> Vec<u8> {
    let r: Vec<(usize, &[u8])> = ram.iter().map(|(a, b)| (*a, b.as_slice())).collect();
    spc(prog, dsp, &r)
}

fn energy(s: &[i16]) -> f64 { s.iter().map(|&x| (x as f64).powi(2)).sum::<f64>() / s.len().max(1) as f64 }

const LOOP: &[u8] = &[0x2F, 0xFE]; // BRA $0200

#[test]
fn kon_from_snapshot_plays_a_tone() {
    let f = build(LOOP, &tone_regs(&[(0x4C, 0x01)]), &tone_ram());
    let s = render(&f, 16000);
    assert!(energy(&s) > 1e5, "tone energy {}", energy(&s));
    // a sine of period 32: the left channel crosses zero about every 16 frames
    let l: Vec<i16> = s.iter().step_by(2).copied().collect();
    let crossings = l[4000..12000].windows(2).filter(|w| (w[0] < 0) != (w[1] < 0)).count();
    assert!((450..=550).contains(&crossings), "crossings {crossings}");
}

#[test]
fn cpu_keys_on_and_off() {
    // KON voice 0, wait on timer 0 (8 kHz / 200 = 40 Hz) ~ 10 ticks, then KOFF
    let prog = [
        0x8F, 0xC8, 0xFA, // mov $FA,#200   timer 0 target
        0x8F, 0x01, 0xF1, // mov $F1,#$01   timer 0 on
        0x8F, 0x4C, 0xF2, // mov $F2,#$4C
        0x8F, 0x01, 0xF3, // mov $F3,#$01   KON
        0x8F, 0x0A, 0x10, // mov $10,#10
        0xE4, 0xFD, //       wait: mov a,$FD   (the counter; reading clears it)
        0xF0, 0xFC, //       beq wait
        0x6E, 0x10, 0xF9, // dbnz $10,wait
        0x8F, 0x5C, 0xF2, // mov $F2,#$5C
        0x8F, 0x01, 0xF3, // mov $F3,#$01   KOFF
        0x2F, 0xFE, //       bra *
    ];
    let f = build(&prog, &tone_regs(&[]), &tone_ram());
    let s = render(&f, 32000);
    let early = energy(&s[2 * 2000..2 * 6000]);
    let late = energy(&s[2 * 24000..2 * 32000]);
    assert!(early > 1e5, "on {early}");
    assert!(late < 1.0, "off {late}");
}

#[test]
fn echo_noise_pmon_and_gain_paths() {
    let base = tone_regs(&[(0x4C, 0x07)]);
    let mut regs = base.clone();
    // voice 1: same sample, GAIN direct; noise on voice 2, pitch modulation on voice 1
    regs.extend_from_slice(&[(0x10, 0x40), (0x11, 0x40), (0x13, 0x08), (0x15, 0x00), (0x17, 0x7F)]);
    regs.extend_from_slice(&[(0x20, 0x30), (0x21, 0x30), (0x23, 0x10), (0x25, 0x00), (0x27, 0xDF)]);
    regs.extend_from_slice(&[(0x2D, 0x02), (0x3D, 0x04), (0x6C, 0x10)]);
    // echo: ESA $8000, 32 ms, feedback, a low-pass FIR, echo volume, voices 0 and 1 to echo
    regs.extend_from_slice(&[(0x6D, 0x80), (0x7D, 0x01), (0x0D, 0x40), (0x2C, 0x50), (0x3C, 0x50), (0x4D, 0x03)]);
    regs.extend_from_slice(&[(0x0F, 0x7F), (0x1F, 0x00), (0x2F, 0x00), (0x3F, 0x00), (0x4F, 0x00), (0x5F, 0x00), (0x6F, 0x00), (0x7F, 0x00)]);
    let with = render(&build(LOOP, &regs, &tone_ram()), 32000);
    let mut dry = regs.clone();
    dry.push((0x6C, 0x30)); // echo writes off
    let without = render(&build(LOOP, &dry, &tone_ram()), 32000);
    assert!(energy(&with) > 1e5 && energy(&without) > 1e5);
    assert_ne!(with, without, "echo must change the output");
    // deterministic
    assert_eq!(with, render(&build(LOOP, &regs, &tone_ram()), 32000));
}

#[test]
fn cpu_arithmetic() {
    // results stored to $10..: DIV, MUL, ADC with carry, DAA, XCN, ADDW, a TCALL / RET round trip
    let prog = [
        0x8D, 0x12, 0xE8, 0x34, 0xCD, 0x56, 0x9E, 0xC4, 0x10, 0xCB, 0x11, // YA=$1234 / X=$56 -> A,Y
        0x8D, 0x12, 0xE8, 0x34, 0xCF, 0xC4, 0x12, 0xCB, 0x13, // $12*$34 -> YA
        0x80, 0xE8, 0xF0, 0x88, 0x20, 0xC4, 0x14, // SETC; $F0+$20+1 -> $11, carry
        0xE8, 0x00, 0x88, 0x00, 0xC4, 0x15, // A = 0 + 0 + C(1) = 1
        0x60, 0xE8, 0x19, 0x88, 0x28, 0xDF, 0xC4, 0x16, // CLRC; $19+$28 = $41, DAA -> $47
        0xE8, 0xA5, 0x9F, 0xC4, 0x17, // XCN $A5 -> $5A
        0x8F, 0xFF, 0x20, 0x8F, 0x00, 0x21, 0xE8, 0x01, 0x8D, 0x00, 0x7A, 0x20, 0xDA, 0x18, // YA = $00FF + 1 -> $0100
        0x01, // TCALL 0 -> [$FFDE]
        0x8F, 0x77, 0x1A, // mov $1A,#$77 (after return)
        0x2F, 0xFE,
    ];
    let sub = [0x8F, 0x66, 0x1B, 0x6F]; // mov $1B,#$66; ret
    let mut f = build(&prog, &[], &[(0x600, sub.to_vec()), (0xFFDE, vec![0x00, 0x06])]);
    f[0x100 + 0xF1] = 0x00; // ROM off so $FFDE is RAM
    let mut a = Apu::load(&f);
    let mut out = vec![0i16; 64];
    for _ in 0..10 { assert!(!a.play(&mut out)); }
    let r = a.ram();
    assert_eq!((r[0x10], r[0x11]), (0x36, 0x10), "DIV");
    assert_eq!((r[0x12], r[0x13]), (0xA8, 0x03), "MUL");
    assert_eq!(r[0x14], 0x11, "ADC");
    assert_eq!(r[0x15], 0x01, "ADC carry in");
    assert_eq!(r[0x16], 0x47, "DAA");
    assert_eq!(r[0x17], 0x5A, "XCN");
    assert_eq!((r[0x18], r[0x19]), (0x00, 0x01), "ADDW");
    assert_eq!((r[0x1A], r[0x1B]), (0x77, 0x66), "TCALL/RET");
}

#[test]
fn stop_ends_the_track() {
    let f = build(&[0xFF], &tone_regs(&[(0x4C, 0x01)]), &tone_ram());
    let s = render(&f, 8000);
    assert!(s[4000..].iter().all(|&x| x == 0));
}

#[test]
fn tags_text_binary_xid6() {
    let mut h = vec![0u8; 0x100];
    h[0x23] = 26;
    h[0x2E..0x2E + 5].copy_from_slice(b"Title");
    h[0x4E..0x4E + 4].copy_from_slice(b"Game");
    h[0x6E..0x6E + 6].copy_from_slice(b"Dumper");
    // text layout: "252" seconds, "19000" ms, artist at 0xB1
    h[0xA9..0xAC].copy_from_slice(b"252");
    h[0xAC..0xB1].copy_from_slice(b"19000");
    h[0xB1..0xB5].copy_from_slice(b"repl");
    let t = parse_tags(&h, &[]);
    assert_eq!((t.len_secs, t.fade_ms, t.artist.as_str(), t.song.as_str(), t.game.as_str()), (252, 19000, "repl", "Title", "Game"));
    assert_eq!(timing(&t), (252_000, 19_000));

    // binary layout: 165 s, 10000 ms, artist at 0xB0
    let mut b = h.clone();
    b[0xA9..0xB5].fill(0);
    b[0xA9] = 165;
    b[0xAC..0xB0].copy_from_slice(&10000u32.to_le_bytes());
    b[0xB0..0xB4].copy_from_slice(b"Bart");
    let t = parse_tags(&b, &[]);
    assert_eq!((t.len_secs, t.fade_ms, t.artist.as_str()), (165, 10000, "Bart"));

    // no play time: gme's 2:30 + 8 s
    let mut n = h.clone();
    n[0xA9..0xB1].fill(0);
    assert_eq!(timing(&parse_tags(&n, &[])), (150_000, 8_000));
    // play time without a fade: 50 ms
    let mut z = h.clone();
    z[0xAC..0xB1].copy_from_slice(b"0\0\0\0\0");
    assert_eq!(timing(&parse_tags(&z, &[])), (252_000, 50));

    // xid6: song / game / artist override, OST track 7, disc 2, year 1995; one block unpadded
    let mut x = b"xid6\0\0\0\0".to_vec();
    let mut blk = |id: u8, typ: u8, data: u16, payload: &[u8], pad: bool| {
        x.extend_from_slice(&[id, typ]);
        x.extend_from_slice(&data.to_le_bytes());
        x.extend_from_slice(payload);
        if pad { while x.len() % 4 != 0 { x.push(0); } }
    };
    blk(0x01, 1, 6, b"Song!\0", true);
    blk(0x02, 1, 5, b"Gamez", true);
    blk(0x03, 1, 3, b"Art", false);
    blk(0x12, 0, 7 << 8, &[], true);
    blk(0x11, 0, 2, &[], true);
    blk(0x14, 0, 1995, &[], true);
    let size = (x.len() - 8) as u32;
    x[4..8].copy_from_slice(&size.to_le_bytes());
    let t = parse_tags(&h, &x);
    assert_eq!((t.song.as_str(), t.game.as_str(), t.artist.as_str(), t.track, t.disc, t.year), ("Song!", "Gamez", "Art", 7, 2, 1995));
    let i = info(&t);
    assert_eq!((i.title.as_str(), i.album.as_str(), i.artist.as_str(), i.track, i.disc, i.year.as_str()), ("Song!", "Gamez", "Art", 7, 2, "1995"));
    assert!((i.secs - 271.0).abs() < 1e-9);
}

#[test]
fn shift_jis_half_width() {
    assert_eq!(text(b"\xD0\xB8\xB0 X\0junk"), "ﾐｸｰ X");
    // "初音ミク" in Shift-JIS
    assert_eq!(text(b"\x8F\x89\x89\xB9\x83\x7E\x83\x4E"), "初音ミク");
    assert_eq!(text(b"Caf\xE9"), "Café");
    assert_eq!(text("Ünï".as_bytes()), "Ünï");
}

fn temp_file(name: &str, data: &[u8]) -> PathBuf {
    let p = std::env::temp_dir().join(format!("grovr_spc_test_{}_{name}", std::process::id()));
    std::fs::write(&p, data).unwrap();
    p
}

fn decode_all(path: &Path, at: f64, max: usize) -> (Vec<f32>, u64) {
    let (mut s, first) = open(path, at).unwrap();
    let mut out = Vec::new();
    let mut v = Vec::new();
    while out.len() < max * 2 && { v.clear(); s.read(&mut v) } {
        assert!(v.len() <= 16384 * 2);
        out.extend_from_slice(&v);
    }
    (out, first)
}

#[test]
fn seeks_land_on_the_continuous_decode() {
    // 40 s with a 1 s fade: the KON / KOFF program keeps changing state
    let mut f = build(LOOP, &tone_regs(&[(0x4C, 0x01), (0x2D, 0x00)]), &tone_ram());
    f[0x23] = 26;
    f[0xA9..0xAB].copy_from_slice(b"40");
    f[0xAC..0xB0].copy_from_slice(b"1000");
    let p = temp_file("seek.spc", &f);
    let (all, _) = decode_all(&p, 0.0, usize::MAX);
    assert_eq!(all.len(), 41 * 32000 * 2);
    for at in [0.0, 0.004, 1.0, 3.21, 15.0, 15.003, 29.999, 40.5, 41.0, 99.0] {
        let (part, first) = decode_all(&p, at, 20000);
        let want = ((at * 32000f64).round() as u64).min(41 * 32000);
        assert_eq!(first, want, "{at}");
        let n = part.len();
        assert_eq!(&part[..], &all[want as usize * 2..want as usize * 2 + n], "seek {at}");
    }
    let _ = std::fs::remove_file(&p);
}

#[test]
fn corrupt_files_dont_panic_or_hang() {
    let mut x = 0x2545_F491u32;
    let mut rnd = move || { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x };
    for round in 0..12 {
        let mut f = build(LOOP, &[], &[]);
        for b in f[0x25..].iter_mut() { *b = rnd() as u8; }
        if round % 3 == 0 { f[0x100 + 0xF1] = 0x87; } // ROM and timers on
        let t = std::time::Instant::now();
        let s = render(&f, 32000 * 3);
        assert_eq!(s.len(), 32000 * 3 * 2);
        assert!(t.elapsed().as_secs_f32() < 20.0);
        let _ = parse_tags(&f[..0x100], &f[0x10180..]);
    }
    // truncated / wrong files are refused
    let p = temp_file("short.spc", &build(LOOP, &[], &[])[..0x10000]);
    assert!(open(&p, 0.0).is_err());
    assert!(probe(&p).is_none());
    let _ = std::fs::remove_file(&p);
    // a garbage xid6 trailer
    let mut f = build(LOOP, &[], &[]);
    f.extend_from_slice(b"xid6\xFF\xFF\xFF\xFF\x01\x01\xFF\xFFab");
    let _ = parse_tags(&f[..0x100], &f[XID6_AT..]);
}

/// SPC_DECODE=<file>[@secs]=<out.f32>;… decodes like RT_DECODE (run with --nocapture)
#[test]
fn decode_env() {
    let Ok(v) = std::env::var("SPC_DECODE") else { return };
    for job in v.split(';').filter(|j| !j.is_empty()) {
        let (src, dst) = job.rsplit_once('=').unwrap();
        let (file, at) = match src.rsplit_once('@') { Some((f, t)) if t.parse::<f64>().is_ok() => (f, t.parse().unwrap()), _ => (src, 0.0) };
        let t = std::time::Instant::now();
        let (out, first) = decode_all(Path::new(file), at, usize::MAX);
        let secs = t.elapsed().as_secs_f64();
        std::fs::write(dst, out.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>()).unwrap();
        println!("{file}: from frame {first}, {} frames in {secs:.2} s ({:.0}x)", out.len() / 2, out.len() as f64 / 2.0 / 32000.0 / secs);
    }
}

/// SPC_PROBE=<file>;… prints what probe finds (run with --nocapture)
#[test]
fn probe_env() {
    let Ok(v) = std::env::var("SPC_PROBE") else { return };
    for p in v.split(';').filter(|p| !p.is_empty()) {
        println!("{p}: {:?}", probe(Path::new(p)));
    }
}
