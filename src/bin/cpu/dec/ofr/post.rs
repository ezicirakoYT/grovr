//! The last stage of a block: what the predictor reconstructs is a reduced form of the samples, mapped back here.
//! Kind 1 stores per channel the sample range and optionally an affine map (x·scale + offset); kind 2 (the
//! encoder's "advanced compression analysis") stores the range and optionally a sparse value set: the samples
//! are indices into the sorted list of values that actually occur.
use super::rc::Rc;
use super::sparse;

pub struct Post {
    ch: usize,
    /// Per channel: the sample range in the original domain.
    lo: [i32; 2],
    hi: [i32; 2],
    /// Per channel: the range of the reduced values the predictor works with.
    pub rlo: [i32; 2],
    pub rhi: [i32; 2],
    scale: [i64; 2],
    offset: [i64; 2],
    /// Kind 2 with a value set: index → sample.
    table: [Option<sparse::Set>; 2],
    /// Clamp every sample (DualStream; see `lossy`).
    clamp: bool,
}

fn floor_div(a: i64, b: i64) -> i64 { let q = a / b; if a % b < 0 { q - 1 } else { q } }
fn ceil_div(a: i64, b: i64) -> i64 { let q = a / b; if a % b > 0 { q + 1 } else { q } }

/// Bits a value of the range [lo, hi] needs, as the format computes it.
pub fn range_bits(lo: i32, hi: i32) -> u32 {
    let a = if lo < 0 { !lo } else { lo } as u32;
    let b = if hi < 0 { !hi } else { hi } as u32;
    if a == 0 && b == 0 { return 1; }
    super::rc::log2(a.max(b)) + 2
}

impl Post {
    pub fn new(rc: &mut Rc, kind: u32, ch: usize, bits: u32) -> Result<Post, String> {
        let mut p = Post { ch, lo: [0; 2], hi: [0; 2], rlo: [0; 2], rhi: [0; 2], scale: [1; 2], offset: [0; 2], table: [None, None], clamp: false };
        match kind {
            1 => {
                for c in 0..ch {
                    p.lo[c] = rc.signed(bits);
                    p.hi[c] = rc.signed(bits);
                    if rc.half() {
                        p.scale[c] = rc.bits(bits) as i64;
                        p.offset[c] = rc.signed(bits) as i64;
                    }
                    if p.scale[c] == 0 { return Err("bad scale".into()); }
                    let (s, o) = (p.scale[c], p.offset[c]);
                    p.rlo[c] = floor_div(p.lo[c] as i64 - o, s) as i32;
                    p.rhi[c] = ceil_div(p.hi[c] as i64 - o, s) as i32;
                }
            }
            2 => {
                for c in 0..ch {
                    p.lo[c] = rc.signed(bits);
                    p.hi[c] = rc.signed(bits);
                    if rc.half() {
                        let f = rc.shift(4);
                        let lo = rc.u32() as u64;
                        let hi = rc.u32() as u64;
                        let m = ((hi << 32 | lo) as i64) as f64 / 4503599627370496.0;
                        p.table[c] = Some(sparse::read(rc, f, m, p.lo[c], p.hi[c])?);
                    }
                }
                for c in 0..ch {
                    match &p.table[c] {
                        Some(t) => { p.rlo[c] = t.min; p.rhi[c] = t.max; }
                        None => { p.rlo[c] = p.lo[c]; p.rhi[c] = p.hi[c]; }
                    }
                }
            }
            _ => return Err(format!("unsupported output stage {kind}")),
        }
        Ok(p)
    }

    /// DualStream: a quantised sample may overshoot the coded range, so every sample is clamped to the sample
    /// type's range instead (the reduced ranges stay as coded).
    pub fn lossy(&mut self, bits: u32) {
        self.clamp = true;
        self.lo = [(-(1i64 << (bits - 1))) as i32; 2];
        self.hi = [((1i64 << (bits - 1)) - 1) as i32; 2];
    }

    /// Bits the reduced values need (the predictor's wrap width and the residual coder's longest value).
    pub fn bits(&self) -> u32 {
        if self.ch == 1 { range_bits(self.rlo[0], self.rhi[0]) } else { range_bits(self.rlo[0].min(self.rlo[1]), self.rhi[0].max(self.rhi[1])) }
    }

    /// Maps interleaved reduced values back to samples in place.
    pub fn apply(&self, x: &mut [i32]) -> bool {
        let ch = self.ch;
        for c in 0..ch {
            if let Some(t) = &self.table[c] {
                for v in x.iter_mut().skip(c).step_by(ch) {
                    match t.tab.get((*v as i64 - t.lo as i64) as usize) { Some(&s) if s != 0x0fff_ffff => *v = s, _ => return false }
                }
            } else if self.clamp || self.scale[c] != 1 || self.offset[c] != 0 {
                for v in x.iter_mut().skip(c).step_by(ch) {
                    let y = (*v as i64 * self.scale[c] + self.offset[c]).clamp(self.lo[c] as i64, self.hi[c] as i64);
                    *v = y as i32;
                }
            }
        }
        true
    }
}
