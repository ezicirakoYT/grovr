//! Bakes Grovr's two pieces of generated art into the images it ships (assets/facets.png, assets/hero.png), so the
//! app only loads and scales them. Run after changing either, then rebuild:  cargo run --example bake_art
//! - facets.png: the faceted page background, grey, one period (1350 DIPs) tall and 2600 wide, 1 px per DIP; it tiles
//!   vertically (the lattice's last row is its first moved down one period).
//! - hero.png: the artist header's shards, 2400 x 168 DIPs at 2 px per DIP, fading into the page at the bottom.
use tiny_skia as ts;
use windows::core::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::*;

const PAGE: u32 = 0x161616; // the page surface under the facets
const FACET_PERIOD: f32 = 1350.0;
const FACET_W: f32 = 2600.0;
const HERO_W: f32 = 2400.0;
const HERO_H: f32 = 168.0;
const HERO_FADE: f32 = 0.78; // where it starts fading into the page (a share of its height)
const HERO_DENSITY: f32 = 2.0;

fn col(hex: u32) -> ts::Color { ts::Color::from_rgba8((hex & 255) as u8, ((hex >> 8) & 255) as u8, ((hex >> 16) & 255) as u8, 255) }
fn paint(hex: u32, aa: bool) -> ts::Paint<'static> { let mut p = ts::Paint::default(); p.set_color(col(hex)); p.anti_alias = aa; p }

fn main() -> Result<()> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        // the background: one period, drawn three times (shifted a period up and down) so the triangles crossing its
        // edges wrap around
        let (w, h) = (FACET_W as u32, FACET_PERIOD as u32);
        let mut pm = ts::Pixmap::new(w, h).unwrap();
        pm.fill(col(PAGE));
        let facets = facet_paths(FACET_W);
        for k in [-1.0f32, 0.0, 1.0] {
            let ft = ts::Transform::from_translate(0.0, k * FACET_PERIOD);
            for (g, path) in &facets { pm.fill_path(path, &paint(*g, false), ts::FillRule::Winding, ft, None); }
        }
        let grey: Vec<u8> = pm.data().chunks_exact(4).map(|p| p[0]).collect();
        save_png(&wic, &dir.join("facets.png"), w, h, GUID_WICPixelFormat8bppGray, w, &grey)?;
        // the header: shards, then the fade into the page over its last rows (premultiplied, so every channel)
        let (w, h) = ((HERO_W * HERO_DENSITY) as u32, (HERO_H * HERO_DENSITY) as u32);
        let mut img = ts::Pixmap::new(w, h).unwrap();
        shards(&mut img, HERO_W, HERO_H, HERO_DENSITY);
        let f0 = (h as f32 * HERO_FADE) as usize;
        for (y, row) in img.data_mut().chunks_exact_mut((w * 4) as usize).enumerate().skip(f0) {
            let m = (1.0 - (y - f0) as f32 / (h as usize - f0).max(1) as f32).max(0.0);
            for ch in row.iter_mut() { *ch = (*ch as f32 * m).round() as u8; }
        }
        // shards() writes blue first, so the bytes are already BGRA (premultiplied): straight alpha for the file
        let bgra: Vec<u8> = img.data().chunks_exact(4).flat_map(|p| {
            let a = p[3] as u32;
            let un = |c: u8| if a == 0 { 0 } else { ((c as u32 * 255 + a / 2) / a).min(255) as u8 };
            [un(p[0]), un(p[1]), un(p[2]), p[3]]
        }).collect();
        save_png(&wic, &dir.join("hero.png"), w, h, GUID_WICPixelFormat32bppBGRA, w * 4, &bgra)?;
    }
    println!("wrote {}", dir.display());
    Ok(())
}

unsafe fn save_png(wic: &IWICImagingFactory, path: &std::path::Path, w: u32, h: u32, fmt: GUID, stride: u32, data: &[u8]) -> Result<()> {
    let stream = wic.CreateStream()?;
    stream.InitializeFromFilename(&HSTRING::from(path.as_os_str()), 0x4000_0000)?; // GENERIC_WRITE
    let enc = wic.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
    enc.Initialize(&stream, WICBitmapEncoderNoCache)?;
    let (mut frame, mut props) = (None, None);
    enc.CreateNewFrame(&mut frame, &mut props)?;
    let frame = frame.unwrap();
    frame.Initialize(props.as_ref())?;
    frame.SetSize(w, h)?;
    let mut f = fmt;
    frame.SetPixelFormat(&mut f)?;
    assert!(f == fmt, "the PNG encoder changed the pixel format");
    frame.WritePixels(h, stride, data)?;
    frame.Commit()?;
    enc.Commit()
}

/// The faceted background as grey-grouped triangles, `width` DIPs wide and one period tall, tiling vertically: the
/// lattice's last row is its first row moved down one period. Lit faintly from the right (a band, not a corner glow,
/// since it scrolls with the page).
fn facet_paths(width: f32) -> Vec<(u32, ts::Path)> {
    const CELL: f32 = 150.0;
    let rows = (FACET_PERIOD / CELL) as usize;
    let cols = (width / CELL) as usize + 3;
    let mut seed: u32 = 7;
    let mut rnd = move || { seed = seed.wrapping_mul(1664525).wrapping_add(1013904223); (seed >> 8) as f32 / 16777216.0 };
    let mut p = vec![vec![(0.0f32, 0.0f32); cols]; rows + 1];
    for y in 0..rows {
        for x in 0..cols { p[y][x] = (x as f32 * CELL - CELL + (rnd() - 0.5) * 0.76 * CELL, y as f32 * CELL + (rnd() - 0.5) * 0.76 * CELL); }
    }
    p[rows] = p[0].iter().map(|&(x, y)| (x, y + FACET_PERIOD)).collect();
    let l = { let v = [0.55f32, -0.62, 0.56]; let n = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt(); [v[0] / n, v[1] / n, v[2] / n] };
    let mut groups: std::collections::BTreeMap<u32, ts::PathBuilder> = Default::default();
    for y in 0..rows {
        for x in 0..cols - 1 {
            let (a, b, c, e) = (p[y][x], p[y][x + 1], p[y + 1][x], p[y + 1][x + 1]);
            let tris = if (x + y) % 2 == 1 { [[a, b, e], [a, e, c]] } else { [[a, b, c], [b, e, c]] };
            for t in tris {
                let (nx, ny) = (rnd() - 0.5, rnd() - 0.5);
                let m = (nx * nx + ny * ny + 1.0).sqrt();
                let lam = ((nx * l[0] + ny * l[1] + l[2]) / m).max(0.0);
                let cx = (t[0].0 + t[1].0 + t[2].0) / 3.0 / 1920.0;
                let glow = (1.0 - (cx - 0.82).abs() / 1.05).max(0.0) * 0.8;
                let v = (14.0 + 13.0 * lam * (0.45 + 0.75 * glow) + 4.0 * glow).round() as u32;
                let pb = groups.entry(v).or_default();
                pb.move_to(t[0].0, t[0].1); pb.line_to(t[1].0, t[1].1); pb.line_to(t[2].0, t[2].1); pb.close();
            }
        }
    }
    groups.into_iter().filter_map(|(v, pb)| pb.finish().map(|p| (v * 0x010101, p))).collect()
}

/// The shards: a Delaunay mesh of scattered points (denser toward the right, where the light falls), each triangle a
/// facet tilted at random and lit by one light from the upper right; the brighter facets' edges drawn in the light's
/// colour with a soft halo. `wd` × `hd` DIPs at scale `s`; the composition sits at the right end (as a page of about
/// 1330 DIPs shows it), so a wider page shows more of its quiet left. Colours are given blue-first: the canvas is BGRA.
fn shards(img: &mut ts::Pixmap, wd: f32, hd: f32, s: f32) {
    let mut seed = 3u32;
    let mut rnd = move || { seed = seed.wrapping_mul(1664525).wrapping_add(1013904223); (seed >> 8) as f32 / 16777216.0 };
    let n_base = (46.0 * wd / 1328.0).round() as usize;
    let mut pts: Vec<(f32, f32)> = (0..n_base).map(|_| (rnd() * (wd + 200.0) - 100.0, rnd() * (hd + 200.0) - 100.0)).collect();
    let focus = wd - 1328.0 * 0.3;
    pts.extend((0..30).map(|_| (focus + (rnd() - 0.5) * 500.0, rnd() * (hd + 60.0) - 30.0)));
    let light = { let v = [0.55f32, -0.55, 0.62]; let n = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt(); [v[0] / n, v[1] / n, v[2] / n] };
    let bgr = |r: f32, g: f32, b: f32, a: f32| ts::Color::from_rgba(b.clamp(0.0, 1.0), g.clamp(0.0, 1.0), r.clamp(0.0, 1.0), a.clamp(0.0, 1.0)).unwrap_or(ts::Color::BLACK);
    img.fill(bgr(14.0 / 255.0, 15.0 / 255.0, 18.0 / 255.0, 1.0));
    let mut pm = img.as_mut();
    let mut edges: Vec<(ts::Path, [f32; 3], f32)> = Vec::new();
    for t in delaunay(&pts) {
        let p = [pts[t[0]], pts[t[1]], pts[t[2]]];
        let (nx, ny) = (rnd() * 1.8 - 0.9, rnd() * 1.8 - 0.9);
        let nl_ = (nx * nx + ny * ny + 1.0).sqrt();
        let lit = ((nx * light[0] + ny * light[1] + light[2]) / nl_).max(0.0).powi(4);
        let cx = (p[0].0 + p[1].0 + p[2].0) / 3.0;
        let u = 1.0 - (wd - cx) / 1328.0; // where it is in the composition
        let k = 0.5 + 0.5 * ((u - 0.15) / 0.5).clamp(0.0, 1.0);
        let tint = if nx < 0.0 { [110.0f32, 170.0, 255.0] } else { [255.0f32, 170.0, 90.0] }; // cool facing away, copper toward
        let v = 15.0 + 70.0 * lit * k + 10.0 * k;
        let c = [v + tint[0] * 0.10 * lit * k, v + tint[1] * 0.10 * lit * k, v * 1.06 + tint[2] * 0.10 * lit * k];
        let mut pb = ts::PathBuilder::new();
        pb.move_to(p[0].0 * s, p[0].1 * s); pb.line_to(p[1].0 * s, p[1].1 * s); pb.line_to(p[2].0 * s, p[2].1 * s); pb.close();
        let Some(path) = pb.finish() else { continue };
        let mut paint = ts::Paint::default();
        paint.set_color(bgr(c[0] / 255.0, c[1] / 255.0, c[2] / 255.0, 1.0)); paint.anti_alias = true;
        pm.fill_path(&path, &paint, ts::FillRule::Winding, ts::Transform::identity(), None);
        // a hairline of the same colour closes the seam anti-aliasing leaves between neighbours
        pm.stroke_path(&path, &paint, &ts::Stroke { width: 0.8, ..Default::default() }, ts::Transform::identity(), None);
        if lit > 0.2 { edges.push((path, tint, 0.95 * (lit * 1.6).min(1.0) * k)); }
    }
    // the lit edges over every facet: a soft halo, then the line
    for (path, tint, a) in &edges {
        for (wd_, al) in [(7.0f32, 0.10f32), (3.5, 0.22), (1.0, 1.0)] {
            let mut paint = ts::Paint::default();
            paint.set_color(bgr(tint[0] / 255.0, tint[1] / 255.0, tint[2] / 255.0, a * al)); paint.anti_alias = true;
            pm.stroke_path(path, &paint, &ts::Stroke { width: wd_ * s, line_join: ts::LineJoin::Round, ..Default::default() }, ts::Transform::identity(), None);
        }
    }
}

/// The Delaunay triangulation of a few hundred points at most (Bowyer–Watson): triangles as point indices.
fn delaunay(pts: &[(f32, f32)]) -> Vec<[usize; 3]> {
    let n = pts.len();
    if n < 3 { return Vec::new(); }
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for &(x, y) in pts { x0 = x0.min(x); y0 = y0.min(y); x1 = x1.max(x); y1 = y1.max(y); }
    let (d, mx, my) = ((x1 - x0).max(y1 - y0) * 20.0, (x0 + x1) / 2.0, (y0 + y1) / 2.0);
    let mut p: Vec<(f64, f64)> = pts.iter().map(|&(x, y)| (x as f64, y as f64)).collect();
    p.extend([((mx - d) as f64, (my - d) as f64), (mx as f64, (my + d) as f64), ((mx + d) as f64, (my - d) as f64)]);
    let inside = |t: &[usize; 3], x: f64, y: f64| {
        let (a, b, c) = (p[t[0]], p[t[1]], p[t[2]]);
        let dd = 2.0 * (a.0 * (b.1 - c.1) + b.0 * (c.1 - a.1) + c.0 * (a.1 - b.1));
        if dd.abs() < 1e-12 { return false; }
        let (a2, b2, c2) = (a.0 * a.0 + a.1 * a.1, b.0 * b.0 + b.1 * b.1, c.0 * c.0 + c.1 * c.1);
        let ux = (a2 * (b.1 - c.1) + b2 * (c.1 - a.1) + c2 * (a.1 - b.1)) / dd;
        let uy = (a2 * (c.0 - b.0) + b2 * (a.0 - c.0) + c2 * (b.0 - a.0)) / dd;
        (x - ux).powi(2) + (y - uy).powi(2) < (a.0 - ux).powi(2) + (a.1 - uy).powi(2)
    };
    let mut tris: Vec<[usize; 3]> = vec![[n, n + 1, n + 2]];
    for i in 0..n {
        let (x, y) = p[i];
        let bad: Vec<usize> = (0..tris.len()).filter(|&k| inside(&tris[k], x, y)).collect();
        let has = |t: &[usize; 3], a: usize, b: usize| (0..3).any(|j| (t[j] == a && t[(j + 1) % 3] == b) || (t[j] == b && t[(j + 1) % 3] == a));
        let mut ring: Vec<(usize, usize)> = Vec::new();
        for &k in &bad {
            let t = tris[k];
            for j in 0..3 {
                let (a, b) = (t[j], t[(j + 1) % 3]);
                if !bad.iter().any(|&o| o != k && has(&tris[o], a, b)) { ring.push((a, b)); }
            }
        }
        for &k in bad.iter().rev() { tris.swap_remove(k); }
        tris.extend(ring.into_iter().map(|(a, b)| [a, b, i]));
    }
    tris.retain(|t| t.iter().all(|&v| v < n));
    tris
}
