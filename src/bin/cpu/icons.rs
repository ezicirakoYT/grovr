//! The design's icons, taken verbatim from the HTML mockup's SVGs, plus a small SVG path-data reader
//! (M L H V C S Q T A Z, absolute and relative, implicit repeats, compact numbers like ".8.8" and "2.6l").
use tiny_skia as ts;

/// One SVG element of an icon: stroked with the given width (in viewBox units) or filled.
pub struct Part { pub path: ts::Path, pub stroke: Option<f32>, pub round_join: bool }
pub struct Icon { pub parts: Vec<Part>, pub vb: f32 }

pub fn stroke(d: &str, w: f32, vb: f32) -> Icon { Icon { parts: vec![Part { path: path(d).expect("icon path"), stroke: Some(w), round_join: true }], vb } }
pub fn fill(d: &str, vb: f32) -> Icon { Icon { parts: vec![Part { path: path(d).expect("icon path"), stroke: None, round_join: true }], vb } }
impl Icon {
    pub fn with(mut self, other: Icon) -> Icon { self.parts.extend(other.parts); self }
    pub fn no_round_join(mut self) -> Icon { for p in &mut self.parts { p.round_join = false; } self }
}
pub fn circle(cx: f32, cy: f32, r: f32, w: Option<f32>, vb: f32) -> Icon {
    Icon { parts: vec![Part { path: ts::PathBuilder::from_circle(cx, cy, r).unwrap(), stroke: w, round_join: true }], vb }
}

pub struct Icons {
    pub prev: Icon, pub next: Icon, pub pause: Icon, pub play: Icon,
    pub shuffle: Icon, pub repeat: Icon, pub speaker: Icon, pub lyrics: Icon, pub queue: Icon, pub eq: Icon,
    pub heart: Icon, pub star_full: Icon, pub star_empty: Icon, pub search: Icon, pub chevron: Icon, pub check: Icon,
    // album panel (mockup: PBTN, SPK, PAUSED, the close ×) and the grid's now-playing marker (PLAYING)
    pub play_fill: Icon, pub pause_fill: Icon, pub speaker_fill: Icon, pub paused_small: Icon, pub close: Icon,
    // a loved track's heart, the placeholder for albums without art, the side pane's ×
    pub heart_fill: Icon, pub disc: Icon, pub close16: Icon, pub folder: Icon, pub note: Icon,
    // an artist without a picture of their own: a head and shoulders
    pub person: Icon,
    // an Up next row being moved: three short lines, the handle it is held by
    pub grip: Icon,
}

pub fn icons() -> Icons {
    const STAR: &str = "M12 3.5l2.6 5.4 5.9.8-4.3 4.1 1 5.9L12 16.9l-5.2 2.8 1-5.9-4.3-4.1 5.9-.8z";
    Icons {
        prev: stroke("M6 5v14", 1.6, 24.0).with(stroke("M18 5.8v12.4a.8.8 0 0 1-1.25.66L8.2 12.66a.8.8 0 0 1 0-1.32l8.55-6.2A.8.8 0 0 1 18 5.8z", 1.6, 24.0)),
        next: stroke("M18 5v14", 1.6, 24.0).with(stroke("M6 5.8v12.4a.8.8 0 0 0 1.25.66l8.55-6.2a.8.8 0 0 0 0-1.32L7.25 5.14A.8.8 0 0 0 6 5.8z", 1.6, 24.0)),
        pause: stroke("M8.5 5v14M15.5 5v14", 1.7, 24.0),
        play: stroke("M7 4.8v14.4a.8.8 0 0 0 1.22.68l11.5-7.2a.8.8 0 0 0 0-1.36L8.22 4.12A.8.8 0 0 0 7 4.8z", 1.6, 24.0),
        shuffle: stroke("M3 7h2.8c1.8 0 2.7.8 3.9 2.6l2.6 4.8c1.2 1.8 2.1 2.6 3.9 2.6H21M3 17h2.8c1.3 0 2.1-.4 2.9-1.4M13.3 8.4c.8-1 1.6-1.4 2.9-1.4H21M18.5 4.5 21 7l-2.5 2.5M18.5 14.5 21 17l-2.5 2.5", 1.6, 24.0),
        repeat: stroke("M4 11V9.5A2.5 2.5 0 0 1 6.5 7H20M17 4l3 3-3 3M20 13v1.5a2.5 2.5 0 0 1-2.5 2.5H4M7 20l-3-3 3-3", 1.6, 24.0),
        speaker: stroke("M4 9.5v5h3.2L12 18.5v-13L7.2 9.5z", 1.5, 24.0).with(stroke("M15.5 9a4 4 0 0 1 0 6", 1.5, 24.0)),
        lyrics: stroke("M4 6h16M4 11h16M4 16h10", 1.6, 24.0).no_round_join(),
        queue: stroke("M4 6h12M4 11h12M4 16h8M17 14v6l4-3z", 1.6, 24.0),
        eq: stroke("M6 4v16M12 4v16M18 4v16M4 9h4M10 15h4M16 7h4", 1.5, 24.0).no_round_join(),
        heart: stroke("M12 20s-7.5-4.4-7.5-10A4.3 4.3 0 0 1 12 7.3 4.3 4.3 0 0 1 19.5 10c0 5.6-7.5 10-7.5 10z", 1.5, 24.0),
        star_full: fill(STAR, 24.0).with(stroke(STAR, 1.5, 24.0)),
        star_empty: stroke(STAR, 1.5, 24.0),
        search: circle(8.0, 8.0, 5.25, Some(1.6), 18.0).with(stroke("M12 12l3.5 3.5", 1.6, 18.0)),
        chevron: stroke("M2 3.5l3 3 3-3", 1.3, 10.0),
        check: stroke("M2.5 6.4l2.4 2.4 4.6-5.2", 1.3, 12.0),
        play_fill: fill("M7 4.8v14.4l12-7.2z", 24.0),
        pause_fill: fill("M7 4.5h2a1 1 0 0 1 1 1v13a1 1 0 0 1-1 1H7a1 1 0 0 1-1-1v-13a1 1 0 0 1 1-1zM15 4.5h2a1 1 0 0 1 1 1v13a1 1 0 0 1-1 1h-2a1 1 0 0 1-1-1v-13a1 1 0 0 1 1-1z", 24.0),
        speaker_fill: fill("M4 9.5v5h3.2L12 18.5v-13L7.2 9.5z", 24.0).with(stroke("M15.5 9a4 4 0 0 1 0 6", 1.8, 24.0)),
        paused_small: fill("M2.6 1.5h1.4a.6.6 0 0 1 .6.6v7.8a.6.6 0 0 1-.6.6H2.6a.6.6 0 0 1-.6-.6V2.1a.6.6 0 0 1 .6-.6zM8 1.5h1.4a.6.6 0 0 1 .6.6v7.8a.6.6 0 0 1-.6.6H8a.6.6 0 0 1-.6-.6V2.1a.6.6 0 0 1 .6-.6z", 12.0),
        close: stroke("M2 2l6 6M8 2l-6 6", 1.6, 10.0),
        heart_fill: fill("M12 20s-7.5-4.4-7.5-10A4.3 4.3 0 0 1 12 7.3 4.3 4.3 0 0 1 19.5 10c0 5.6-7.5 10-7.5 10z", 24.0)
            .with(stroke("M12 20s-7.5-4.4-7.5-10A4.3 4.3 0 0 1 12 7.3 4.3 4.3 0 0 1 19.5 10c0 5.6-7.5 10-7.5 10z", 1.5, 24.0)),
        disc: circle(12.0, 12.0, 8.0, Some(1.1), 24.0).with(circle(12.0, 12.0, 2.0, Some(1.1), 24.0)),
        person: fill("M12 12.4a4.3 4.3 0 1 0 0-8.6 4.3 4.3 0 0 0 0 8.6zM4.2 21c.4-4.3 3.6-6.9 7.8-6.9s7.4 2.6 7.8 6.9z", 24.0),
        close16: stroke("M4 4l8 8M12 4l-8 8", 1.5, 16.0),
        note: stroke("M9 17.5V6.5l10-2.2v11", 1.1, 24.0).with(circle(6.8, 17.5, 2.2, Some(1.1), 24.0)).with(circle(16.8, 15.3, 2.2, Some(1.1), 24.0)),
        folder: stroke("M3.5 7.5A1.5 1.5 0 0 1 5 6h4l2 2h8a1.5 1.5 0 0 1 1.5 1.5v8A1.5 1.5 0 0 1 19 19H5a1.5 1.5 0 0 1-1.5-1.5z", 1.1, 24.0),
        grip: stroke("M5 7.5h14M5 12h14M5 16.5h14", 1.6, 24.0).no_round_join(),
    }
}

// ---------- SVG path data

struct Rd<'a> { b: &'a [u8], i: usize }
impl Rd<'_> {
    fn skip(&mut self) { while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b',' | b'\n' | b'\t' | b'\r') { self.i += 1; } }
    fn at_num(&mut self) -> bool { self.skip(); self.i < self.b.len() && matches!(self.b[self.i], b'0'..=b'9' | b'.' | b'-' | b'+') }
    fn num(&mut self) -> Option<f32> {
        self.skip();
        let s = self.i;
        if self.i < self.b.len() && matches!(self.b[self.i], b'-' | b'+') { self.i += 1; }
        let mut dot = false;
        while self.i < self.b.len() {
            match self.b[self.i] {
                b'0'..=b'9' => self.i += 1,
                b'.' if !dot => { dot = true; self.i += 1 }
                b'e' | b'E' => { self.i += 1; if self.i < self.b.len() && matches!(self.b[self.i], b'-' | b'+') { self.i += 1; } }
                _ => break,
            }
        }
        std::str::from_utf8(&self.b[s..self.i]).ok()?.parse().ok()
    }
    /// Arc flags are single characters and may be written without separators ("0 01" or "011").
    fn flag(&mut self) -> Option<bool> { self.skip(); let c = *self.b.get(self.i)?; self.i += 1; match c { b'0' => Some(false), b'1' => Some(true), _ => None } }
}

pub fn path(d: &str) -> Option<ts::Path> {
    let mut r = Rd { b: d.as_bytes(), i: 0 };
    let mut pb = ts::PathBuilder::new();
    let (mut x, mut y, mut sx, mut sy) = (0f32, 0f32, 0f32, 0f32);
    let (mut cx2, mut cy2) = (0f32, 0f32); // last control point (for S/T reflection)
    let mut cmd = b'M';
    let mut last = b' ';
    loop {
        r.skip();
        if r.i >= r.b.len() { break; }
        let c = r.b[r.i];
        if c.is_ascii_alphabetic() { cmd = c; r.i += 1; } else if !r.at_num() { return None; }
        let rel = cmd.is_ascii_lowercase();
        let (ox, oy) = if rel { (x, y) } else { (0.0, 0.0) };
        match cmd.to_ascii_uppercase() {
            b'M' => {
                let (nx, ny) = (r.num()? + ox, r.num()? + oy);
                pb.move_to(nx, ny); x = nx; y = ny; sx = nx; sy = ny;
                cmd = if rel { b'l' } else { b'L' }; // further pairs are implicit line-tos
            }
            b'L' => { let (nx, ny) = (r.num()? + ox, r.num()? + oy); pb.line_to(nx, ny); x = nx; y = ny; }
            b'H' => { let nx = r.num()? + ox; pb.line_to(nx, y); x = nx; }
            b'V' => { let ny = r.num()? + oy; pb.line_to(x, ny); y = ny; }
            b'C' => {
                let (x1, y1, x2, y2, nx, ny) = (r.num()? + ox, r.num()? + oy, r.num()? + ox, r.num()? + oy, r.num()? + ox, r.num()? + oy);
                pb.cubic_to(x1, y1, x2, y2, nx, ny); cx2 = x2; cy2 = y2; x = nx; y = ny;
            }
            b'S' => {
                let (x1, y1) = if matches!(last.to_ascii_uppercase(), b'C' | b'S') { (2.0 * x - cx2, 2.0 * y - cy2) } else { (x, y) };
                let (x2, y2, nx, ny) = (r.num()? + ox, r.num()? + oy, r.num()? + ox, r.num()? + oy);
                pb.cubic_to(x1, y1, x2, y2, nx, ny); cx2 = x2; cy2 = y2; x = nx; y = ny;
            }
            b'Q' => {
                let (x1, y1, nx, ny) = (r.num()? + ox, r.num()? + oy, r.num()? + ox, r.num()? + oy);
                pb.quad_to(x1, y1, nx, ny); cx2 = x1; cy2 = y1; x = nx; y = ny;
            }
            b'T' => {
                let (x1, y1) = if matches!(last.to_ascii_uppercase(), b'Q' | b'T') { (2.0 * x - cx2, 2.0 * y - cy2) } else { (x, y) };
                let (nx, ny) = (r.num()? + ox, r.num()? + oy);
                pb.quad_to(x1, y1, nx, ny); cx2 = x1; cy2 = y1; x = nx; y = ny;
            }
            b'A' => {
                let (rx, ry, rot) = (r.num()?, r.num()?, r.num()?);
                let (large, sweep) = (r.flag()?, r.flag()?);
                let (nx, ny) = (r.num()? + ox, r.num()? + oy);
                arc(&mut pb, x, y, rx, ry, rot, large, sweep, nx, ny); x = nx; y = ny;
            }
            b'Z' => { pb.close(); x = sx; y = sy; }
            _ => return None,
        }
        last = cmd;
    }
    pb.finish()
}

/// SVG endpoint arc → cubic Béziers (SVG 1.1 implementation notes F.6.5), at most 90° per segment.
#[allow(clippy::too_many_arguments)]
fn arc(pb: &mut ts::PathBuilder, x1: f32, y1: f32, rx: f32, ry: f32, rot: f32, large: bool, sweep: bool, x2: f32, y2: f32) {
    if (x1 - x2).abs() < 1e-6 && (y1 - y2).abs() < 1e-6 { return; }
    let (mut rx, mut ry) = (rx.abs(), ry.abs());
    if rx < 1e-6 || ry < 1e-6 { pb.line_to(x2, y2); return; }
    let (sp, cp) = rot.to_radians().sin_cos();
    let (dx, dy) = ((x1 - x2) / 2.0, (y1 - y2) / 2.0);
    let (x1p, y1p) = (cp * dx + sp * dy, -sp * dx + cp * dy);
    let lam = x1p * x1p / (rx * rx) + y1p * y1p / (ry * ry);
    if lam > 1.0 { rx *= lam.sqrt(); ry *= lam.sqrt(); }
    let num = rx * rx * ry * ry - rx * rx * y1p * y1p - ry * ry * x1p * x1p;
    let den = rx * rx * y1p * y1p + ry * ry * x1p * x1p;
    let k = (num / den).max(0.0).sqrt() * if large == sweep { -1.0 } else { 1.0 };
    let (cxp, cyp) = (k * rx * y1p / ry, -k * ry * x1p / rx);
    let (cx, cy) = (cp * cxp - sp * cyp + (x1 + x2) / 2.0, sp * cxp + cp * cyp + (y1 + y2) / 2.0);
    let ang = |ux: f32, uy: f32, vx: f32, vy: f32| (ux * vy - uy * vx).atan2(ux * vx + uy * vy);
    let t1 = ang(1.0, 0.0, (x1p - cxp) / rx, (y1p - cyp) / ry);
    let mut dt = ang((x1p - cxp) / rx, (y1p - cyp) / ry, (-x1p - cxp) / rx, (-y1p - cyp) / ry);
    if !sweep && dt > 0.0 { dt -= std::f32::consts::TAU; }
    if sweep && dt < 0.0 { dt += std::f32::consts::TAU; }
    let n = (dt.abs() / std::f32::consts::FRAC_PI_2).ceil().max(1.0) as usize;
    let d = dt / n as f32;
    let t = 4.0 / 3.0 * (d / 4.0).tan();
    let pt = |a: f32| (cx + rx * a.cos() * cp - ry * a.sin() * sp, cy + rx * a.cos() * sp + ry * a.sin() * cp);
    let dv = |a: f32| (-rx * a.sin() * cp - ry * a.cos() * sp, -rx * a.sin() * sp + ry * a.cos() * cp);
    let mut a = t1;
    for i in 0..n {
        let b = a + d;
        let (p0, p3) = (pt(a), if i + 1 == n { (x2, y2) } else { pt(b) });
        let (d0, d3) = (dv(a), dv(b));
        pb.cubic_to(p0.0 + t * d0.0, p0.1 + t * d0.1, p3.0 - t * d3.0, p3.1 - t * d3.1, p3.0, p3.1);
        a = b;
    }
}
