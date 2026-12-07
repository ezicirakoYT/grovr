//! DualStream (.ofs, made by ofs.exe; predictor kind 4): OptimFROG's lossy mode. The block is an ordinary one
//! (output stage, residual coder) around the classic least-squares predictor, but the samples are quantised: each
//! frame of `flen` samples has a step q per channel, and what the residual coder gives is a sample's offset from
//! its prediction in units of q, so a sample is q · (round(prediction / q) + residual). The predictor learns from
//! those reconstructed samples, so the decoder follows the encoder exactly. The optional correction file (.ofc)
//! that makes it lossless again is not read: the .ofs plays on its own.
//!
//! Setup (after the classic predictor's λ, period and order): flen = shift(12) + 1, then for every frame (frames
//! rounded up) and channel a step coded as the zig-zag folded second difference of the channel's steps (both
//! start from two 1s): a 32-symbol model gives s, the value is s == 0 ? bits(1) : 2^s + bits(s).
use super::rc::{cvt, Model, Rc};

/// The quantiser steps of a block.
pub struct Steps {
    flen: u32,
    tab: Vec<[i32; 2]>,
    /// Frames handed out so far.
    at: u32,
    cur: [i32; 2],
}

impl Steps {
    pub fn new(rc: &mut Rc, ch: usize, frames: u32) -> Result<Steps, String> {
        let flen = rc.shift(12) + 1;
        let n = frames.div_ceil(flen);
        // the encoder's tables hold 32768 frames
        if n > 0x8000 { return Err("bad DualStream frame length".into()); }
        let mut m = Model::new(32, 0x8000);
        let (mut prev, mut pprev) = ([1i32; 2], [1i32; 2]);
        let mut tab = Vec::with_capacity(n as usize);
        for _ in 0..n {
            let mut q = [0i32; 2];
            for c in 0..ch {
                let s = rc.sym(&mut m);
                let v = if s == 0 { rc.bits(1) } else { (1u32 << s).wrapping_add(rc.bits(s)) };
                let d = if v & 1 != 0 { -1 - (v >> 1) as i32 } else { (v >> 1) as i32 };
                q[c] = prev[c].wrapping_mul(2).wrapping_sub(pprev[c]).wrapping_add(d);
                pprev[c] = prev[c];
                prev[c] = q[c];
            }
            tab.push(q);
        }
        Ok(Steps { flen, tab, at: 0, cur: [0; 2] })
    }

    /// The steps (per channel) of the next frame; None past the table.
    pub fn next(&mut self) -> Option<[i32; 2]> {
        if self.at % self.flen == 0 { self.cur = *self.tab.get((self.at / self.flen) as usize)?; }
        self.at += 1;
        Some(self.cur)
    }
}

/// A sample from its prediction, step q and coded residual (the reduced value wrapped to the block's width by
/// `sh`, then scaled; all 32-bit integer arithmetic, as the encoder does it).
pub fn rebuild(pred: f64, q: i32, v: i32, sh: u32) -> i32 {
    let r = (cvt(pred / q as f64).wrapping_add(v) << sh) >> sh;
    r.wrapping_mul(q)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebuild_rounds_to_the_step_grid() {
        assert_eq!(rebuild(10.0, 4, 0, 0), 8); // 2.5 rounds to even
        assert_eq!(rebuild(14.0, 4, 1, 0), 20); // 3.5 → 4, plus 1
        assert_eq!(rebuild(-7.0, 3, -1, 0), -9);
        // the reduced value wraps to the block's width (here 16 bits) before scaling
        assert_eq!(rebuild(0.0, 2, 40000, 16), -51072);
    }
}
