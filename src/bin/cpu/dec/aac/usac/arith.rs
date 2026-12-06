//! The context-adaptive arithmetic coder of USAC's spectral data (ISO/IEC 23003-3 7.4): 2-tuples of quantised
//! magnitudes, coded MSB plane first (16 levels plus an escape) under a probability model chosen from the
//! neighbouring tuples of this and the previous spectrum, then the LSB planes and the signs.
use super::super::bits::Bits;
use super::arith_tables as t;

const ESCAPE: u32 = 16;

/// The context the next spectrum is coded against: the previous spectrum's tuple values.
#[derive(Clone)]
pub struct State {
    last: [u8; 513],
    last_len: usize,
    cur: [u8; 4],
    pre: u16,
}

impl Default for State {
    fn default() -> Self { State { last: [0; 513], last_len: 0, cur: [0; 4], pre: 0 } }
}

/// The arithmetic decoder's interval and code value (16 bits each); `bad` once a corrupt stream broke it.
struct Coder { low: i32, high: i32, val: i32, bad: bool }

impl State {
    /// Before a spectrum of n lines: reset, or map the previous spectrum onto this length.
    fn map(&mut self, reset: bool, n: usize) {
        if reset {
            self.last = [0; 513];
            self.last_len = n;
        } else if self.last_len != n {
            let old = self.last;
            let ratio = self.last_len as f32 / n as f32;
            for i in 0..n / 2 { self.last[i] = old[((i as f32 * ratio) as usize).min(512)]; }
            for v in self.last[n / 2..].iter_mut() { *v = 0; }
            self.last_len = n;
        }
        self.cur = [1, 0, 0, 0];
        self.pre = (self.last[0] as u16) << 12;
    }

    #[inline]
    fn context(&mut self, i: usize) -> u32 {
        let mut c = (self.pre >> 8) as u32;
        c += (self.last[i + 1] as u32) << 8;
        c = (c << 4) + self.cur[1] as u32;
        self.pre = c as u16;
        if i > 3 && (self.cur[3] as u32 + self.cur[2] as u32 + self.cur[1] as u32) < 5 { c + 0x10000 } else { c }
    }

    #[inline]
    fn update(&mut self, i: usize, a: u32, b: u32) {
        self.cur[0] = (a + b + 1).min(15) as u8;
        self.cur[3] = self.cur[2];
        self.cur[2] = self.cur[1];
        self.cur[1] = self.cur[0];
        self.last[i] = self.cur[0];
    }

    fn finish(&mut self, from: usize, n: usize) {
        for i in from..n / 2 { self.last[i] = 1; }
        for i in (n / 2).max(from)..513 { self.last[i] = 0; }
    }
}

/// The probability model for a context.
#[inline]
fn pk(c: u32) -> usize {
    let (mut lo, mut hi) = (-1i32, t::LOOKUP_M.len() as i32 - 1);
    while hi - lo > 1 {
        let i = lo + (hi - lo) / 2;
        let j = t::HASH_M[i as usize];
        if c < j >> 8 { hi = i; } else if c > j >> 8 { lo = i; } else { return (j & 0xFF) as usize; }
    }
    t::LOOKUP_M[hi as usize] as usize
}

impl Coder {
    /// One symbol under a cumulative frequency table (decreasing, ending at 0).
    #[inline]
    fn decode(&mut self, b: &mut Bits, cdf: &[u16]) -> u32 {
        let rng = self.high - self.low + 1;
        let c = ((self.val - self.low + 1) << 14) - 1;
        // the first symbol whose cumulative value times the range is at most c
        let mut sym = 0usize;
        while sym < cdf.len() - 1 && cdf[sym] as i32 * rng > c { sym += 1; }
        if sym > 0 { self.high = self.low + ((rng * cdf[sym - 1] as i32) >> 14) - 1; }
        self.low += (rng * cdf[sym] as i32) >> 14;
        if self.high < self.low || rng <= 0 { self.bad = true; self.low = 0; self.high = 0xFFFF; return 0; }
        for _ in 0..40 {
            if self.high < 32768 {
            } else if self.low >= 32768 {
                self.val -= 32768;
                self.low -= 32768;
                self.high -= 32768;
            } else if self.low >= 16384 && self.high < 49152 {
                self.val -= 16384;
                self.low -= 16384;
                self.high -= 16384;
            } else {
                return sym as u32;
            }
            self.low += self.low;
            self.high += self.high + 1;
            self.val = ((self.val << 1) | b.get(1) as i32) & 0xFFFF;
        }
        self.bad = true;
        sym as u32
    }
}

/// Decodes the quantised lines of one window: `len` coded lines of a spectrum of `n` (the rest stay zero).
/// Returns false on a broken stream.
pub fn spectrum(b: &mut Bits, st: &mut State, reset: bool, len: usize, n: usize, q: &mut [i32]) -> bool {
    st.map(reset, n);
    q[..n].fill(0);
    if len == 0 {
        st.finish(0, n);
        return true;
    }
    let len = len.min(n);
    let mut ac = Coder { low: 0, high: 0xFFFF, val: b.get(16) as i32, bad: false };
    let mut i = 0;
    while i < len / 2 {
        let c = st.context(i);
        let mut lev = 0u32;
        let mut esc = 0u32;
        let m = loop {
            let m = ac.decode(b, &t::MSB_CDFS[pk(c + (esc << 17))]);
            if m < ESCAPE { break m; }
            lev += 1;
            if lev > 23 { return false; }
            esc = lev.min(7);
        };
        let (mut a, mut bb) = (m & 3, m >> 2);
        // ARITH_STOP: the rest of the spectrum is zero
        if m == 0 && esc > 0 { break; }
        for _ in 0..lev {
            let idx = if a == 0 { 1 } else if bb == 0 { 0 } else { 2 };
            let r = ac.decode(b, &t::LSB_CDFS[idx]);
            a = (a << 1) | (r & 1);
            bb = (bb << 1) | ((r >> 1) & 1);
        }
        q[2 * i] = a as i32;
        q[2 * i + 1] = bb as i32;
        st.update(i, a, bb);
        // the code value reads up to 16 bits ahead of the code's end
        if ac.bad || b.left() < -32 { return false; }
        i += 1;
    }
    // the decoder read 14 bits beyond the end of the arithmetic code
    b.seek(b.pos() - 14);
    st.finish(i, n);
    for v in q[..len].iter_mut() {
        if *v != 0 && !b.bit() { *v = -*v; }
    }
    b.left() >= -8
}
