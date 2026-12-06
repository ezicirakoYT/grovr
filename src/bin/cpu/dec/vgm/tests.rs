//! Synthetic VGM register logs (built here, byte by byte) checked against the chips' documented behaviour: note
//! frequencies from each chip's frequency formula (within a cent), envelope rates, sample playback rates through
//! ROM / RAM / DAC streams, length / loop / fade / GD3, seeking, gzip, and damaged files.
use super::*;

/// A VGM file under construction: header fields, commands, the 44.1 kHz time written so far.
struct V { h: Vec<u8>, c: Vec<u8>, t: u64, lp: Option<(usize, u64)> }

impl V {
    fn new() -> V {
        let mut h = vec![0u8; 0x100];
        h[0..4].copy_from_slice(b"Vgm ");
        h[8..12].copy_from_slice(&0x171u32.to_le_bytes());
        h[0x34..0x38].copy_from_slice(&(0x100u32 - 0x34).to_le_bytes());
        V { h, c: Vec::new(), t: 0, lp: None }
    }
    fn clock(&mut self, off: usize, hz: u32) -> &mut Self { self.h[off..off + 4].copy_from_slice(&hz.to_le_bytes()); self }
    fn hb(&mut self, off: usize, v: u8) -> &mut Self { self.h[off] = v; self }
    fn wait(&mut self, mut n: u64) -> &mut Self {
        self.t += n;
        while n > 0 { let w = n.min(65535); self.c.push(0x61); self.c.extend_from_slice(&(w as u16).to_le_bytes()); n -= w; }
        self
    }
    fn b(&mut self, bytes: &[u8]) -> &mut Self { self.c.extend_from_slice(bytes); self }
    fn w(&mut self, cmd: u8, a: u8, d: u8) -> &mut Self { self.b(&[cmd, a, d]) }
    fn block(&mut self, ty: u8, data: &[u8]) -> &mut Self {
        self.b(&[0x67, 0x66, ty]);
        self.c.extend_from_slice(&(data.len() as u32).to_le_bytes());
        self.b(data)
    }
    fn rom(&mut self, ty: u8, total: u32, start: u32, data: &[u8]) -> &mut Self {
        let mut d = total.to_le_bytes().to_vec();
        d.extend_from_slice(&start.to_le_bytes());
        d.extend_from_slice(data);
        self.block(ty, &d)
    }
    fn mark_loop(&mut self) -> &mut Self { self.lp = Some((self.c.len(), self.t)); self }
    fn build(&self, gd3: Option<&[&str]>) -> Vec<u8> {
        let mut d = self.h.clone();
        d.extend_from_slice(&self.c);
        d.push(0x66);
        d[0x18..0x1c].copy_from_slice(&(self.t as u32).to_le_bytes());
        if let Some((at, t)) = self.lp {
            d[0x1c..0x20].copy_from_slice(&((0x100 + at - 0x1c) as u32).to_le_bytes());
            d[0x20..0x24].copy_from_slice(&((self.t - t) as u32).to_le_bytes());
        }
        if let Some(g) = gd3 {
            let at = d.len();
            d[0x14..0x18].copy_from_slice(&((at - 0x14) as u32).to_le_bytes());
            let mut body = Vec::new();
            for s in g { for u in s.encode_utf16() { body.extend_from_slice(&u.to_le_bytes()); } body.extend_from_slice(&[0, 0]); }
            d.extend_from_slice(b"Gd3 ");
            d.extend_from_slice(&0x100u32.to_le_bytes());
            d.extend_from_slice(&(body.len() as u32).to_le_bytes());
            d.extend_from_slice(&body);
        }
        let eof = d.len() as u32 - 4;
        d[4..8].copy_from_slice(&eof.to_le_bytes());
        d
    }
}

/// Decodes a VGM held in memory from `at` seconds: (interleaved stereo, first frame).
fn decode(d: Vec<u8>, at: f64) -> (Vec<f32>, u64) {
    let mut v = Vgm::new(d).unwrap();
    let f = ((at * 44100.0).round() as u64).min(v.frames);
    v.skip(f);
    let mut out = Vec::new();
    while v.read(&mut out) {}
    (out, f)
}

fn mono(x: &[f32]) -> Vec<f64> { x.chunks(2).map(|c| (c[0] + c[1]) as f64 * 0.5).collect() }

/// The frequency of a periodic signal over x[a..b] (seconds), by interpolated falling zero crossings, each
/// counted only after the signal has risen above +0.5 × its RMS (so quantisation noise can't add crossings).
fn pitch(x: &[f64], a: f64, b: f64) -> f64 {
    let s = &x[(a * 44100.0) as usize..(b * 44100.0) as usize];
    let mean = s.iter().sum::<f64>() / s.len() as f64;
    let rms = (s.iter().map(|v| (v - mean) * (v - mean)).sum::<f64>() / s.len() as f64).sqrt();
    let mut t = Vec::new();
    let mut armed = false;
    for i in 0..s.len() - 1 {
        let (p, q) = (s[i] - mean, s[i + 1] - mean);
        if p > 0.5 * rms { armed = true; }
        if armed && p >= 0.0 && q < 0.0 { t.push(i as f64 + p / (p - q)); armed = false; }
    }
    assert!(t.len() > 10, "no tone ({} crossings)", t.len());
    44100.0 * (t.len() - 1) as f64 / (t[t.len() - 1] - t[0])
}

fn cents(f: f64, want: f64) -> f64 { 1200.0 * (f / want).log2() }

fn check_pitch(d: Vec<u8>, want: f64, what: &str) {
    let (o, _) = decode(d, 0.0);
    let x = mono(&o);
    let f = pitch(&x, 0.3, (x.len() as f64 / 44100.0) - 0.2);
    let c = cents(f, want);
    println!("{what}: {f:.4} Hz, want {want:.4} ({c:+.3} cents)");
    assert!(c.abs() < 1.0, "{what}: {f} Hz vs {want} Hz ({c} cents)");
}

/// 10 ms RMS in dB.
fn env_db(x: &[f64]) -> Vec<f64> { x.chunks(441).map(|c| 10.0 * (c.iter().map(|v| v * v).sum::<f64>() / c.len() as f64 + 1e-20).log10()).collect() }

// ---- the PSGs

#[test]
fn sn76489_tone_and_noise() {
    // tone 0, period 254: f = clock / (32 × 254)
    let mut v = V::new();
    v.clock(0x0c, 3579545).b(&[0x50, 0x80 | 14, 0x50, 254 >> 4, 0x50, 0x90]).wait(44100 * 2);
    check_pitch(v.build(None), 3579545.0 / (32.0 * 254.0), "SN76489 tone");
    // the Sega white-noise LFSR (taps 0 and 3, 16 bits) repeats every 57337 shifts
    let mut s = psg::Sn::new(0x0009, 16, 0);
    s.write(0, 0, 0xe4); // white noise, N/512
    s.write(0, 0, 0xf0); // noise at full volume
    let mut seen = Vec::new();
    let mut buf = vec![[0f32; 2]; 32];
    for _ in 0..140000 { s.render(&mut buf); seen.push(buf[31][0] > 0.0); }
    let period = (1..70000).find(|&p| (0..2000).all(|i| seen[1000 + i] == seen[1000 + i + p])).unwrap();
    println!("SN76489 noise period: {period} shifts");
    assert_eq!(period, 57337);
}

#[test]
fn game_gear_stereo() {
    let mut v = V::new();
    v.clock(0x0c, 3579545).b(&[0x4f, 0x10]).b(&[0x50, 0x80 | 14, 0x50, 254 >> 4, 0x50, 0x90]).wait(22050);
    let (o, _) = decode(v.build(None), 0.0);
    let (l, r): (f64, f64) = o.chunks(2).fold((0.0, 0.0), |a, c| (a.0 + (c[0] as f64).abs(), a.1 + (c[1] as f64).abs()));
    assert!(l > 100.0 && r == 0.0, "left {l} right {r}");
}

#[test]
fn ay8910_tone_and_envelope() {
    let mut v = V::new();
    v.clock(0x74, 1789773).w(0xa0, 7, 0x3e).w(0xa0, 8, 15).w(0xa0, 0, 254).w(0xa0, 1, 0).wait(88200);
    check_pitch(v.build(None), 1789773.0 / (16.0 * 254.0), "AY-3-8910 tone");
    // sawtooth envelope (shape 0x0C), EP = 16: one ramp per 256 × EP clocks
    let mut v = V::new();
    v.clock(0x74, 1789773).w(0xa0, 7, 0x3f).w(0xa0, 8, 0x10).w(0xa0, 11, 16).w(0xa0, 12, 0).w(0xa0, 13, 0x0c).wait(88200);
    check_pitch(v.build(None), 1789773.0 / (256.0 * 16.0), "AY-3-8910 envelope");
    // the same on a YM2149 (32-step envelope, same period)
    let mut v = V::new();
    v.clock(0x74, 1789773).hb(0x78, 0x10).w(0xa0, 7, 0x3f).w(0xa0, 8, 0x10).w(0xa0, 11, 16).w(0xa0, 12, 0).w(0xa0, 13, 0x0c).wait(88200);
    check_pitch(v.build(None), 1789773.0 / (256.0 * 16.0), "YM2149 envelope");
}

// ---- OPN family

/// A pure sine on channel `ch` of an OPN chip: algorithm 7, only S4 sounding (registers via `cmd`).
fn opn_sine(v: &mut V, cmd: u8, ch: u8, block: u8, fnum: u16, d1r: u8) {
    for (i, tl) in [0x7f, 0x7f, 0x7f, 0x00].iter().enumerate() {
        let o = ch + 4 * i as u8;
        v.w(cmd, 0x30 + o, 0x01).w(cmd, 0x40 + o, *tl).w(cmd, 0x50 + o, 0x1f).w(cmd, 0x60 + o, d1r).w(cmd, 0x70 + o, 0).w(cmd, 0x80 + o, if d1r != 0 { 0xff } else { 0x0f }).w(cmd, 0x90 + o, 0);
    }
    v.w(cmd, 0xb0 + ch, 7).w(cmd, 0xb4 + ch, 0xc0).w(cmd, 0xa4 + ch, block << 3 | (fnum >> 8) as u8).w(cmd, 0xa0 + ch, fnum as u8);
}

#[test]
fn ym2612_pitch() {
    let fs = 7670453.0 / 144.0;
    for (block, fnum) in [(4u8, 1083u16), (2, 1300), (6, 700)] {
        let mut v = V::new();
        v.clock(0x2c, 7670453);
        opn_sine(&mut v, 0x52, 0, block, fnum, 0);
        v.w(0x52, 0x28, 0xf0).wait(88200);
        check_pitch(v.build(None), fnum as f64 * (1u32 << block) as f64 * fs / (1u32 << 21) as f64, "YM2612 sine");
    }
}

#[test]
fn ym2612_decay_rate() {
    // D1R 16 at block 4 / F-number 1083 (key code 18, KS 0 adds 18 >> 3 = 2): rate 34, which adds 6/8 of an
    // attenuation step (0.0941 dB) every 8 envelope clocks, one envelope clock per 3 samples
    let fs = 7670453.0 / 144.0;
    let mut v = V::new();
    v.clock(0x2c, 7670453 | 0x8000_0000); // a YM3438: no DAC ladder offset under the decay
    opn_sine(&mut v, 0x52, 0, 4, 1083, 16);
    v.w(0x52, 0x28, 0xf0).wait(44100);
    let (o, _) = decode(v.build(None), 0.0);
    let e = env_db(&mono(&o));
    // least-squares slope over 3 … 40 dB down (the 9-bit DAC's floor sits below that)
    let peak = e.iter().cloned().fold(f64::MIN, f64::max);
    let pts: Vec<(f64, f64)> = e.iter().enumerate().filter(|(_, &d)| d < peak - 3.0 && d > peak - 40.0).map(|(i, &d)| (i as f64 * 0.01, d)).collect();
    let n = pts.len() as f64;
    let (mx, my) = (pts.iter().map(|p| p.0).sum::<f64>() / n, pts.iter().map(|p| p.1).sum::<f64>() / n);
    let slope = -pts.iter().map(|p| (p.0 - mx) * (p.1 - my)).sum::<f64>() / pts.iter().map(|p| (p.0 - mx) * (p.0 - mx)).sum::<f64>();
    let want = 0.75 / 24.0 * fs * (4.0 / 256.0 * 20.0 * 2f64.log10());
    println!("YM2612 decay: {slope:.2} dB/s, want {want:.2}");
    assert!((slope / want - 1.0).abs() < 0.03);
}

#[test]
fn ym2612_dac_paths() {
    // 0x8n writes from the data bank: a 16-step square, one byte per sample: 44100 / 16 Hz
    let mut v = V::new();
    v.clock(0x2c, 7670453).w(0x52, 0x2b, 0x80).w(0x53, 0xb6, 0xc0);
    let sq: Vec<u8> = (0..44100).map(|i| if i % 16 < 8 { 0xc0 } else { 0x40 }).collect();
    v.block(0x00, &sq).b(&[0xe0, 0, 0, 0, 0]);
    for _ in 0..44100 { v.b(&[0x81]); }
    v.t += 44100;
    check_pitch(v.build(None), 44100.0 / 16.0, "YM2612 DAC via 0x8n");
    // the DAC stream control: the same bank at 8000 Hz, so 500 Hz
    let mut v = V::new();
    v.clock(0x2c, 7670453).w(0x52, 0x2b, 0x80).w(0x53, 0xb6, 0xc0);
    v.block(0x00, &sq);
    v.b(&[0x90, 0, 0x02, 0x00, 0x2a, 0x91, 0, 0x00, 1, 0, 0x92, 0]).b(&8000u32.to_le_bytes()).b(&[0x95, 0, 0, 0, 0]).wait(88200);
    check_pitch(v.build(None), 500.0, "YM2612 DAC stream");
}

#[test]
fn ym2203_fm_and_ssg() {
    let clk = 3993600u32;
    let mut v = V::new();
    v.clock(0x44, clk);
    opn_sine(&mut v, 0x55, 0, 4, 1083, 0);
    v.w(0x55, 0x28, 0xf0).wait(88200);
    check_pitch(v.build(None), 1083.0 * 16.0 * (clk as f64 / 72.0) / (1u32 << 21) as f64, "YM2203 FM");
    let mut v = V::new();
    v.clock(0x44, clk).w(0x55, 7, 0x3e).w(0x55, 8, 15).w(0x55, 0, (284 & 0xff) as u8).w(0x55, 1, 1).wait(88200);
    check_pitch(v.build(None), clk as f64 / 4.0 / (16.0 * 284.0), "YM2203 SSG");
}

/// Greedy encoders for the ADPCM flavours (each chooses the nibble whose decoded value comes closest).
fn enc_b(x: &[f64]) -> Vec<u8> {
    let (mut acc, mut step) = (0i32, 127i32);
    let mut nib = Vec::new();
    for &s in x {
        let best = (0..16u8).min_by_key(|&n| { let mut d = (2 * (n as i32 & 7) + 1) * step / 8; if n & 8 != 0 { d = -d; } ((acc + d).clamp(-32768, 32767) - s as i32).abs() }).unwrap();
        let mut d = (2 * (best as i32 & 7) + 1) * step / 8;
        if best & 8 != 0 { d = -d; }
        acc = (acc + d).clamp(-32768, 32767);
        step = (step * [57, 57, 57, 57, 77, 102, 128, 153][(best & 7) as usize] / 64).clamp(127, 24576);
        nib.push(best);
    }
    nib.chunks(2).map(|p| p[0] << 4 | p.get(1).copied().unwrap_or(0)).collect()
}
const OKI_STEPS: [i32; 49] = [16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66, 73, 80, 88, 97, 107, 118, 130, 143, 157,
    173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449, 494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552];
fn enc_oki(x: &[f64], inc: [i32; 8], hi_first: bool) -> Vec<u8> {
    let (mut acc, mut idx) = (0i32, 0usize);
    let mut nib = Vec::new();
    for &s in x {
        let dv = |n: u8| { let sv = OKI_STEPS[idx]; let mut d = sv / 8; if n & 4 != 0 { d += sv; } if n & 2 != 0 { d += sv / 2; } if n & 1 != 0 { d += sv / 4; } if n & 8 != 0 { -d } else { d } };
        let best = (0..16u8).min_by_key(|&n| ((acc + dv(n)).clamp(-2048, 2047) - s as i32).abs()).unwrap();
        acc = (acc + dv(best)).clamp(-2048, 2047);
        idx = (idx as i32 + inc[(best & 7) as usize]).clamp(0, 48) as usize;
        nib.push(best);
    }
    nib.chunks(2).map(|p| { let (a, b) = (p[0], p.get(1).copied().unwrap_or(0)); if hi_first { a << 4 | b } else { b << 4 | a } }).collect()
}
fn sine(n: usize, period: f64, amp: f64) -> Vec<f64> { (0..n).map(|i| amp * (2.0 * std::f64::consts::PI * i as f64 / period).sin()).collect() }

#[test]
fn ym2608_fm_and_adpcm_b() {
    let clk = 7987200u32;
    let fs = clk as f64 / 144.0;
    let mut v = V::new();
    v.clock(0x48, clk);
    opn_sine(&mut v, 0x57, 1, 4, 1083, 0); // channel 5, on the second port
    v.w(0x56, 0x28, 0xf5).wait(88200);
    check_pitch(v.build(None), 1083.0 * 16.0 * fs / (1u32 << 21) as f64, "YM2608 FM ch5");
    // ADPCM-B from its memory: a sine of 64 samples played at delta-N 0x8000 (half the FM rate)
    let data = enc_b(&sine(64 * 1024, 64.0, 8000.0));
    let mut v = V::new();
    v.clock(0x48, clk).rom(0x81, 0x40000, 0, &data);
    let end = (data.len() / 32 - 1) as u16;
    v.w(0x57, 0x01, 0xc2).w(0x57, 0x02, 0).w(0x57, 0x03, 0).w(0x57, 0x04, end as u8).w(0x57, 0x05, (end >> 8) as u8)
        .w(0x57, 0x09, 0x00).w(0x57, 0x0a, 0x80).w(0x57, 0x0b, 0xff).w(0x57, 0x00, 0xb0).wait(88200);
    check_pitch(v.build(None), fs / 2.0 / 64.0, "YM2608 ADPCM-B");
}

#[test]
fn ym2610_adpcm_a_and_b() {
    let clk = 8000000u32;
    let fs = clk as f64 / 144.0;
    // ADPCM-A at a third of the FM rate: a sine of 37 samples
    let mut x = sine(37 * 400, 37.0, 1000.0);
    x.truncate(x.len() & !511);
    let data = enc_oki_a(&x);
    let mut v = V::new();
    v.clock(0x4c, clk).rom(0x82, 0x100000, 0, &data);
    let end = (data.len() / 256 - 1) as u16;
    v.w(0x59, 0x01, 0x3f).w(0x59, 0x08, 0xdf).w(0x59, 0x10, 0).w(0x59, 0x18, 0).w(0x59, 0x20, end as u8).w(0x59, 0x28, (end >> 8) as u8).w(0x59, 0x00, 0x01).wait(30000);
    check_pitch(v.build(None), fs / 3.0 / 37.0, "YM2610 ADPCM-A");
    // ADPCM-B (port 0, 0x10-0x1C)
    let data = enc_b(&sine(64 * 1024, 64.0, 8000.0));
    let mut v = V::new();
    v.clock(0x4c, clk).rom(0x83, 0x100000, 0, &data);
    let end = (data.len() / 256 - 1) as u16;
    v.w(0x58, 0x11, 0xc0).w(0x58, 0x12, 0).w(0x58, 0x13, 0).w(0x58, 0x14, end as u8).w(0x58, 0x15, (end >> 8) as u8)
        .w(0x58, 0x19, 0x00).w(0x58, 0x1a, 0x80).w(0x58, 0x1b, 0xff).w(0x58, 0x10, 0x90).wait(88200);
    check_pitch(v.build(None), fs / 2.0 / 64.0, "YM2610 ADPCM-B");
}

fn enc_oki_a(x: &[f64]) -> Vec<u8> {
    // YM2610 ADPCM-A: OKI steps, (2n+1)·step/8 deltas, 12-bit wrap, its own index table; high nibble first
    let (mut acc, mut idx) = (0i32, 0usize);
    let mut nib = Vec::new();
    for &s in x {
        let dv = |n: u8| { let mut d = (2 * (n as i32 & 7) + 1) * OKI_STEPS[idx] / 8; if n & 8 != 0 { d = -d; } d };
        let best = (0..16u8).min_by_key(|&n| ((acc + dv(n)) - s as i32).abs()).unwrap();
        acc += dv(best);
        idx = (idx as i32 + [-1, -1, -1, -1, 2, 5, 7, 9][(best & 7) as usize]).clamp(0, 48) as usize;
        nib.push(best);
    }
    nib.chunks(2).map(|p| p[0] << 4 | p[1]).collect()
}

// ---- OPM, OPLL, OPL

#[test]
fn ym2151_pitch() {
    for (kc, kf, want) in [(0x4au8, 0u8, 440.0), (0x4a, 32, 440.0 * 2f64.powf(0.5 / 12.0)), (0x2e, 0, 440.0 * 2f64.powf(-21.0 / 12.0)), (0x6c, 0, 440.0 * 2f64.powf(25.0 / 12.0))] {
        let mut v = V::new();
        v.clock(0x30, 3579545).w(0x54, 0x20, 0xc7).w(0x54, 0x28, kc).w(0x54, 0x30, kf << 2);
        for (i, tl) in [0x7f, 0x7f, 0x7f, 0x00].iter().enumerate() {
            let o = 8 * i as u8;
            v.w(0x54, 0x40 + o, 1).w(0x54, 0x60 + o, *tl).w(0x54, 0x80 + o, 0x1f).w(0x54, 0xa0 + o, 0).w(0x54, 0xc0 + o, 0).w(0x54, 0xe0 + o, 0x0f);
        }
        v.w(0x54, 0x08, 0x78).wait(88200);
        check_pitch(v.build(None), want, "YM2151 sine");
    }
}

#[test]
fn ym2413_pitch_and_instruments() {
    let fs = 3579545.0 / 72.0;
    // the user instrument as a plain sine: silent modulator (AR 0), sustained carrier
    let mut v = V::new();
    v.clock(0x10, 3579545);
    for (i, b) in [0x01u8, 0x21, 0x3f, 0x00, 0x00, 0xf0, 0x00, 0x0f].iter().enumerate() { v.w(0x51, i as u8, *b); }
    v.w(0x51, 0x30, 0x00).w(0x51, 0x10, (288 & 0xff) as u8).w(0x51, 0x20, 0x10 | 4 << 1 | 1).wait(88200);
    check_pitch(v.build(None), 288.0 * fs * 8.0 / (1u32 << 18) as f64, "YM2413 sine");
    // a built-in instrument sounds, at its note's pitch (strongest periodicity), and stays inside ±1
    let mut v = V::new();
    v.clock(0x10, 3579545).w(0x51, 0x30, 0x30).w(0x51, 0x10, (288 & 0xff) as u8).w(0x51, 0x20, 0x10 | 4 << 1 | 1).wait(44100);
    let (o, _) = decode(v.build(None), 0.0);
    let peak = o.iter().fold(0f32, |m, v| m.max(v.abs()));
    assert!(peak > 0.02 && peak <= 1.0, "piano peak {peak}");
}

#[test]
fn opl_pitch() {
    let fs = 3579545.0 / 72.0;
    let opl = |v: &mut V, cmd: u8, extra: &[(u8, u8)]| {
        for &(r, d) in extra { v.w(cmd, r, d); }
        v.w(cmd, 0x20, 0x01).w(cmd, 0x40, 0x3f).w(cmd, 0x60, 0x00).w(cmd, 0x23, 0x21).w(cmd, 0x43, 0x00).w(cmd, 0x63, 0xf0).w(cmd, 0x83, 0x0f)
            .w(cmd, 0xc0, 0x30).w(cmd, 0xa0, (577 & 0xff) as u8).w(cmd, 0xb0, 0x20 | 4 << 2 | (577 >> 8) as u8);
    };
    let want = 577.0 * fs * 16.0 / (1u32 << 20) as f64;
    let mut v = V::new();
    v.clock(0x50, 3579545);
    opl(&mut v, 0x5a, &[]);
    v.wait(88200);
    check_pitch(v.build(None), want, "YM3812 sine");
    let mut v = V::new();
    v.clock(0x5c, 14318180).w(0x5f, 0x05, 0x01);
    opl(&mut v, 0x5e, &[]);
    v.wait(88200);
    check_pitch(v.build(None), want, "YMF262 sine");
}

// ---- PCM

#[test]
fn segapcm_rom_playback() {
    // 4 cycles of a 64-sample sine in a 256-byte loop, half a byte per sample at clock / 128
    let rom: Vec<u8> = (0..256).map(|i| (128.0 + 100.0 * (2.0 * std::f64::consts::PI * i as f64 / 64.0).sin()).round() as u8).collect();
    let mut v = V::new();
    v.clock(0x38, 4000000).clock(0x3c, 0x0070_000c).rom(0x80, 0x10000, 0, &rom);
    for (r, d) in [(0x02u16, 0x7fu8), (0x03, 0x7f), (0x04, 0), (0x05, 0), (0x06, 0), (0x07, 0x80), (0x84, 0), (0x85, 0), (0x86, 0x00)] {
        v.b(&[0xc0, r as u8, (r >> 8) as u8, d]);
    }
    v.wait(88200);
    check_pitch(v.build(None), 4000000.0 / 128.0 * 0.5 / 64.0, "Sega PCM");
}

#[test]
fn rf5c68_ram_playback() {
    let mut ram: Vec<u8> = (0..4096).map(|i| {
        let s = (100.0 * (2.0 * std::f64::consts::PI * i as f64 / 64.0).sin()).round() as i32;
        if s >= 0 { 0x80 | s as u8 } else { (-s) as u8 }
    }).collect();
    ram.push(0xff);
    let mut ramblk = vec![0u8, 0];
    ramblk.extend_from_slice(&ram);
    let mut v = V::new();
    v.clock(0x40, 12500000).w(0xb0, 0x07, 0xc0).block(0xc0, &ramblk);
    for (r, d) in [(0x00u8, 0xffu8), (0x01, 0xff), (0x02, 0x00), (0x03, 0x08), (0x04, 0), (0x05, 0), (0x06, 0), (0x08, 0xfe)] { v.w(0xb0, r, d); }
    v.wait(88200);
    check_pitch(v.build(None), 12500000.0 / 384.0 / 64.0, "RF5C68");
}

#[test]
fn okim6295_phrase() {
    // pin 7 high: clock / 132 = 8000 Hz; phrase 1 is a 1 kHz sine
    let data = enc_oki(&sine(16000, 8.0, 1200.0), [-1, -1, -1, -1, 2, 4, 6, 8], true);
    let mut rom = vec![0u8; 0x400];
    let (s, e) = (0x400u32, 0x400 + data.len() as u32 - 1);
    rom[8..14].copy_from_slice(&[(s >> 16) as u8, (s >> 8) as u8, s as u8, (e >> 16) as u8, (e >> 8) as u8, e as u8]);
    rom.extend_from_slice(&data);
    let mut v = V::new();
    v.clock(0x98, 1056000 | 0x8000_0000).rom(0x8b, 0x40000, 0, &rom).w(0xb8, 0, 0x81).w(0xb8, 0, 0x10).wait(80000);
    check_pitch(v.build(None), 1000.0, "OKIM6295");
}

#[test]
fn okim6258_dac_stream() {
    // clock / 512 = 8000 Hz, fed 4000 bytes a second by a DAC stream from bank 4: a 16-sample sine, 500 Hz
    let data = enc_oki(&sine(32000, 16.0, 1200.0), [-1, -1, -1, -1, 2, 4, 6, 8], false);
    let mut v = V::new();
    v.clock(0x90, 4096000).hb(0x94, 0x02).block(0x04, &data).w(0xb7, 0x00, 0x02);
    v.b(&[0x90, 0, 0x17, 0x00, 0x01, 0x91, 0, 0x04, 1, 0, 0x92, 0]).b(&4000u32.to_le_bytes()).b(&[0x93, 0, 0, 0, 0, 0, 0x03, 0, 0, 0, 0]).wait(88200);
    check_pitch(v.build(None), 500.0, "OKIM6258 via DAC stream");
}

// ---- consoles

#[test]
fn huc6280_wavetable() {
    let mut v = V::new();
    v.clock(0xa4, 3579545).w(0xb9, 0, 0).w(0xb9, 1, 0xff).w(0xb9, 4, 0x00);
    for i in 0..32 { v.w(0xb9, 6, (15.5 + 15.0 * (2.0 * std::f64::consts::PI * i as f64 / 32.0).sin()).round() as u8); }
    v.w(0xb9, 2, 254).w(0xb9, 3, 0).w(0xb9, 5, 0xff).w(0xb9, 4, 0x9f).wait(88200);
    check_pitch(v.build(None), 3579545.0 / (32.0 * 254.0), "HuC6280");
}

#[test]
fn nes_apu_pulse_and_triangle() {
    let mut v = V::new();
    v.clock(0x84, 1789773).w(0xb4, 0x15, 0x0f).w(0xb4, 0x00, 0xbf).w(0xb4, 0x01, 0x08).w(0xb4, 0x02, 253).w(0xb4, 0x03, 0x08).wait(88200);
    check_pitch(v.build(None), 1789773.0 / (16.0 * 254.0), "NES pulse");
    let mut v = V::new();
    v.clock(0x84, 1789773).w(0xb4, 0x15, 0x0f).w(0xb4, 0x08, 0xff).w(0xb4, 0x0a, 126).w(0xb4, 0x0b, 0x08).wait(88200);
    check_pitch(v.build(None), 1789773.0 / (32.0 * 127.0), "NES triangle");
}

#[test]
fn gameboy_pulse_and_wave() {
    let mut v = V::new();
    v.clock(0x80, 4194304).w(0xb3, 0x16, 0x80).w(0xb3, 0x14, 0x77).w(0xb3, 0x15, 0xff)
        .w(0xb3, 0x06, 0x80).w(0xb3, 0x07, 0xf0).w(0xb3, 0x08, (1750 & 0xff) as u8).w(0xb3, 0x09, 0x80 | (1750 >> 8) as u8).wait(88200);
    check_pitch(v.build(None), 131072.0 / (2048.0 - 1750.0), "Game Boy pulse");
    let mut v = V::new();
    v.clock(0x80, 4194304).w(0xb3, 0x16, 0x80).w(0xb3, 0x14, 0x77).w(0xb3, 0x15, 0xff);
    for i in 0..16u8 {
        let s = |k: f64| (7.5 + 7.0 * (2.0 * std::f64::consts::PI * k / 32.0).sin()).round() as u8;
        v.w(0xb3, 0x20 + i, s(2.0 * i as f64) << 4 | s(2.0 * i as f64 + 1.0));
    }
    v.w(0xb3, 0x0a, 0x80).w(0xb3, 0x0c, 0x20).w(0xb3, 0x0d, (1899 & 0xff) as u8).w(0xb3, 0x0e, 0x80 | (1899 >> 8) as u8).wait(88200);
    check_pitch(v.build(None), 65536.0 / (2048.0 - 1899.0), "Game Boy wave");
}

// ---- the container

fn loop_file() -> V {
    let mut v = V::new();
    v.clock(0x0c, 3579545).b(&[0x50, 0x80 | 14, 0x50, 254 >> 4, 0x50, 0x92]).wait(44100).mark_loop();
    v.b(&[0x50, 0x80 | 10, 0x50, 202 >> 4]).wait(22050).b(&[0x50, 0x80 | 10, 0x50, 170 >> 4]).wait(22050);
    v
}

#[test]
fn length_loop_fade_and_tags() {
    let g = ["Loop Test", "ループ", "", "ゲーム", "SMS", "", "", "作曲者", "22/05/1987", "", ""];
    let d = loop_file().build(Some(&g));
    // intro 1 s + 2 × loop 1 s + 10 s fade
    let (o, _) = decode(d.clone(), 0.0);
    assert_eq!(o.len() / 2, 44100 * 13);
    let x = mono(&o);
    let e = env_db(&x);
    assert!(e[250] > e[1100] + 10.0, "fading: {} → {}", e[250], e[1100]);
    assert!(x[x.len() - 100..].iter().all(|v| v.abs() < 1e-3));
    let p = std::env::temp_dir().join(format!("grovr_vgm_test_{}.vgm", std::process::id()));
    std::fs::write(&p, &d).unwrap();
    let i = probe(&p).unwrap();
    std::fs::remove_file(&p).ok();
    assert_eq!(i.secs, 13.0);
    assert_eq!(i.title, "Loop Test");
    assert_eq!(i.album, "ゲーム"); // English game name empty: the Japanese one
    assert_eq!(i.artist, "作曲者");
    assert_eq!(i.year, "1987");
    // the loop modifier doubles the loops (4 × 1 s), the loop base takes one away
    let mut v = loop_file();
    v.hb(0x7f, 0x20).hb(0x7e, 1);
    let d = v.build(None);
    let (f, _) = Hdr::parse(&d).length(&d);
    assert_eq!(f, 44100 * (1 + 3 + 10));
    // no loop: exactly the samples written
    let mut v = V::new();
    v.clock(0x0c, 3579545).b(&[0x50, 0x9f]).wait(12345);
    assert_eq!(decode(v.build(None), 0.0).0.len(), 2 * 12345);
}

/// A file with several chips, a DAC stream and a loop, for the seek checks.
fn busy_file() -> Vec<u8> {
    let mut v = V::new();
    v.clock(0x0c, 3579545).clock(0x2c, 7670453).clock(0x30, 3579545).clock(0x74, 1789773).w(0x52, 0x2b, 0x80).w(0x53, 0xb6, 0xc0);
    let pcm: Vec<u8> = (0..20000).map(|i| (128.0 + 90.0 * ((i as f64) * 0.05).sin() * ((i as f64) * 0.0003).cos()) as u8).collect();
    v.block(0x00, &pcm);
    v.b(&[0x90, 0, 0x02, 0x00, 0x2a, 0x91, 0, 0x00, 1, 0, 0x92, 0]).b(&11025u32.to_le_bytes());
    opn_sine(&mut v, 0x52, 0, 4, 1083, 3);
    v.mark_loop();
    for step in 0..24u32 {
        v.b(&[0x50, 0x80 | (step as u8 & 15), 0x50, ((100 + 7 * step) >> 4) as u8, 0x50, 0x90 | (step as u8 % 8)]);
        v.w(0x52, 0x28, 0x00).w(0x52, 0xa4, 0x20 | (step % 3) as u8).w(0x52, 0xa0, (step * 37) as u8).w(0x52, 0x28, 0xf0);
        v.w(0x54, 0x20, 0xc4).w(0x54, 0x28, 0x40 + (step % 12) as u8).w(0x54, 0x60, 0x10).w(0x54, 0x78, 0x00).w(0x54, 0x08, 0x78);
        v.w(0xa0, 7, 0x3e).w(0xa0, 8, 12).w(0xa0, 0, (step * 11) as u8).w(0xa0, 1, 1);
        if step % 6 == 0 { v.b(&[0x95, 0, 0, 0, if step % 12 == 0 { 0x01 } else { 0 }]); }
        if step % 6 == 4 { v.b(&[0x94, 0]); }
        for _ in 0..3 { v.b(&[0x7f, 0x73]).t += 16 + 4; }
        v.wait(5000 - 60);
    }
    v.build(None)
}

#[test]
fn seeks_match_continuous() {
    let d = busy_file();
    let (full, _) = decode(d.clone(), 0.0);
    assert!(full.iter().any(|v| v.abs() > 0.01));
    for at in [0.0, 0.5, 1.2345, 2.71, 3.0001, 4.4, 9.99] {
        let (part, f) = decode(d.clone(), at);
        assert_eq!(f, (at * 44100f64).round() as u64);
        let want = &full[2 * f as usize..];
        assert_eq!(part.len(), want.len(), "at {at}");
        let same = part.iter().zip(want).all(|(a, b)| a.to_bits() == b.to_bits());
        assert!(same, "seek to {at} differs");
    }
}

#[test]
fn gzip_vgz() {
    let d = loop_file().build(None);
    let stored = {
        // gzip with stored blocks, the simplest DEFLATE
        let mut g = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
        for (i, c) in d.chunks(1000).enumerate() {
            let last = (i + 1) * 1000 >= d.len();
            g.push(last as u8);
            g.extend_from_slice(&(c.len() as u16).to_le_bytes());
            g.extend_from_slice(&(!(c.len() as u16)).to_le_bytes());
            g.extend_from_slice(c);
        }
        g.extend_from_slice(&[0; 8]);
        g
    };
    assert_eq!(inflate::gunzip(&stored, MAX_FILE).unwrap(), d);
    // fixed-Huffman literals and a match: "abcabcabc" as zlib -9 writes it
    let fixed = [0x4b, 0x4c, 0x4a, 0x4e, 0x04, 0x23, 0x00];
    assert_eq!(inflate::inflate(&fixed, 100), b"abcabcabc");
    // a dynamic-Huffman block (zlib -9 of 1500 bytes from an LCG with a skewed alphabet)
    let hex: String = [
        "3d5489b6ec2008fbd6406b17ad75fbfff3123af79dd9ea281092200ce01b38cc7787dd1bdc67831bccf9f7cb1f33efb812d7",
        "7a7103da315b9bbdd94ce1991f47ecf161157e69d92a70015ab2005eb38aaa334ce9a3a22c20e9a01222b12c4a1f3670aa2c",
        "836d3966ec5f13f52cb0ab6c4c9008aab7e9c96ee5b68e9cb110b05ee120ee3eddfa6357e456edfb2db73a7bb01ecbcd711b",
        "f251e0273231b1e575c4d987fd3494cbf86def030c477bddd6fd43caa6d7856538bf8e3b967b1f2841a500b95ac4260eb84c",
        "a46f5a7754532c84d1d5177327e5f31dfbad3d82618e66edd2b98b074b5418e27310e112bf3e120f2774c3a7c5b2088e4ff7",
        "441c77ac0cbb09dbf0d0c52c53c26afb4f7592573cbf6765a5460e8e415e1ff3b59bb5e09da4b83f597688e4f06c6b0c3558",
        "b55704c4335347e7983207377ab2e70ab2eca91f238f09b5401936b7336c54f1f31f2560d8612ff38d2c8991b768aff5199c",
        "33721b455c1092d95e1b1eb3e2bb054c594efeac245d42fc19dba7123bf38a1309c38d59b9b005bfb776caa33cc163daa467",
        "dd7f5edef9731bcdb87288a9fffd3d8a08743bf0116e6167a35d50127dd7d24755b025dad7ff194120f0081a102631609720",
        "2c715069be93f4f26d45f5347e3c76992c5aed745a9b314a3cfe3ad482e12bbcc03487b28fd00c95131a334789de7cf2f0ed",
        "5e937292ccb237b9a770805e2ac4683247393d6c5e8606e34d5c56e145ead1f2a5e9e3b16ef7d53069374bba3d62f0e4e9d6",
        "3e6670640f17c26acc7dd5f3dcc3165c974f3804fdb23d9f8a493cb2f22cccf79b25c6fcf2603ce00d61df7d43c41a9fd37e",
        "73e0ce6923019a2fcd864a929b5e42cf231cf7cd70138d81780b997941942702d48d359dc929129c04d42c55d562e3e9a7a4",
        "7ceea16c7eb11d71fddddf9cd0a422f49b04a9446b9c9a5e648faabb5f4e25c5e10f6509e554f5f830b77095ea90d806b934",
        "d8c137009259b705dad35c54cee87ff66f10c218ff00",
    ].concat();
    let dynamic: Vec<u8> = (0..hex.len() / 2).map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap()).collect();
    assert_eq!((dynamic[0] >> 1) & 3, 2);
    let mut x = 1u64;
    let want: Vec<u8> = (0..1500).map(|_| {
        x = (x * 1103515245 + 12345) & 0x7fff_ffff;
        let v = (x >> 16) % 100;
        97 + if v < 40 { 0 } else if v < 60 { 1 } else if v < 70 { 2 } else { (v % 20) as u8 }
    }).collect();
    assert_eq!(inflate::inflate(&dynamic, 10000), want);
}

#[test]
fn damaged_files_dont_panic_or_hang() {
    let base = busy_file();
    let mut seed = 0x1234_5678u64;
    let mut rnd = || { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed };
    let t = std::time::Instant::now();
    for k in 0..200 {
        let mut d = base.clone();
        match k % 4 {
            0 => { let n = (rnd() % d.len() as u64) as usize; d.truncate(n.max(0x40)); }
            1 => for _ in 0..8 { let i = (rnd() % d.len() as u64) as usize; d[i] = rnd() as u8; },
            2 => for _ in 0..4 { let i = 0x0c + (rnd() % 0xf0) as usize; d[i] = rnd() as u8; },
            _ => { let i = 0x100 + (rnd() % (d.len() - 0x100) as u64) as usize; for j in i..(i + 64).min(d.len()) { d[j] = rnd() as u8; } }
        }
        if let Ok(mut v) = Vgm::new(d) {
            let mut out = Vec::new();
            for _ in 0..12 { out.clear(); if !v.read(&mut out) { break; } }
            assert!(out.iter().all(|x| x.is_finite() && x.abs() <= 1.0));
        }
    }
    println!("200 damaged files in {:?}", t.elapsed());
}

