//! End-to-end tests: synthetic SMFs rendered on Windows' gm.dls (skipped where it's missing) and on a synthetic
//! SoundFont, checked for timing, pitch, seeking, the pedal, polyphony and robustness.
use super::smf::tests::{smf as mk, tempo};
use super::*;
use std::sync::Arc;

fn gm() -> Option<Arc<bank::Bank>> {
    let p = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into())).join(r"System32\drivers\gm.dls");
    if !p.is_file() { eprintln!("no gm.dls: skipped"); return None; }
    static B: std::sync::OnceLock<Arc<bank::Bank>> = std::sync::OnceLock::new();
    Some(B.get_or_init(|| Arc::new(bank::load(&p).unwrap())).clone())
}

/// Renders a whole song from `at` seconds: interleaved stereo.
fn render(file: &[u8], b: &Arc<bank::Bank>, at: f64) -> Vec<f32> {
    let (mut m, _) = start(smf::parse(file).unwrap(), b.clone(), at);
    let mut out = Vec::new();
    while m.read(&mut out) {}
    out
}
fn mono(x: &[f32]) -> Vec<f32> { x.chunks_exact(2).map(|f| f[0] + f[1]).collect() }

/// The pitch near `hz` in cents relative to it: the normalized autocorrelation's peak within ±3 % of the period,
/// refined by a parabola.
fn cents_off(x: &[f32], hz: f64) -> f64 {
    let p = RATE as f64 / hz;
    let (lo, hi) = ((p * 0.97) as usize, (p * 1.03) as usize + 1);
    let n = x.len() - hi - 1;
    let ac = |lag: usize| -> f64 {
        let (mut s, mut e0, mut e1) = (0.0f64, 0.0f64, 0.0f64);
        for i in 0..n { s += x[i] as f64 * x[i + lag] as f64; e0 += (x[i] as f64).powi(2); e1 += (x[i + lag] as f64).powi(2); }
        s / (e0 * e1).sqrt().max(1e-30)
    };
    let v: Vec<f64> = (lo - 1..=hi + 1).map(ac).collect();
    let k = (1..v.len() - 1).max_by(|&a, &b| v[a].partial_cmp(&v[b]).unwrap()).unwrap();
    let d = 0.5 * (v[k - 1] - v[k + 1]) / (v[k - 1] - 2.0 * v[k] + v[k + 1]);
    let lag = (lo - 1 + k) as f64 + d;
    1200.0 * (p / lag).log2()
}

/// The first frame in [from, to) louder than `thr` × that span's peak.
fn onset(x: &[f32], from: usize, to: usize, thr: f32) -> usize {
    let pk = x[from..to].iter().fold(0f32, |m, v| m.max(v.abs()));
    from + x[from..to].iter().position(|v| v.abs() > pk * thr).unwrap_or(to - from)
}

fn ev(b: &[u8]) -> Vec<u8> { b.to_vec() }
const DRY: [[u8; 3]; 2] = [[0xB0, 91, 0], [0xB0, 93, 0]];

#[test]
fn gm_dls_every_instrument() {
    let Some(b) = gm() else { return };
    let melodic = b.presets.keys().filter(|k| *k >> 16 == 0).count();
    let drums = b.presets.keys().filter(|k| *k >> 16 == 1).count();
    let regions: usize = b.presets.values().map(|p| p.len()).sum();
    println!("gm.dls: {melodic} melodic instruments ({} GM programs), {drums} drum kits, {regions} regions, {} samples",
        (0..128).filter(|&p| b.presets.contains_key(&bank::key(false, 0, p))).count(), b.samples.len());
    assert_eq!((0..128).filter(|&p| b.presets.contains_key(&bank::key(false, 0, p))).count(), 128);
    assert!(drums >= 1 && b.presets.contains_key(&bank::key(true, 0, 0)));
    // every region's sample reads and isn't silent
    for (k, p) in &b.presets {
        for r in p.iter() {
            let s = b.sample(r.sample).expect("sample");
            assert!(s.len() > 4 && s.iter().any(|&v| v != 0), "preset {k:x}");
            assert!(r.end as usize <= s.len() - 4 && r.loop_end <= r.end);
        }
    }
}

#[test]
fn timing_across_tempo_changes() {
    let Some(b) = gm() else { return };
    // 480 ppq; tempo 120 → 75 → 150 bpm; a woodblock (115) every 300 ticks, running status
    let t0 = vec![(0, tempo(500_000)), (1920, tempo(800_000)), (1920, tempo(400_000))];
    let mut t1 = vec![(0, vec![0xC0, 115]), (0, ev(&DRY[0])), (0, ev(&DRY[1])), (0, vec![0x90, 72, 110])];
    let mut ticks = vec![0u64];
    for i in 1..20 { t1.push((40, vec![72, 0])); t1.push((260, vec![72, 110])); ticks.push(i * 300); }
    t1.push((40, vec![72, 0]));
    let x = mono(&render(&mk(1, 480, &[t0, t1]), &b, 0.0));
    let secs = |t: u64| -> f64 {
        let (a, b2) = (t.min(1920) as f64, t.clamp(1920, 3840) as f64 - 1920.0);
        a * 0.5 / 480.0 + b2 * 0.8 / 480.0 + t.saturating_sub(3840) as f64 * 0.4 / 480.0
    };
    for &t in &ticks {
        let want = (secs(t) * RATE as f64).round() as usize;
        let got = onset(&x, want.saturating_sub(400), want + 800, 0.01);
        let err = (got as f64 - want as f64) / RATE as f64 * 1000.0;
        assert!(err.abs() < 1.0, "tick {t}: onset off by {err:.3} ms");
    }
}

#[test]
fn pitch_and_bends() {
    let Some(b) = gm() else { return };
    // organ (19) A4 plain, bent +4096 (+1 semitone at ±2), then RPN 0 = 12 semitones and bent 8191 / −4096
    let mut t = vec![(0, tempo(500_000)), (0, vec![0xC0, 19]), (0, ev(&DRY[0])), (0, ev(&DRY[1]))];
    let bends: [(i32, f64); 4] = [(0, 0.0), (4096, 100.0), (8191, 1200.0 * 8191.0 / 8192.0), (-4096, -600.0)];
    for (i, &(bv, _)) in bends.iter().enumerate() {
        if i == 2 { t.extend([(0, vec![0xB0, 101, 0]), (0, vec![0xB0, 100, 0]), (0, vec![0xB0, 6, 12]), (0, vec![0xB0, 38, 0])]); }
        let v = (bv + 8192) as u32;
        t.push((0, vec![0xE0, (v & 0x7F) as u8, (v >> 7) as u8]));
        t.push((if i == 0 { 10 } else { 410 }, vec![0x90, 69, 100]));
        t.push((1500, vec![0x80, 69, 0]));
    }
    let x = mono(&render(&mk(0, 480, &[t]), &b, 0.0));
    for (i, &(_, c)) in bends.iter().enumerate() {
        let at = (i as f64 * (1910.0 / 960.0) + 0.4) * RATE as f64;
        let seg = &x[at as usize..at as usize + RATE as usize / 2];
        let off = cents_off(seg, 440.0 * (c / 1200.0).exp2());
        println!("bend {c:+.1} cents: off by {off:+.2} cents");
        assert!(off.abs() < 5.0);
    }
}

#[test]
fn formats_and_smpte() {
    let Some(b) = gm() else { return };
    let notes = vec![(0, vec![0xC0, 0]), (0, vec![0x90, 60, 100]), (480, vec![0x80, 60, 0])];
    let a = render(&mk(0, 480, &[notes.clone()]), &b, 0.0);
    let c = render(&mk(1, 480, &[vec![(0, tempo(500_000))], notes.clone()]), &b, 0.0);
    assert_eq!(a, c);
    // format 2: only the first track plays
    let d = render(&mk(2, 480, &[notes.clone(), vec![(0, vec![0x91, 40, 127]), (4800, vec![0x81, 40, 0])]]), &b, 0.0);
    assert_eq!(a, d);
    // SMPTE 30 fps × 16 = 480 ticks/s: one second per 480 ticks (vs 0.5 s at 120 bpm)
    let e = render(&mk(0, ((-30i8 as u8 as u16) << 8) | 16, &[notes]), &b, 0.0);
    assert_eq!(e.len() / 2, (RATE + TAIL as u32) as usize);
    assert_eq!(a.len() / 2, (RATE / 2 + TAIL as u32) as usize);
}

#[test]
fn seek_matches_continuous() {
    let Some(b) = gm() else { return };
    // strings, piano with pedal, drums; reverb + chorus on
    let mut t = vec![(0u32, tempo(500_000)), (0, vec![0xC0, 48]), (0, vec![0xC1, 0]), (0, vec![0xB0, 93, 60]), (0, vec![0xB1, 91, 80])];
    let mut ev = Vec::new();
    for i in 0..32u64 {
        let k = 48 + (i * 5 % 24) as u8;
        ev.push((i * 240, vec![0x90, k, 90]));
        ev.push((i * 240 + 1000, vec![0x80, k, 0]));
        ev.push((i * 240, vec![0x91, k + 12, 80]));
        ev.push((i * 240 + 120, vec![0x81, k + 12, 0]));
        ev.push((i * 240, vec![0x99, 36 + (i % 3) as u8 * 2, 100]));
        if i % 8 == 0 { ev.push((i * 240, vec![0xB1, 64, 127])); ev.push((i * 240 + 900, vec![0xB1, 64, 0])); }
    }
    ev.sort_by_key(|e| e.0);
    let mut last = 0;
    for (tk, e) in ev { t.push(((tk - last) as u32, e)); last = tk; }
    let file = mk(0, 480, &[t]);
    let full = render(&file, &b, 0.0);
    for at in [0.75, 2.0, 3.31, 5.5, 8.0] {
        let part = render(&file, &b, at);
        let f0 = (at * RATE as f64).round() as usize;
        assert_eq!(part.len() / 2, full.len() / 2 - f0);
        let tail = &full[f0 * 2..];
        let (mut err, mut sig) = (0.0f64, 0.0f64);
        for (a, b) in part.iter().zip(tail) { err += ((a - b) as f64).powi(2); sig += (*b as f64).powi(2); }
        let snr = 10.0 * (sig / err.max(1e-30)).log10();
        println!("seek {at}s: SNR vs continuous {snr:.1} dB");
        assert!(snr > 60.0, "seek {at}: {snr:.1} dB");
    }
}

#[test]
fn sustain_pedal_holds() {
    let Some(b) = gm() else { return };
    // organ (sustains forever while held): pedal down, a short note, pedal up after 1 s
    let t = vec![(0, vec![0xC0, 19]), (0, ev(&DRY[0])), (0, ev(&DRY[1])), (0, vec![0xB0, 64, 127]), (0, vec![0x90, 60, 100]), (48, vec![0x80, 60, 0]), (912, vec![0xB0, 64, 0])];
    let x = mono(&render(&mk(0, 480, &[t]), &b, 0.0));
    let rms = |a: f64, b2: f64| { let s = &x[(a * RATE as f64) as usize..(b2 * RATE as f64) as usize]; (s.iter().map(|v| (v * v) as f64).sum::<f64>() / s.len() as f64).sqrt() };
    let (held, after) = (rms(0.7, 0.9), rms(2.5, 2.9));
    println!("pedal: held {held:.4}, after release {after:.6}");
    assert!(held > 0.01 && after < held * 0.01);
}

#[test]
fn polyphony_and_stealing() {
    let Some(b) = gm() else { return };
    // 16 channels × 16 notes at once on strings: more than the polyphony
    let mut t = vec![(0u32, tempo(500_000))];
    for c in 0..16u8 { if c != 9 { t.push((0, vec![0xC0 | c, 48])); } }
    for c in 0..16u8 { for k in 0..16u8 { t.push((0, vec![0x90 | c, 40 + k * 2, 100])); } }
    t.push((960, vec![0xB0, 123, 0]));
    let song = smf::parse(&mk(0, 480, &[t])).unwrap();
    let (mut m, _) = start(song, b.clone(), 0.0);
    let mut out = Vec::new();
    let mut most = 0;
    while m.read(&mut out) { most = most.max(m.synth.voices()); }
    println!("voices at most {most}");
    // 240 notes held: the polyphony is full (less the drum hits that have ended), never beyond it
    assert!(most <= synth::MAX_VOICES + 64 && most >= synth::MAX_VOICES - 16);
    assert!(out.iter().all(|v| v.is_finite() && v.abs() <= 1.0));
}

#[test]
fn corrupt_files_dont_panic() {
    let Some(b) = gm() else { return };
    let base = mk(1, 96, &[vec![(0, tempo(400_000)), (0, vec![0xF0, 5, 0x7E, 0x7F, 9, 1, 0xF7])], vec![(0, vec![0xC0, 33]), (0, vec![0x90, 40, 100]), (96, vec![0x80, 40, 0]), (0, vec![0x99, 36, 100]), (10, vec![0xE0, 0, 127])]]);
    let mut x = 99u32;
    let t = std::time::Instant::now();
    for i in 0..400 {
        let mut c = base.clone();
        for _ in 0..1 + i % 6 { x ^= x << 13; x ^= x >> 17; x ^= x << 5; let j = 14 + x as usize % (c.len() - 14); c[j] = (x >> 9) as u8; }
        if i % 5 == 0 { c.truncate(14 + x as usize % (c.len() - 14)); }
        let Ok(song) = smf::parse(&c) else { continue };
        // a few seconds of each, from the start and from a seek
        for at in [0.0, 1.3] {
            let (mut m, _) = start(smf::parse(&c).unwrap(), b.clone(), at);
            let mut out = Vec::new();
            for _ in 0..12 { if !m.read(&mut out) { break; } }
            assert!(out.iter().all(|v| v.is_finite()));
        }
        drop(song);
    }
    // pure garbage
    for n in [0usize, 3, 14, 100, 5000] {
        let g: Vec<u8> = (0..n).map(|i| (i * 7919 % 251) as u8).collect();
        let _ = smf::parse(&g);
    }
    println!("400 corrupt files in {:.2} s", t.elapsed().as_secs_f32());
}

#[test]
fn probe_tags() {
    let dir = std::env::temp_dir().join("grovr_midi_test");
    let _ = std::fs::create_dir_all(&dir);
    let p = dir.join("x.kar");
    let f = mk(1, 96, &[vec![(0, vec![0xFF, 3, 4, b'S', b'o', b'n', b'g']), (0, vec![0xFF, 2, 3, b'M', b'e', b'!']), (96 * 4, vec![0xFF, 1, 1, b'x'])], vec![(0, vec![0xFF, 3, 5, b'P', b'i', b'a', b'n', b'o']), (0, vec![0x90, 60, 1]), (96, vec![0x80, 60, 0])]]);
    std::fs::write(&p, &f).unwrap();
    let i = probe(&p).unwrap();
    assert_eq!((i.title.as_str(), i.artist.as_str()), ("Song", "Me!"));
    // end of track (4 beats at 120 bpm) is within 4 s of the last note: it counts
    assert!((i.secs - (2.0 + TAIL as f64 / RATE as f64)).abs() < 1e-9);
    let _ = std::fs::remove_file(&p);
}

/// A minimal SoundFont: one preset ("Sine", bank 0 program 0) whose instrument loops a 440 Hz sine sampled at
/// 44 kHz (exactly 100 samples a cycle), with a 0.5 s release; and a drum kit (bank 128) using it too.
pub fn sine_sf2() -> Vec<u8> {
    fn chunk(id: &[u8], body: &[u8]) -> Vec<u8> { let mut v = id.to_vec(); v.extend((body.len() as u32).to_le_bytes()); v.extend(body); if body.len() % 2 == 1 { v.push(0); } v }
    fn list(ty: &[u8], parts: &[Vec<u8>]) -> Vec<u8> { let mut b = ty.to_vec(); for p in parts { b.extend(p); } chunk(b"LIST", &b) }
    fn name(s: &str) -> Vec<u8> { let mut v = s.as_bytes().to_vec(); v.resize(20, 0); v }
    let n = 1000usize;
    let mut smpl = Vec::new();
    for i in 0..n + 46 { let v = if i < n { ((i as f64 * 2.0 * std::f64::consts::PI / 100.0).sin() * 16000.0) as i16 } else { 0 }; smpl.extend(v.to_le_bytes()); }
    let mut phdr = Vec::new();
    for (nm, prog, bank, bag) in [("Sine", 0u16, 0u16, 0u16), ("Kit", 0, 128, 1), ("EOP", 0, 0, 2)] {
        phdr.extend(name(nm)); phdr.extend(prog.to_le_bytes()); phdr.extend(bank.to_le_bytes()); phdr.extend(bag.to_le_bytes()); phdr.extend([0u8; 12]);
    }
    let pbag: Vec<u8> = [(0u16, 0u16), (1, 0), (2, 0)].iter().flat_map(|(g, m)| [g.to_le_bytes(), m.to_le_bytes()].concat()).collect();
    let pgen: Vec<u8> = [(41u16, 0u16), (41, 0), (0, 0)].iter().flat_map(|(o, a)| [o.to_le_bytes(), a.to_le_bytes()].concat()).collect();
    let mut inst = name("SineInst"); inst.extend(0u16.to_le_bytes()); inst.extend(name("EOI")); inst.extend(1u16.to_le_bytes());
    let igens = [(54u16, 1u16), (38, 0xFC40 /* -960: 0.57 s */), (53, 0)];
    let ibag: Vec<u8> = [(0u16, 0u16), (igens.len() as u16, 0)].iter().flat_map(|(g, m)| [g.to_le_bytes(), m.to_le_bytes()].concat()).collect();
    let mut igen: Vec<u8> = igens.iter().flat_map(|(o, a)| [o.to_le_bytes(), a.to_le_bytes()].concat()).collect();
    igen.extend([0u8; 4]);
    let mut shdr = name("sine");
    for v in [0u32, n as u32, 100, 900, 44000] { shdr.extend(v.to_le_bytes()); }
    shdr.extend([69u8, 0]); shdr.extend(0u16.to_le_bytes()); shdr.extend(1u16.to_le_bytes());
    shdr.extend(name("EOS")); shdr.extend([0u8; 26]);
    let body = [
        b"sfbk".to_vec(),
        list(b"INFO", &[chunk(b"ifil", &[2, 0, 1, 0]), chunk(b"INAM", b"Test\0\0")]),
        list(b"sdta", &[chunk(b"smpl", &smpl)]),
        list(b"pdta", &[chunk(b"phdr", &phdr), chunk(b"pbag", &pbag), chunk(b"pmod", &[0; 10]), chunk(b"pgen", &pgen), chunk(b"inst", &inst), chunk(b"ibag", &ibag), chunk(b"imod", &[0; 10]), chunk(b"igen", &igen), chunk(b"shdr", &shdr)]),
    ].concat();
    chunk(b"RIFF", &body)
}

#[test]
fn sf2_bank_renders() {
    let dir = std::env::temp_dir().join("grovr_midi_test");
    let _ = std::fs::create_dir_all(&dir);
    let p = dir.join("sine.sf2");
    std::fs::write(&p, sine_sf2()).unwrap();
    let b = Arc::new(bank::load(&p).unwrap());
    assert!(b.presets.contains_key(&bank::key(false, 0, 0)) && b.presets.contains_key(&bank::key(true, 0, 0)));
    // A4, then E5 (+700 cents: the sample is resampled), pitch-bent C5; the loop keeps it going 1 s
    let t = vec![(0, ev(&DRY[0])), (0, ev(&DRY[1])), (0, vec![0x90, 69, 127]), (960, vec![0x80, 69, 0]), (0, vec![0x90, 76, 127]), (960, vec![0x80, 76, 0])];
    let x = mono(&render(&mk(0, 480, &[t]), &b, 0.0));
    for (i, hz) in [440.0, 440.0 * 1.4983070768766815] .iter().enumerate() {
        let at = (i as f64 * 1.0 + 0.3) * RATE as f64;
        let off = cents_off(&x[at as usize..at as usize + 20000], *hz);
        println!("sf2 sine {hz:.2} Hz: {off:+.3} cents");
        assert!(off.abs() < 1.0);
    }
    // the release (0.57 s for 100 dB) has the note well down 0.4 s after its note-off
    let lvl = |a: f64| x[(a * RATE as f64) as usize..(a * RATE as f64) as usize + 2000].iter().fold(0f32, |m, v| m.max(v.abs()));
    println!("sf2 levels: held {:.4}, +0.2 s {:.5}, +0.4 s {:.6}", lvl(1.8), lvl(2.2), lvl(2.4));
    assert!(lvl(2.4) < lvl(1.8) * 0.01 && lvl(2.2) > lvl(1.8) * 0.0001);
    let _ = std::fs::remove_file(&p);
}

/// MIDI_SF2=<file.sf2>: loads a real SoundFont, counts its presets and renders a scale on its first one
/// (run with --nocapture).
#[test]
fn sf2_env() {
    let Ok(p) = std::env::var("MIDI_SF2") else { return };
    let t = std::time::Instant::now();
    let b = Arc::new(bank::load(std::path::Path::new(&p)).unwrap());
    let melodic = b.presets.keys().filter(|k| *k >> 16 == 0).count();
    println!("{p}: {} presets ({melodic} melodic, {} kits), {} samples, loaded in {:.1} ms", b.presets.len(), b.presets.len() - melodic, b.samples.len(), t.elapsed().as_secs_f64() * 1000.0);
    let mut keys: Vec<_> = b.presets.keys().copied().collect();
    keys.sort();
    let k = keys[0];
    let mut tr = vec![(0, vec![0xB0, 0, ((k >> 8) & 0x7F) as u8]), (0, vec![0xC0, (k & 0x7F) as u8])];
    for n in [60u8, 64, 67, 72] { tr.push((0, vec![0x90, n, 100])); tr.push((400, vec![0x80, n, 0])); }
    let t = std::time::Instant::now();
    let x = render(&mk(0, 480, &[tr]), &b, 0.0);
    let peak = x.iter().fold(0f32, |m, v| m.max(v.abs()));
    println!("preset {k:x} {:?}: {:.2} s rendered in {:.1} ms, peak {peak:.3}", b.names.get(&k), x.len() as f64 / 2.0 / RATE as f64, t.elapsed().as_secs_f64() * 1000.0);
    assert!(peak > 0.001);
}

/// MIDI_PROBE=<file>;<file>… prints what probe finds (run with --nocapture).
#[test]
fn probe_env() {
    let Ok(v) = std::env::var("MIDI_PROBE") else { return };
    for p in v.split(';').filter(|p| !p.is_empty()) {
        let i = probe(std::path::Path::new(p));
        println!("{p}: {:?}", i.map(|i| (i.title, i.artist, (i.secs * 1000.0).round() / 1000.0)));
    }
}

/// MIDI_BENCH=<file.mid>: renders it and prints the speed and mean voice count (run with --nocapture).
#[test]
fn bench_env() {
    let Ok(p) = std::env::var("MIDI_BENCH") else { return };
    let Some(b) = gm() else { return };
    let song = smf::parse(&std::fs::read(&p).unwrap()).unwrap();
    let t = std::time::Instant::now();
    let (mut m, _) = start(song, b, 0.0);
    let mut out = Vec::new();
    let (mut frames, mut vsum, mut n) = (0usize, 0usize, 0usize);
    while { out.clear(); m.read(&mut out) } { frames += out.len() / 2; vsum += m.synth.voices(); n += 1; }
    let el = t.elapsed().as_secs_f64();
    println!("{p}: {:.1} s in {el:.2} s ({:.0}x realtime), mean voices {:.1}", frames as f64 / RATE as f64, frames as f64 / RATE as f64 / el, vsum as f64 / n as f64);
}
