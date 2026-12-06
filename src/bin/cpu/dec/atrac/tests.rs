use super::*;

/// The whole decode of a file from `at` seconds, interleaved.
fn decode_all(path: &Path, at: f64) -> (Vec<f32>, u64, usize) {
    let (mut s, first) = open(path, at).unwrap();
    let mut v = Vec::new();
    while s.read(&mut v) {}
    (v, first, s.channels() as usize)
}

/// ATRAC_DECODE=<file>=<out.f32>;… decodes like RT_DECODE does (run with --nocapture);
/// ATRAC3_OLDBANDS=1 / ATRAC9_OLDCURVE=1 reproduce FFmpeg 8.0's ATRAC3 band count and ATRAC9 allocation curve
/// (both fixed later) for comparing with that release.
#[test]
fn decode_env() {
    let Ok(v) = std::env::var("ATRAC_DECODE") else { return };
    if std::env::var("ATRAC3_OLDBANDS").is_ok() { at3::OLD_BANDS.store(true, std::sync::atomic::Ordering::Relaxed); }
    if std::env::var("ATRAC9_OLDCURVE").is_ok() { at9::OLD_CURVE.store(true, std::sync::atomic::Ordering::Relaxed); }
    for job in v.split(';').filter(|j| !j.is_empty()) {
        let (src, out) = job.rsplit_once('=').unwrap();
        let t = std::time::Instant::now();
        let (pcm, _, ch) = decode_all(Path::new(src), 0.0);
        println!("{src}: {} frames x {ch} in {:?}", pcm.len() / ch, t.elapsed());
        std::fs::write(out, pcm.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>()).unwrap();
    }
}

fn files(var: &str) -> Vec<String> {
    std::env::var(var).map(|v| v.split(';').filter(|p| !p.is_empty()).map(String::from).collect()).unwrap_or_default()
}

/// ATRAC_SEEK=<file>;… : seeks to several points must give exactly the samples a full decode has there
#[test]
fn seek_env() {
    for p in files("ATRAC_SEEK") {
        let path = Path::new(&p);
        let (full, _, ch) = decode_all(path, 0.0);
        let rate = open(path, 0.0).unwrap().0.rate() as f64;
        let len = (full.len() / ch) as f64 / rate;
        let mut worst = 0usize;
        for at in [0.0, 0.0101, 0.37, len / 3.0, len / 2.0 + 0.0123, len * 0.9, len - 0.01, len + 5.0] {
            let (part, first, _) = decode_all(path, at);
            let want = ((at * rate).round() as u64).min((full.len() / ch) as u64);
            assert_eq!(first, want, "{p} @{at}: landed on {first}, wanted {want}");
            let rest = &full[first as usize * ch..];
            assert_eq!(part.len(), rest.len(), "{p} @{at}: length");
            let diff = part.iter().zip(rest).filter(|(a, b)| a.to_bits() != b.to_bits()).count();
            worst = worst.max(diff);
        }
        println!("{p}: {:.2} s, 8 seeks, samples differing from the full decode: {worst}", len);
    }
}

/// ATRAC_PROBE=<file>;… prints what probe finds (run with --nocapture)
#[test]
fn probe_env() {
    for p in files("ATRAC_PROBE") {
        let i = probe(Path::new(&p));
        println!("{p}: sniff_wav {} {:?}", sniff_wav(Path::new(&p)), i.map(|i| (i.secs, i.title, i.artist, i.album, i.year, i.track, i.art.map(|a| a.len()))));
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u32 { self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17; (self.0 >> 32) as u32 }
}

/// ATRAC_CORRUPT=<file>;… : truncated and damaged copies must open / probe / play to the end without a panic
/// or an endless stream
#[test]
fn corrupt_env() {
    let dir = std::env::temp_dir().join(format!("grovr_atrac_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut r = Rng(0x2545_F491_4F6C_DD1D);
    for p in files("ATRAC_CORRUPT") {
        let src = std::fs::read(&p).unwrap();
        let ext = Path::new(&p).extension().unwrap().to_str().unwrap().to_string();
        let (full, _, ch) = decode_all(Path::new(&p), 0.0);
        let limit = full.len() / ch + 1_000_000;
        let mut cases = 0;
        for k in 0..24 {
            let mut b = src.clone();
            match k % 4 {
                0 => b.truncate((src.len() as u64 * (r.next() as u64 % 1000) / 1000) as usize),
                1 => { for _ in 0..1 + r.next() % 64 { let i = r.next() as usize % b.len(); b[i] ^= 1 << (r.next() % 8); } }
                2 => { let at = r.next() as usize % b.len(); let n = (r.next() as usize % 4096).min(b.len() - at); for x in &mut b[at..at + n] { *x = r.next() as u8; } }
                _ => { let at = r.next() as usize % 300.min(b.len()); for x in b[at..].iter_mut().take(16) { *x = r.next() as u8; } }
            }
            let f = dir.join(format!("c{k}.{ext}"));
            std::fs::write(&f, &b).unwrap();
            let _ = probe(&f);
            for at in [0.0, 1.5] {
                if let Ok((mut s, _)) = open(&f, at) {
                    let mut v = Vec::new();
                    let mut frames = 0usize;
                    while { v.clear(); s.read(&mut v) } {
                        assert!(!v.is_empty() && v.len() % s.channels() as usize == 0);
                        assert!(v.iter().all(|x| x.is_finite()), "{p} case {k}: non-finite output");
                        frames += v.len() / s.channels() as usize;
                        assert!(frames <= limit, "{p} case {k}: stream doesn't end");
                    }
                }
            }
            cases += 1;
        }
        println!("{p}: {cases} damaged copies played without a panic");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Random packets into every codec: no panics, finite output
#[test]
fn garbage_packets() {
    let mut r = Rng(0x9E37_79B9_7F4A_7C15);
    let mut codecs: Vec<(Box<dyn Codec>, usize, usize, usize)> = vec![
        (Box::new(at1::At1::new(2)), 2, 424, 512),
        (Box::new(at3::At3::new(2, 384, false)), 2, 384, 1024),
        (Box::new(at3::At3::new(2, 192, true)), 2, 192, 1024),
        (Box::new(at3p::At3p::new(1).unwrap()), 1, 376, 2048),
        (Box::new(at3p::At3p::new(2).unwrap()), 2, 1488, 2048),
        (Box::new(at3p::At3p::new(6).unwrap()), 6, 2048, 2048),
        (Box::new(at3p::At3p::new(8).unwrap()), 8, 4096, 2048),
    ];
    // ATRAC9: (sample rate index, block layout, frame bytes, superframe index)
    for (sri, layout, fb, sfi) in [(6u32, 2u32, 384u32, 2u32), (7, 0, 256, 0), (3, 3, 1024, 2), (12, 5, 512, 2), (7, 4, 2048, 0), (1, 1, 64, 2)] {
        let word = 0xFEu32 << 24 | sri << 20 | layout << 17 | (fb - 1) << 5 | sfi << 3;
        let c = at9::Config::parse(&word.to_be_bytes()).unwrap();
        let (ch, spf) = (c.channels(), c.spf());
        codecs.push((Box::new(at9::At9::new(&c, 0)), ch, (fb << sfi) as usize, spf));
    }
    for (c, ch, block, spf) in codecs.iter_mut() {
        let mut out = vec![vec![0f32; *spf]; *ch];
        for k in 0..300 {
            let mut pkt: Vec<u8> = (0..*block).map(|_| r.next() as u8).collect();
            if k % 3 == 0 { pkt[0] &= 0x7F; } // ATRAC3plus: a valid start bit
            if k % 5 == 0 { pkt.truncate(r.next() as usize % *block); }
            if k % 7 == 0 { pkt.iter_mut().for_each(|x| *x = 0); }
            if c.decode(&pkt, &mut out) { assert!(out.iter().flatten().all(|x| x.is_finite())); }
        }
    }
}

/// AT3P_MC=<stereo ATRAC3plus .oma>=<out.oma> builds a 5.1 OMA from it (no multichannel samples are public):
/// each frame is the stereo unit (front L/R), a silent mono unit (centre), the same stereo unit again
/// (back L/R) and another silent mono unit (LFE), so a reference decoder can be compared on the 5.1 layout.
#[test]
fn build_multichannel() {
    let Ok(v) = std::env::var("AT3P_MC") else { return };
    let (src, dst) = v.split_once('=').unwrap();
    let (s, mut f) = parse(Path::new(src), false).unwrap();
    assert_eq!((s.kind, s.ch), (Kind::At3p, 2));
    let mut d = at3p::At3p::new(2).unwrap();
    let mut bits: Vec<bool> = Vec::new();
    let mut frames: Vec<Vec<bool>> = Vec::new();
    let mut pkt = vec![0u8; s.block];
    f.seek(SeekFrom::Start(s.data_at)).unwrap();
    while f.read_exact(&mut pkt).is_ok() {
        let Some((a, b)) = d.first_unit_bits(&pkt) else { break };
        let unit: Vec<bool> = (a..b).map(|i| pkt[i / 8] >> (7 - i % 8) & 1 != 0).collect();
        // a silent mono unit: id 0, 1 quant unit, not muted, word length coded directly (0), no window / gain /
        // tone / noise data
        let mono: Vec<bool> = "00" .chars().chain("00000".chars()).chain("0".chars()).chain("00".chars()).chain("000".chars())
            .chain("0000".chars()).map(|c| c == '1').collect();
        bits.clear();
        bits.push(false);
        bits.extend(&unit);
        bits.extend(&mono);
        bits.extend(&unit);
        bits.extend(&mono);
        bits.extend([true, true]);
        frames.push(bits.clone());
    }
    let longest = frames.iter().map(|b| b.len()).max().unwrap();
    let size = (longest.div_ceil(8) + 7) / 8 * 8 + 8;
    assert!(size <= 8192);
    let mut out = vec![0u8; 96];
    out[0..3].copy_from_slice(b"EA3");
    out[3] = 3;
    out[5] = 96;
    out[6] = 0xFF;
    out[7] = 0xFF;
    out[32] = 1;
    let params: u32 = (1 << 13) | (5 << 10) | ((size as u32 - 8) / 8);
    out[33..36].copy_from_slice(&params.to_be_bytes()[1..]);
    for b in &frames {
        let mut fr = vec![0u8; size];
        for (i, &bit) in b.iter().enumerate() { if bit { fr[i / 8] |= 0x80 >> (i % 8); } }
        out.extend(fr);
    }
    std::fs::write(dst, out).unwrap();
    println!("{dst}: {} frames of {size} bytes", frames.len());
}
