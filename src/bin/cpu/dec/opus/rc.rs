#![allow(dead_code)] // decoder state kept for debugging and future packet-loss concealment
//! The Opus range decoder (RFC 6716 §4.1): the entropy decoder SILK and CELT share within a frame, with the raw
//! bits CELT reads backwards from the frame's end.

#[inline]
pub fn ilog(x: u32) -> i32 { 32 - x.leading_zeros() as i32 }

const SYM_BITS: u32 = 8;
const CODE_BITS: i32 = 32;
const SYM_MAX: u32 = 255;
const CODE_TOP: u32 = 1 << 31;
const CODE_BOT: u32 = CODE_TOP >> SYM_BITS;
const CODE_EXTRA: u32 = 7; // (CODE_BITS - 2) % SYM_BITS + 1
const WINDOW: i32 = 32;
const UINT_BITS: i32 = 8;
pub const BITRES: i32 = 3;

pub struct RangeDecoder<'a> {
    buf: &'a [u8],
    /// The bytes the decoder may use (the frame's, less any redundancy at its end).
    pub storage: u32,
    end_offs: u32,
    end_window: u32,
    nend_bits: i32,
    nbits_total: i32,
    offs: u32,
    rng: u32,
    val: u32,
    rem: u32,
    error: bool,
}

impl<'a> RangeDecoder<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        let mut d = RangeDecoder {
            buf, storage: buf.len().min(u32::MAX as usize >> 4) as u32, end_offs: 0, end_window: 0, nend_bits: 0,
            nbits_total: CODE_BITS + 1 - ((CODE_BITS - CODE_EXTRA as i32) / SYM_BITS as i32) * SYM_BITS as i32,
            offs: 0, rng: 1 << CODE_EXTRA, val: 0, rem: 0, error: false,
        };
        d.rem = d.read_byte();
        d.val = d.rng - 1 - (d.rem >> (SYM_BITS - CODE_EXTRA));
        d.normalize();
        d
    }
    #[inline]
    fn read_byte(&mut self) -> u32 {
        if self.offs < self.storage { let b = self.buf[self.offs as usize]; self.offs += 1; b as u32 } else { 0 }
    }
    #[inline]
    fn read_byte_from_end(&mut self) -> u32 {
        if self.end_offs < self.storage { self.end_offs += 1; self.buf[(self.storage - self.end_offs) as usize] as u32 } else { 0 }
    }
    #[inline]
    fn normalize(&mut self) {
        while self.rng <= CODE_BOT {
            self.nbits_total += SYM_BITS as i32;
            self.rng <<= SYM_BITS;
            let mut sym = self.rem;
            self.rem = self.read_byte();
            sym = ((sym << SYM_BITS) | self.rem) >> (SYM_BITS - CODE_EXTRA);
            self.val = ((self.val << SYM_BITS).wrapping_add(SYM_MAX & !sym)) & (CODE_TOP - 1);
        }
    }
    /// The cumulative frequency of the next symbol, out of `ft` (follow with `update`). Stores the scale.
    #[inline]
    pub fn decode(&mut self, ft: u32) -> u32 {
        let ext = self.rng / ft.max(1);
        let s = self.val / ext.max(1);
        ft - (s + 1).min(ft)
    }
    /// As `decode` with ft = 2^bits.
    #[inline]
    pub fn decode_bin(&mut self, bits: u32) -> u32 {
        let ext = self.rng >> bits;
        let s = self.val / ext.max(1);
        (1u32 << bits) - (s + 1).min(1u32 << bits)
    }
    /// Consumes the symbol whose frequencies are [fl, fh) of ft.
    #[inline]
    pub fn update(&mut self, fl: u32, fh: u32, ft: u32) {
        let ext = self.rng / ft.max(1);
        let s = ext.wrapping_mul(ft.wrapping_sub(fh));
        self.val = self.val.wrapping_sub(s);
        self.rng = if fl > 0 { ext.wrapping_mul(fh.wrapping_sub(fl)) } else { self.rng.wrapping_sub(s) };
        if self.rng == 0 { self.rng = 1; self.error = true; }
        self.normalize();
    }
    /// A bit that is 1 with probability 1/2^logp.
    #[inline]
    pub fn bit_logp(&mut self, logp: u32) -> bool {
        let r = self.rng;
        let d = self.val;
        let s = r >> logp;
        let ret = d < s;
        if !ret { self.val = d - s; }
        self.rng = if ret { s } else { r - s };
        if self.rng == 0 { self.rng = 1; self.error = true; }
        self.normalize();
        ret
    }
    /// A symbol from an "inverse" CDF table (entries decreasing to 0), total 2^ftb.
    #[inline]
    pub fn icdf(&mut self, icdf: &[u8], ftb: u32) -> usize {
        let mut s = self.rng;
        let d = self.val;
        let r = s >> ftb;
        let mut ret = 0usize;
        let mut t;
        loop {
            t = s;
            let v = match icdf.get(ret) { Some(&v) => v as u32, None => { self.error = true; 0 } };
            s = r.wrapping_mul(v);
            if d >= s { break; }
            ret += 1;
        }
        self.val = d - s;
        self.rng = t - s;
        if self.rng == 0 { self.rng = 1; self.error = true; }
        self.normalize();
        ret.min(icdf.len().saturating_sub(1))
    }
    /// A uniform integer in [0, ft).
    pub fn uint(&mut self, ft: u32) -> u32 {
        if ft <= 1 { return 0; }
        let ft = ft - 1;
        let mut ftb = ilog(ft);
        if ftb > UINT_BITS {
            ftb -= UINT_BITS;
            let ft1 = (ft >> ftb) + 1;
            let s = self.decode(ft1);
            self.update(s, s + 1, ft1);
            let t = (s << ftb) | self.bits(ftb as u32);
            if t <= ft { return t; }
            self.error = true;
            ft
        } else {
            let ft = ft + 1;
            let s = self.decode(ft);
            self.update(s, s + 1, ft);
            s
        }
    }
    /// `n` (≤ 25) raw bits from the end of the frame.
    pub fn bits(&mut self, n: u32) -> u32 {
        let mut window = self.end_window;
        let mut available = self.nend_bits;
        if available < n as i32 {
            loop {
                window |= self.read_byte_from_end() << available;
                available += SYM_BITS as i32;
                if available > WINDOW - SYM_BITS as i32 { break; }
            }
        }
        let ret = if n >= 32 { window } else { window & ((1u32 << n) - 1) };
        window = if n >= 32 { 0 } else { window >> n };
        available -= n as i32;
        self.end_window = window;
        self.nend_bits = available;
        self.nbits_total += n as i32;
        ret
    }
    /// Bits used so far (rounded up).
    #[inline]
    pub fn tell(&self) -> i32 { self.nbits_total - ilog(self.rng) }
    /// Bits used so far, in 1/8 bits.
    pub fn tell_frac(&self) -> u32 {
        let nbits = (self.nbits_total << BITRES) as u32;
        let mut l = ilog(self.rng) as u32;
        let mut r = self.rng >> (l - 16);
        for _ in 0..BITRES {
            r = (r * r) >> 15;
            let b = r >> 16;
            l = (l << 1) | b;
            r >>= b;
        }
        nbits.wrapping_sub(l)
    }
    #[inline]
    pub fn rng(&self) -> u32 { self.rng }
    pub fn error(&self) -> bool { self.error }
    pub fn set_error(&mut self) { self.error = true; }
    /// Gives up the last `n` bytes (the redundant CELT frame's).
    pub fn shrink(&mut self, n: u32) { self.storage = self.storage.saturating_sub(n); }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn garbage_doesnt_panic() {
        let mut x = 0x9E37_79B9u32;
        for len in [0usize, 1, 2, 5, 100] {
            let d: Vec<u8> = (0..len).map(|_| { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x as u8 }).collect();
            let mut r = RangeDecoder::new(&d);
            for i in 0..200u32 {
                let _ = r.icdf(&[200, 100, 0], 8);
                let _ = r.uint(1 + i * 977);
                let _ = r.bits(i % 25);
                let _ = r.bit_logp(1 + i % 15);
                let f = r.decode(17);
                r.update(f, f + 1, 17);
                let _ = r.tell_frac();
            }
        }
    }
}
