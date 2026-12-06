//! The bit-level tools the WMA decoders share: an MSB-first bit reader, a writer for the bit reservoirs, Huffman
//! (VLC) tables, and the inverse MDCT with its sine windows.

/// A big-endian 64-bit window at byte `i` (zeros past the end).
#[inline]
fn be64(b: &[u8], i: usize) -> u64 {
    if let Some(s) = b.get(i..i + 8) {
        u64::from_be_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]])
    } else {
        let mut w = 0u64;
        for k in 0..8 { w = (w << 8) | *b.get(i + k).unwrap_or(&0) as u64; }
        w
    }
}

/// An MSB-first reader over `size` bits of a buffer. Reads past the end see the bytes after it (zeros past the
/// buffer) and the position stops 8 bits past the end, so a corrupt stream can't run away.
#[derive(Clone, Copy)]
pub struct Gb<'a> {
    pub b: &'a [u8],
    pub pos: usize,
    pub size: usize,
}

impl<'a> Gb<'a> {
    pub fn new(b: &'a [u8], bits: usize) -> Self { Gb { b, pos: 0, size: bits } }
    #[inline]
    pub fn show(&self, n: u32) -> u32 {
        if n == 0 { return 0; }
        let w = be64(self.b, self.pos >> 3) << (self.pos & 7);
        (w >> (64 - n)) as u32
    }
    #[inline]
    pub fn skip(&mut self, n: usize) { self.pos = self.pos.saturating_add(n).min(self.size + 8); }
    /// n bits (0..=32).
    #[inline]
    pub fn get(&mut self, n: u32) -> u32 {
        let v = self.show(n);
        self.skip(n as usize);
        v
    }
    #[inline]
    pub fn bit(&mut self) -> bool { self.get(1) != 0 }
    /// n bits, sign-extended (1..=32).
    #[inline]
    pub fn sget(&mut self, n: u32) -> i32 {
        if n == 0 { return 0; }
        let v = self.get(n);
        ((v << (32 - n)) as i32) >> (32 - n)
    }
    #[inline]
    pub fn left(&self) -> isize { self.size as isize - self.pos as isize }
    pub fn align(&mut self) {
        let r = (8 - (self.pos & 7)) & 7;
        self.skip(r);
    }
}

/// Appends bits to a byte buffer (MSB first); writes past the buffer are dropped.
pub struct Pb {
    pub pos: usize,
}
impl Pb {
    pub fn put(&mut self, d: &mut [u8], n: u32, v: u32) {
        let mut left = n;
        while left > 0 {
            let byte = self.pos >> 3;
            let off = (self.pos & 7) as u32;
            let room = 8 - off;
            let take = room.min(left);
            let bits = (v >> (left - take)) & ((1u32 << take) - 1);
            if let Some(x) = d.get_mut(byte) {
                let mask = (((1u32 << take) - 1) << (room - take)) as u8;
                *x = (*x & !mask) | ((bits << (room - take)) as u8);
            }
            self.pos += take as usize;
            left -= take;
        }
    }
    /// Copies `n` bits starting at byte `src_byte` of `s`.
    pub fn copy(&mut self, d: &mut [u8], s: &[u8], src_byte: usize, n: usize) {
        let whole = n / 8;
        if self.pos & 7 == 0 {
            let db = self.pos >> 3;
            for k in 0..whole {
                if let Some(x) = d.get_mut(db + k) { *x = *s.get(src_byte + k).unwrap_or(&0); }
            }
            self.pos += whole * 8;
        } else {
            for k in 0..whole { self.put(d, 8, *s.get(src_byte + k).unwrap_or(&0) as u32); }
        }
        let rest = (n % 8) as u32;
        if rest > 0 { self.put(d, rest, (*s.get(src_byte + whole).unwrap_or(&0) >> (8 - rest)) as u32); }
    }
}

/// A Huffman table as nested lookup tables: an entry is a symbol and its length, or a sub-table.
pub struct Vlc {
    tab: Vec<(i32, i8)>,
    bits: u32,
}

/// Marks an entry no code reaches.
const HOLE: i8 = 0;

impl Vlc {
    /// From explicit codes: (code, length, symbol).
    pub fn new(codes: &[(u32, u8, i32)], bits: u32) -> Vlc {
        let mut v = Vlc { tab: Vec::new(), bits };
        let c: Vec<(u32, u32, i32)> = codes.iter().filter(|c| c.1 > 0 && c.1 <= 32).map(|&(c, l, s)| (c, l as u32, s)).collect();
        v.build(bits, &c);
        v
    }

    /// From lengths in code order (codes assigned in increasing order, as a canonical tree read left to right); a
    /// negative length takes its code space without a symbol, a zero length is skipped.
    pub fn from_lengths(lens: &[i8], syms: &[i32], bits: u32) -> Vlc {
        let mut codes = Vec::with_capacity(lens.len());
        let mut code: u64 = 0;
        for (i, &l) in lens.iter().enumerate() {
            if l == 0 { continue; }
            let len = l.unsigned_abs() as u32;
            if l > 0 { codes.push(((code >> (32 - len)) as u32, len as u8, syms[i])); }
            code += 1u64 << (32 - len);
        }
        Vlc::new(&codes, bits)
    }

    fn build(&mut self, nb: u32, codes: &[(u32, u32, i32)]) -> usize {
        let base = self.tab.len();
        self.tab.resize(base + (1usize << nb), (-1, HOLE));
        for &(c, l, s) in codes {
            if l <= nb {
                let shift = nb - l;
                let start = (c as usize) << shift;
                for j in 0..1usize << shift { self.tab[base + start + j] = (s, l as i8); }
            }
        }
        let mut prefixes: Vec<u32> = codes.iter().filter(|c| c.1 > nb).map(|c| c.0 >> (c.1 - nb)).collect();
        prefixes.sort_unstable();
        prefixes.dedup();
        for p in prefixes {
            let sub: Vec<(u32, u32, i32)> = codes
                .iter()
                .filter(|c| c.1 > nb && c.0 >> (c.1 - nb) == p)
                .map(|&(c, l, s)| (c & ((1u32 << (l - nb)) - 1), l - nb, s))
                .collect();
            let maxl = sub.iter().map(|c| c.1).max().unwrap_or(1);
            let sb = maxl.min(self.bits);
            let idx = self.build(sb, &sub);
            self.tab[base + p as usize] = (idx as i32, -(sb as i8));
        }
        base
    }

    /// The next symbol; -1 for a code no entry matches (its last level's bits are not consumed).
    #[inline]
    pub fn read(&self, g: &mut Gb) -> i32 {
        let mut base = 0usize;
        let mut nb = self.bits;
        loop {
            let (s, l) = self.tab[base + g.show(nb) as usize];
            if l > 0 {
                g.skip(l as usize);
                return s;
            }
            if l == HOLE { return -1; }
            g.skip(nb as usize);
            base = s as usize;
            nb = (-l) as u32;
        }
    }
}

/// Complex radix-2 FFT (the inverse sign, e^{+i}), in place over (re, im) pairs already in bit-reversed order.
struct Fft {
    n: usize,
    rev: Vec<u32>,
    /// Each stage's twiddles one after another: for a stage of half-length h, e^{+2πik/2h}, k < h.
    tw: Vec<(f32, f32)>,
}

impl Fft {
    fn new(n: usize) -> Fft {
        let bits = n.trailing_zeros();
        let rev = (0..n as u32).map(|i| if bits == 0 { 0 } else { i.reverse_bits() >> (32 - bits) }).collect();
        let mut tw = Vec::with_capacity(n);
        let mut h = 1;
        while h < n {
            for k in 0..h {
                let a = std::f64::consts::PI * k as f64 / h as f64;
                tw.push((a.cos() as f32, a.sin() as f32));
            }
            h <<= 1;
        }
        Fft { n, rev, tw }
    }

    fn run(&self, z: &mut [(f32, f32)]) {
        let n = self.n;
        let z = &mut z[..n];
        if n >= 2 {
            for p in z.chunks_exact_mut(2) {
                let (a, b) = (p[0], p[1]);
                p[0] = (a.0 + b.0, a.1 + b.1);
                p[1] = (a.0 - b.0, a.1 - b.1);
            }
        }
        if n >= 4 {
            // twiddles 1 and i
            for p in z.chunks_exact_mut(4) {
                let (a0, a1, b0, b1) = (p[0], p[1], p[2], p[3]);
                p[0] = (a0.0 + b0.0, a0.1 + b0.1);
                p[2] = (a0.0 - b0.0, a0.1 - b0.1);
                let t = (-b1.1, b1.0);
                p[1] = (a1.0 + t.0, a1.1 + t.1);
                p[3] = (a1.0 - t.0, a1.1 - t.1);
            }
        }
        let mut h = 4;
        let mut off = 1 + 2;
        while h < n {
            let w = &self.tw[off..off + h];
            for blk in z.chunks_exact_mut(2 * h) {
                let (a, b) = blk.split_at_mut(h);
                for ((x, y), &(wr, wi)) in a.iter_mut().zip(b.iter_mut()).zip(w) {
                    let tr = y.0 * wr - y.1 * wi;
                    let ti = y.0 * wi + y.1 * wr;
                    *y = (x.0 - tr, x.1 - ti);
                    *x = (x.0 + tr, x.1 + ti);
                }
            }
            off += h;
            h <<= 1;
        }
    }
}

/// The inverse MDCT of `n` coefficients: out[k] = −scale · Σ in[j]·cos(π/n·(k + ½ + n/2)·(j + ½)), k < 2n (FFmpeg's
/// convention, which the WMA decoders' scales are made for).
pub struct Imdct {
    n: usize,
    fft: Fft,
    tcos: Vec<f32>,
    tsin: Vec<f32>,
    z: Vec<(f32, f32)>,
}

impl Imdct {
    pub fn new(n: usize, scale: f64) -> Imdct {
        let full = 2 * n;
        let n4 = n / 2;
        let s = scale.abs().sqrt();
        let theta = 1.0 / 8.0 + if scale < 0.0 { (full / 4) as f64 } else { 0.0 };
        let mut tcos = vec![0f32; n4];
        let mut tsin = vec![0f32; n4];
        for i in 0..n4 {
            let a = 2.0 * std::f64::consts::PI * (i as f64 + theta) / full as f64;
            tcos[i] = (-a.cos() * s) as f32;
            tsin[i] = (-a.sin() * s) as f32;
        }
        Imdct { n, fft: Fft::new(n4.max(1)), tcos, tsin, z: vec![(0.0, 0.0); n4.max(1)] }
    }

    /// The middle half of the output (out[n/2 .. 3n/2]), `n` samples.
    pub fn half(&mut self, input: &[f32], out: &mut [f32]) {
        let n = self.n;
        let n4 = n / 2;
        let n8 = n / 4;
        let z = &mut self.z;
        for k in 0..n4 {
            let j = self.fft.rev[k] as usize;
            let a_re = input[n - 1 - 2 * k];
            let a_im = input[2 * k];
            let (c, s) = (self.tcos[k], self.tsin[k]);
            z[j] = (a_re * c - a_im * s, a_re * s + a_im * c);
        }
        // (the input went in at bit-reversed places, so only the butterflies are left)
        self.fft.run(&mut self.z);
        let z = &mut self.z;
        for k in 0..n8 {
            let a = n8 - k - 1;
            let b = n8 + k;
            let (azr, azi) = z[a];
            let (bzr, bzi) = z[b];
            // CMUL(r0, i1, z[a].im, z[a].re, tsin[a], tcos[a])
            let r0 = azi * self.tsin[a] - azr * self.tcos[a];
            let i1 = azi * self.tcos[a] + azr * self.tsin[a];
            let r1 = bzi * self.tsin[b] - bzr * self.tcos[b];
            let i0 = bzi * self.tcos[b] + bzr * self.tsin[b];
            z[a] = (r0, i0);
            z[b] = (r1, i1);
        }
        for k in 0..n4 {
            out[2 * k] = z[k].0;
            out[2 * k + 1] = z[k].1;
        }
    }

    /// The whole output, 2n samples.
    pub fn full(&mut self, input: &[f32], out: &mut [f32]) {
        let n = self.n;
        let n4 = n / 2;
        self.half(input, &mut out[n4..n4 + n]);
        for k in 0..n4 {
            out[k] = -out[n - k - 1];
            out[2 * n - k - 1] = out[n + k];
        }
    }
}

/// The rising half of a sine window for a transform of `n` coefficients (n samples).
pub fn sine_window(n: usize) -> Vec<f32> {
    (0..n).map(|i| ((i as f64 + 0.5) * (std::f64::consts::PI / (2.0 * n as f64))).sin() as f32).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imdct_matches_definition() {
        for &n in &[8usize, 64, 256] {
            let input: Vec<f32> = (0..n).map(|i| ((i * 7919 % 113) as f32 - 56.0) / 30.0).collect();
            let mut m = Imdct::new(n, 0.5);
            let mut out = vec![0f32; 2 * n];
            m.full(&input, &mut out);
            for k in 0..2 * n {
                let mut s = 0f64;
                for j in 0..n {
                    s += input[j] as f64 * (std::f64::consts::PI / n as f64 * (k as f64 + 0.5 + n as f64 / 2.0) * (j as f64 + 0.5)).cos();
                }
                s *= -0.5;
                assert!((s - out[k] as f64).abs() < 1e-3 * (1.0 + s.abs()), "n={n} k={k} want {s} got {}", out[k]);
            }
        }
    }

    #[test]
    fn vlc_roundtrip() {
        // lengths 1,2,3,3 → codes 0, 10, 110, 111
        let v = Vlc::from_lengths(&[1, 2, 3, 3], &[5, 6, 7, 8], 2);
        let data = [0b0101_1011_1000_0000u16.to_be_bytes()[0], 0b0101_1011_1000_0000u16.to_be_bytes()[1]];
        let mut g = Gb::new(&data, 16);
        let got: Vec<i32> = (0..5).map(|_| v.read(&mut g)).collect();
        assert_eq!(got, vec![5, 6, 7, 8, 5]);
    }
}
