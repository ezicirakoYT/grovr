//! The mixer: 8-tap Kaiser-windowed sinc interpolation (libopenmpt's default "sinc + low-pass": a sharper
//! low-passed kernel when a voice is played faster than 1.1875× / 1.5×), sample loops (forward, ping-pong,
//! sustain), linear volume ramps between ticks, and IT's resonant filter, into a stereo f32 buffer.
use super::play::*;
use super::song::*;
use std::sync::OnceLock;

const PHASE_BITS: u32 = 12;
const PHASES: usize = 1 << PHASE_BITS;
/// ramp lengths in frames at 44.1 kHz (libopenmpt: 363 µs up, 952 µs down)
pub const RAMP_UP: u32 = 16;
pub const RAMP_DOWN: u32 = 42;

struct Sinc { normal: Vec<f32>, down13: Vec<f32>, down2: Vec<f32> }

fn izero(x: f64) -> f64 {
    let (mut s, mut t, mut k) = (1.0f64, 1.0f64, 1.0f64);
    let h = x / 2.0;
    loop {
        t *= h / k;
        let u = t * t;
        s += u;
        k += 1.0;
        if u < s * 1e-21 { break; }
    }
    s
}

fn make_sinc(beta: f64, cutoff: f64) -> Vec<f32> {
    let cutoff = cutoff.min(0.999);
    let ib = izero(beta);
    let kpi = std::f64::consts::PI * cutoff;
    let mut v = vec![0f32; 8 * PHASES];
    for p in 0..PHASES {
        for t in 0..8 {
            let x = (3 - t as i64) as f64 + p as f64 / PHASES as f64;
            let w = if x.abs() < 1e-12 { 1.0 } else {
                let xp = x * kpi;
                let r = 1.0 - x * x / 16.0;
                (xp).sin() * izero(beta * r.max(0.0).sqrt()) / (ib * xp)
            };
            v[p * 8 + t] = (w * cutoff) as f32;
        }
    }
    v
}

fn sinc() -> &'static Sinc {
    static S: OnceLock<Sinc> = OnceLock::new();
    S.get_or_init(|| Sinc { normal: make_sinc(9.6377, 0.97), down13: make_sinc(8.5, 0.5), down2: make_sinc(2.7625, 0.425) })
}

/// The loop a voice is in: (start, end, ping-pong), or None (plays to the sample's end).
#[inline]
fn cur_loop(s: &Sample, key_off: bool) -> Option<(i64, i64, bool)> {
    if s.sus_on && !key_off { return Some((s.ss as i64, s.se as i64, s.sus_pingpong)); }
    if s.loop_on { return Some((s.ls as i64, s.le as i64, s.pingpong)); }
    None
}

/// Sample frame index for an interpolation tap that may lie outside the loop.
#[inline]
fn tap_index(i: i64, lp: Option<(i64, i64, bool)>, wrapped: bool, len: i64, itpp: bool) -> Option<i64> {
    if let Some((ls, le, pp)) = lp {
        let l = le - ls;
        if l > 0 {
            let mut i = i;
            if i >= le {
                if pp { i = ((if itpp { 2 * le - 2 } else { 2 * le - 1 }) - i).max(ls); } else { i = ls + (i - ls) % l; }
            } else if wrapped && i < ls {
                if pp { i = (2 * ls - 1 - i).min(le - 1); } else { i = le - ((le - i) % l).max(1).min(l); if i < ls { i = ls; } }
            }
            return Some(i);
        }
    }
    if i < -(PAD as i64) || i >= len + PAD as i64 { None } else { Some(i) }
}

impl Player {
    /// Starts each voice's volume ramp for the tick just processed.
    pub fn start_ramps(&mut self, tick_len: usize) {
        for c in self.ch.iter_mut() {
            if !c.active { continue; }
            let (tl, tr) = (c.out_l, c.out_r);
            if c.new_voice { c.cur_l = 0.0; c.cur_r = 0.0; c.new_voice = false; }
            if tl == c.cur_l && tr == c.cur_r { c.ramp_n = 0; c.fast_ramp = false; continue; }
            let up = tl.abs() > c.cur_l.abs() || tr.abs() > c.cur_r.abs();
            let global = if up { RAMP_UP } else { RAMP_DOWN };
            let mut len = global;
            if (c.cur_l != 0.0 || c.cur_r != 0.0) && (tl != 0.0 || tr != 0.0) && !c.fast_ramp {
                len = (tick_len as u32).clamp(global, 2048);
            }
            let len = len.max(1);
            c.ramp_n = len;
            c.ramp_dl = (tl - c.cur_l) / len as f32;
            c.ramp_dr = (tr - c.cur_r) / len as f32;
            c.fast_ramp = false;
        }
    }

    /// The song has ended: every voice ramps to silence over `n` frames.
    pub fn fade_out(&mut self, n: usize) {
        for c in self.ch.iter_mut() {
            if !c.active { continue; }
            if c.new_voice { c.cur_l = 0.0; c.cur_r = 0.0; c.new_voice = false; }
            // from the last tick's target (a ramp still running ends there)
            if c.ramp_n > 0 { c.cur_l = c.out_l; c.cur_r = c.out_r; }
            c.out_l = 0.0;
            c.out_r = 0.0;
            c.ramp_n = n as u32;
            c.ramp_dl = -c.cur_l / n as f32;
            c.ramp_dr = -c.cur_r / n as f32;
        }
    }

    /// Mixes `n` frames of every voice into `out` (interleaved stereo, added), or with `out` None only advances
    /// positions and ramps (fast seeking).
    pub fn mix(&mut self, n: usize, mut out: Option<&mut [f32]>) {
        let song = self.song.clone();
        let sc = sinc();
        // Impulse Tracker's ping-pong turn (see below)
        let itpp = song.kind == Kind::It;
        for c in self.ch.iter_mut() {
            if !c.active { continue; }
            if song.samples.get(c.smp).map_or(true, |s| s.len == 0) { c.active = false; continue; }
            // a stopped voice (zero frequency) only ramps
            if c.inc == 0 { continue; }
            let mut done = 0usize;
            while done < n && c.active {
                let Some(s) = song.samples.get(c.smp) else { c.active = false; break };
                let len = s.len as i64;
                let lp = cur_loop(s, c.key_off);
                // frames until the next boundary
                let pos = c.pos;
                let inc = c.inc;
                let mut seg = n - done;
                if inc > 0 {
                    let end = match lp { Some((_, le, _)) => le, None => len };
                    let endp = end << 32;
                    if pos >= endp { seg = 0; } else {
                        let k = ((endp - pos) + inc - 1) / inc;
                        seg = seg.min(k as usize);
                    }
                } else if inc < 0 {
                    let start = match lp { Some((ls, _, true)) => ls, _ => 0 };
                    let sp = start << 32;
                    if pos < sp { seg = 0; } else {
                        let k = (pos - sp) / (-inc) + 1;
                        seg = seg.min(k as usize);
                    }
                }
                if seg > 0 {
                    if let Some(o) = out.as_deref_mut() {
                        mix_seg(c, s, sc, &mut o[done * 2..(done + seg) * 2], seg, lp, len, itpp);
                    } else {
                        // advance only: position and ramp
                        c.pos = c.pos.wrapping_add(c.inc.wrapping_mul(seg as i64));
                        let r = (c.ramp_n as usize).min(seg);
                        if r > 0 {
                            c.cur_l += c.ramp_dl * r as f32;
                            c.cur_r += c.ramp_dr * r as f32;
                            c.ramp_n -= r as u32;
                            if c.ramp_n == 0 { c.cur_l = c.out_l; c.cur_r = c.out_r; }
                        }
                    }
                    done += seg;
                }
                // boundary handling
                let pi = c.pos >> 32;
                if c.inc > 0 {
                    let end = match lp { Some((_, le, _)) => le, None => len };
                    if pi >= end && c.swap != 0 {
                        // ProTracker sample swap: the new sample's loop takes over where this loop / sample ends
                        let over = c.pos - (end << 32);
                        c.smp = c.swap;
                        c.swap = 0;
                        c.wrapped = true;
                        match song.samples.get(c.smp) {
                            Some(ns) if ns.loop_on && ns.le > ns.ls => {
                                let l = ((ns.le - ns.ls) as i64) << 32;
                                c.pos = ((ns.ls as i64) << 32) + over % l;
                            }
                            _ => c.active = false,
                        }
                        continue;
                    }
                    match lp {
                        Some((ls, le, pp)) => {
                            if pi >= end {
                                c.wrapped = true;
                                if pp {
                                    // FT2 / ST3: reflected about the loop end. IT: the interpolation look-ahead (mirrored about
                                    // the last frame) plays first, then the position comes back half a frame inside the loop
                                    let np = (((2 * end) << 32) - if itpp { 1 << 32 } else { 0 }) - c.pos;
                                    c.pos = np.max(ls << 32);
                                    c.inc = -c.inc;
                                } else {
                                    let l = (le - ls) << 32;
                                    let over = c.pos - (le << 32);
                                    c.pos = (ls << 32) + over % l.max(1);
                                }
                            }
                        }
                        None => if pi >= len { c.active = false; },
                    }
                } else if c.inc < 0 {
                    match lp {
                        Some((ls, le, true)) => {
                            if c.pos < (ls << 32) {
                                let np = (2 * (ls << 32)) - c.pos;
                                c.pos = np.min((le << 32) - 1);
                                c.inc = -c.inc;
                            }
                        }
                        _ => if c.pos < 0 {
                            // left a ping-pong loop backwards (sustain released): turn around at the start
                            c.pos = -c.pos;
                            c.inc = -c.inc;
                        },
                    }
                }
                if seg == 0 && done < n && c.active {
                    // nothing advanced and nothing wrapped: guard against stalls
                    if c.inc == 0 { break; }
                    let pi2 = c.pos >> 32;
                    if pi2 == pi && c.pos == pos { c.active = false; }
                }
            }
        }
    }
}

/// Mixes a stretch of one voice that crosses no loop boundary.
fn mix_seg(c: &mut Chan, s: &Sample, sc: &Sinc, out: &mut [f32], n: usize, lp: Option<(i64, i64, bool)>, len: i64, itpp: bool) {
    let table = {
        let a = c.inc.unsigned_abs();
        if a > 0x1_8000_0000 { &sc.down2 } else if a > 0x1_3000_0000 { &sc.down13 } else { &sc.normal }
    };
    let (lo, hi) = match lp {
        Some((ls, le, _)) => (if c.wrapped { ls } else { -(PAD as i64) }, le),
        None => (-(PAD as i64), len + PAD as i64),
    };
    let d = &s.data;
    let stereo = s.stereo;
    let mut pos = c.pos;
    let inc = c.inc;
    let (mut vl, mut vr) = (c.cur_l, c.cur_r);
    let mut ramp = c.ramp_n;
    let filt = c.filt_on;
    let (a0, b0, b1) = (c.fa0, c.fb0, c.fb1);
    let hp = c.fhp;
    let mut fy = c.fy;
    for k in 0..n {
        let i = pos >> 32;
        let ph = ((pos as u64 >> (32 - PHASE_BITS)) as usize) & (PHASES - 1);
        let w = &table[ph * 8..ph * 8 + 8];
        let (mut sl, mut sr);
        if i - 3 >= lo && i + 4 < hi {
            let b = (i - 3 + PAD as i64) as usize;
            if stereo {
                let q = &d[b * 2..b * 2 + 16];
                sl = 0.0; sr = 0.0;
                for t in 0..8 { sl += q[t * 2] * w[t]; sr += q[t * 2 + 1] * w[t]; }
            } else {
                let q = &d[b..b + 8];
                sl = q[0] * w[0] + q[1] * w[1] + q[2] * w[2] + q[3] * w[3] + q[4] * w[4] + q[5] * w[5] + q[6] * w[6] + q[7] * w[7];
                sr = sl;
            }
        } else {
            sl = 0.0; sr = 0.0;
            for t in 0..8 {
                if let Some(j) = tap_index(i - 3 + t as i64, lp, c.wrapped, len, itpp) {
                    let j = (j + PAD as i64) as usize;
                    if stereo { sl += d[j * 2] * w[t]; sr += d[j * 2 + 1] * w[t]; } else { sl += d[j] * w[t]; }
                }
            }
            if !stereo { sr = sl; }
        }
        if filt {
            let y = a0 * sl + b0 * fy[0].clamp(-2.0, 2.0) + b1 * fy[1].clamp(-2.0, 2.0);
            fy[1] = fy[0];
            fy[0] = y - if hp { sl } else { 0.0 };
            sl = y;
            if stereo {
                let y = a0 * sr + b0 * fy[2].clamp(-2.0, 2.0) + b1 * fy[3].clamp(-2.0, 2.0);
                fy[3] = fy[2];
                fy[2] = y - if hp { sr } else { 0.0 };
                sr = y;
            } else { sr = sl; }
        }
        if ramp > 0 {
            vl += c.ramp_dl;
            vr += c.ramp_dr;
            ramp -= 1;
            if ramp == 0 { vl = c.out_l; vr = c.out_r; }
        }
        out[k * 2] += sl * vl;
        out[k * 2 + 1] += sr * vr;
        pos = pos.wrapping_add(inc);
    }
    c.pos = pos;
    c.cur_l = vl;
    c.cur_r = vr;
    c.ramp_n = ramp;
    c.fy = fy;
}

