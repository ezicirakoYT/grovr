//! IEEE float files (made by off.exe, header 'OFRX'). A float block is coded in two parts. Its 'COMP' chunk is an
//! ordinary integer block (32-bit range) holding y = trunc(x·2^k) for every sample x, with k picked per block so the
//! loudest sample keeps all its mantissa bits; the 'DETA' chunk that follows it holds what y lost: the mantissa
//! bits below 2^-k of each sample, and the whole float where y is 0 (sign, exponent, mantissa; zeros, denormals,
//! infinities and NaNs included). Both are needed for every sample, so a block without its DETA can't be played.
//!
//! The DETA stream (a range-coded stream like the block's, opened by a 0x40 byte) starts with four parameters:
//! p, the bit index of the largest |y| (u8); z, mantissa bits known to be zero at the bottom (u8, from the
//! encoder's --mantissabits); and emin, emax (9 bits each, minus 150): the lowest exponent whose mantissa still
//! counts in full (below it the samples are fixed point) and the exponent of the largest |y|. A sample then has
//! exponent e and min(e − emin, 23 − z) mantissa bits below its leading one: for y ≠ 0, e = log2|y| − p + emax and
//! the bits y lacks follow raw; for y = 0 an adaptive model (279 symbols) gives e + 150, where −150 is a zero (its
//! sign from a 2-symbol model) and 128 an infinity or NaN (24 raw bits: sign, then the 23-bit payload); any other
//! e is followed by the sign (one even-odds decision) and the mantissa bits raw.
use super::rc::{log2, Model, Rc};

/// The DETA decoder of one block, run alongside its integer decoder.
pub struct Deta {
    rc: Rc,
    p: i32,
    z: i32,
    emin: i32,
    emax: i32,
    zero: Model,
    exp: Model,
    /// The chunk is cut off: running out of bytes ends the good samples.
    cut: bool,
}

impl Deta {
    /// `payload`: the 'DETA' chunk's bytes after its size (a CRC-32 of the rest, or 'NONE', then the stream);
    /// `whole`: false when the chunk is cut off (no checksum test).
    pub fn new(payload: &[u8], whole: bool) -> Result<Deta, String> {
        if payload.len() < 6 { return Err("short float data".into()); }
        let crc = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
        if whole && crc != 0x454e_4f4e && crc != super::block::crc32(&payload[4..]) { return Err("float data checksum mismatch".into()); }
        if payload[4] != 0x40 { return Err("bad float data".into()); }
        let mut rc = Rc::new(payload[4..].to_vec());
        let p = rc.shift(8) as i32;
        let z = rc.shift(8) as i32;
        let emin = rc.shift(9) as i32 - 150;
        let emax = rc.shift(9) as i32 - 150;
        Ok(Deta { rc, p, z, emin, emax, zero: Model::new(2, 0x8000), exp: Model::new(279, 0x8000), cut: !whole })
    }

    /// Turns the integer parts `y` of the next samples (interleaved, in order) into the samples' float bits, in
    /// place. Returns how many it did: all of them, unless the data is something no encoder writes, or a cut-off
    /// chunk runs out.
    pub fn apply(&mut self, y: &mut [i32]) -> usize {
        let rc = &mut self.rc;
        for (i, v) in y.iter_mut().enumerate() {
            let (e, m) = if *v == 0 {
                let e = rc.sym(&mut self.exp) as i32 - 150;
                if e == -150 { (e, rc.sym(&mut self.zero) as i32) } else if e == 128 { (e, rc.bits(24) as i32) } else {
                    let neg = rc.half();
                    let n = (e - self.emin).min(23 - self.z);
                    if n < 0 { return i; }
                    let m = ((rc.bits(n as u32) << (23 - n)) + 0x80_0000) as i32;
                    (e, if neg { -m } else { m })
                }
            } else {
                let a = v.unsigned_abs();
                let l = log2(a) as i32;
                let e = l - self.p + self.emax;
                let n = (e - self.emin).min(23 - self.z);
                if n < l { return i; }
                let m = if n > l { let k = (n - l) as u32; let r = rc.bits(k); (((a << k) | r) << (23 - n)) as i32 } else { (a << (23 - n)) as i32 };
                (e, if *v < 0 { m.wrapping_neg() } else { m })
            };
            if self.cut && rc.over { return i; }
            match pack(e, m) { Some(b) => *v = b as i32, None => return i }
        }
        y.len()
    }
}

/// The float bits of (exponent e, signed 24-bit mantissa m with its leading one): x = m · 2^(e−23); e = 128 is an
/// infinity / NaN (m: sign in bit 0, payload above), e = −150 a zero (m: the sign).
fn pack(mut e: i32, mut m: i32) -> Option<u32> {
    if !(-150..=128).contains(&e) { return None; }
    if e == 128 { return if (m as u32) <= 0xff_ffff { Some((m as u32) << 31 | 0x7f80_0000 | ((m as u32) >> 1 & 0x7f_ffff)) } else { None }; }
    if e == -150 { return if (m as u32) <= 1 { Some((m as u32) << 31) } else { None }; }
    if !(0x80_0000..0x100_0000).contains(&m.unsigned_abs()) { return None; }
    // denormals: the mantissa moves right, and must lose nothing doing so
    while e < -126 {
        if m & 1 != 0 { return None; }
        m >>= 1;
        e += 1;
    }
    let sign = if m < 0 { 0x8000_0000u32 } else { 0 };
    let a = m.unsigned_abs();
    Some(sign | if a >= 0x80_0000 { ((e + 127) as u32) << 23 | (a & 0x7f_ffff) } else { a & 0x7f_ffff })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_values() {
        assert_eq!(pack(0, 0x80_0000), Some(1.0f32.to_bits()));
        assert_eq!(pack(-1, -0xc0_0000), Some((-0.75f32).to_bits()));
        assert_eq!(pack(-150, 0), Some(0));
        assert_eq!(pack(-150, 1), Some((-0.0f32).to_bits()));
        assert_eq!(pack(128, 0), Some(f32::INFINITY.to_bits()));
        assert_eq!(pack(128, 1), Some(f32::NEG_INFINITY.to_bits()));
        assert_eq!(pack(-149, 0x80_0000), Some(1));
        assert_eq!(pack(-127, -0x80_0000), Some(0x8040_0000));
        assert_eq!(pack(-149, 0x80_0001), None);
        assert_eq!(pack(5, 0x7f_ffff), None);
    }

    #[test]
    fn garbage_never_panics() {
        let mut seed = 99u32;
        let mut rnd = || { seed = seed.wrapping_mul(1103515245).wrapping_add(12345); seed >> 8 };
        for _ in 0..300 {
            let mut p: Vec<u8> = (0..400).map(|_| rnd() as u8).collect();
            p[0..4].copy_from_slice(b"NONE");
            p[4] = 0x40;
            let Ok(mut d) = Deta::new(&p, false) else { continue };
            let mut y: Vec<i32> = (0..2000).map(|i| if i % 3 == 0 { 0 } else { rnd() as i32 >> (rnd() % 31) }).collect();
            let n = d.apply(&mut y);
            assert!(n <= y.len());
        }
    }
}
