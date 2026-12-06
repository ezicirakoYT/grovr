//! Kind-2 output stage with a value set. Audio that went through a gain (or a conversion) uses only some sample
//! values: those near round(k·m) for integers k, for a gain m (52 fraction bits) and one of a few rounding rules.
//! The block codes which values of [lo, hi] occur, as corrections to that grid: a value on the grid is taken as
//! present; one off it costs a decision, and next to a present neighbour may also strike that neighbour out. The
//! predictor then works on the index of a value in the sorted list of present ones (0 for value 0, positive
//! indices for positive values, negative for negative).
use super::rc::{cvt, Model, Rc};

/// cvttsd2si to 32 bits: truncation; NaN or out of range gives i32::MIN.
fn cvtt(x: f64) -> i32 { if x > -2147483649.0 && x < 2147483648.0 { x as i32 } else { i32::MIN } }

fn grid(f: u32, m: f64, k: i32) -> i32 {
    let x = k as f64 * m;
    match f {
        0 | 6 => cvtt(x.floor()),
        1 => cvtt(x.ceil()),
        2 => cvtt(if k >= 0 { x.floor() } else { x.ceil() }),
        3 => cvtt(if k >= 0 { x.ceil() } else { x.floor() }),
        4 => cvtt((x + 0.5).floor()),
        _ => cvt(x),
    }
}

/// The index range and the index → value table (indexed from `lo`).
pub struct Set {
    pub min: i32,
    pub max: i32,
    pub lo: i32,
    pub tab: Vec<i32>,
}

pub fn read(rc: &mut Rc, f: u32, m: f64, lo: i32, hi: i32) -> Result<Set, String> {
    if lo > 0 || hi < 0 || f > 6 || (hi as i64 - lo as i64) > 1 << 26 { return Err("bad value set".into()); }
    let n = (hi as i64 - lo as i64 + 1) as usize;
    let at = |v: i32| (v as i64 - lo as i64) as usize;
    let inside = |v: i64| v >= lo as i64 && v <= hi as i64;
    let mut on = vec![0u8; n];
    for k in lo..=hi {
        let v = grid(f, m, k);
        if v >= lo && v <= hi { on[at(v)] = 1; }
    }
    let mut out = vec![0u8; n];
    let mut ms = [Model::new(2, 0x8000), Model::new(2, 0x8000), Model::new(2, 0x8000), Model::new(3, 0x8000)];
    let mut k = lo as i64;
    while k <= hi as i64 {
        let prev = if inside(k - 1) { out[at((k - 1) as i32)] } else { 0 };
        let cur = on[at(k as i32)];
        let next = if inside(k + 1) { on[at((k + 1) as i32)] } else { 0 };
        if cur == 1 { out[at(k as i32)] = 1; k += 1; continue; }
        let s = rc.sym(&mut ms[0]) as u8;
        out[at(k as i32)] = s;
        if s != 0 {
            let mut drop_prev = false;
            let mut drop_next = false;
            if prev == 0 {
                if next == 1 && rc.sym(&mut ms[1]) == 0 { drop_next = true; }
            } else if prev == 1 {
                if next == 0 { if rc.sym(&mut ms[2]) == 0 { drop_prev = true; } }
                else if next == 1 {
                    match rc.sym(&mut ms[3]) { 0 => drop_prev = true, 1 => drop_next = true, _ => {} }
                }
            }
            if drop_prev { out[at((k - 1) as i32)] = 0; }
            if drop_next {
                if inside(k + 1) { out[at((k + 1) as i32)] = 0; }
                k += 2;
                continue;
            }
        }
        k += 1;
    }
    let mut tab = vec![0x0fff_ffff; n];
    tab[at(0)] = 0;
    let mut j = 1i32;
    for v in 1..=hi { if out[at(v)] == 1 { tab[at(j)] = v; j += 1; } }
    let max = j - 1;
    let mut j = -1i32;
    for v in (lo..=-1).rev() { if out[at(v)] == 1 { tab[at(j)] = v; j -= 1; } }
    Ok(Set { min: j + 1, max, lo, tab })
}
