//! Drawing in order. Everything a frame draws (shapes, icons, sprites, text) goes into one list in the order it's
//! asked for, and is painted in that order: what's drawn later is on top, always. There are no layers of "shapes now,
//! text later" to get wrong.
//!
//! The list is painted by flush(): at the end of each part of the frame, and before anything draws straight into the
//! frame's pixels (pm() and px() flush first), so those keep their place in the order too. Text is the costly part:
//! a string not drawn before is handed to the text workers the moment it's asked for, and the list waits for its
//! sprite only when it's reached — strings are still made side by side.
use crate::*;
use std::collections::HashSet;
use std::rc::Rc;

/// One thing to draw, its geometry already in pixels (and cut to a glide frame's strip, as it was when asked for).
pub(crate) enum Op {
    /// A string, its sprite's key (None: drawn straight with DirectWrite, uncached), whether the sprite was already made
    /// when it was asked for, and the pixel rows and columns it may touch.
    Text { t: Text, key: Option<TextKey>, ready: bool, rows: (i32, i32), cols: Option<(i32, i32)> },
    Rect { r: ts::Rect, c: u32 },
    /// A path filled into the pixel rows `rows` (the strip a glide frame draws: its top and height), or the whole frame.
    Fill { path: ts::Path, paint: ts::Paint<'static>, rows: Option<(i32, i32)> },
    /// A premultiplied sprite composited at (x, y), within the pixel rows [y0, y1).
    Sprite { img: Rc<ts::Pixmap>, x: i32, y: i32, y0: i32, y1: i32 },
    Icon { ic: *const icons::Icon, x: f32, y: f32, size: f32, color: u32 },
}

impl App {
    /// A string to draw (in its place in the order). Its lines cut short are noted for their tooltips.
    pub(crate) unsafe fn text(&self, t: Text) {
        let s = self.s;
        // the rows it may touch: the text clip, cut to the strip in a glide frame (ink may overhang its box by a few
        // pixels, so text near the strip is drawn too, clipped to it)
        let (ca, cz) = { let (a, z) = self.text_clip.unwrap_or((-1e9, 1e9)); self.strip.map_or((a, z), |(sa, sz)| (a.max(sa), z.min(sz))) };
        if t.r.3 + 6.0 <= ca || t.r.1 - 6.0 >= cz { return; }
        if !matches!(t.font, F_BIO | F_LYRIC | F_LYRIC_C) && !t.s.is_empty() && t.r.2 - t.r.0 >= 8.0 && self.text_w(&t.s, t.font) > t.r.2 - t.r.0 + 0.5 {
            let cut = ((t.r.0, t.r.1, t.r.2, t.r.3), t.s.clone());
            if self.paging { self.page_cuts.borrow_mut().push(cut) } else { self.cuts.borrow_mut().push(cut) }
        }
        let rows = ((ca * s).round().max(0.0) as i32, (cz * s).round().min(self.canvas.h as f32) as i32);
        let cols = self.text_clip_x.map(|(a, z)| (((a * s).round() as i32).max(0), ((z * s).round() as i32).min(self.canvas.w as i32)));
        let key = (!self.live && !self.text_direct.get()).then(|| self.text_key(&t));
        let ready = key.as_ref().map_or(true, |k| self.want_sprite(k, &t));
        self.ops.borrow_mut().push(Op::Text { t, key, ready, rows, cols });
    }
    fn text_key(&self, t: &Text) -> TextKey {
        let s = self.s;
        let (l, tp, r, b) = t.r;
        let (px, py) = (l * s, tp * s);
        let (fx, fy) = (((px - px.floor()) * 256.0).round() as u16, ((py - py.floor()) * 256.0).round() as u16);
        TextKey { s: t.s.clone(), font: t.font, w: (r - l).to_bits(), h: (b - tp).to_bits(), right: t.right, spacing: t.spacing, color: t.color, fx, fy }
    }
    /// A string's sprite will be needed: unless it's made (true) or being made, the text workers start on it now.
    fn want_sprite(&self, k: &TextKey, t: &Text) -> bool {
        if self.sprites.borrow().contains_key(k) { return true; }
        if self.making.borrow().contains(k) { return false; }
        let mut pool = self.text_pool.borrow_mut();
        let p = pool.get_or_insert_with(TextPool::new);
        if p.tx.send((k.clone(), t.clone(), self.s, self.sprite_gen)).is_ok() { self.making.borrow_mut().insert(k.clone()); }
        false
    }

    /// A filled rectangle in DIPs (snapped to pixels, cut to a glide frame's strip).
    pub(crate) unsafe fn rect(&self, l: f32, t: f32, r: f32, b: f32, c: u32) {
        let s = self.s;
        let (t, b) = match self.strip { Some((a, z)) => (t.max(a), b.min(z)), None => (t, b) };
        if b <= t { return; }
        if let Some(r) = ts::Rect::from_ltrb((l * s).round(), (t * s).round(), (r * s).round(), (b * s).round()) { self.ops.borrow_mut().push(Op::Rect { r, c }); }
    }
    /// A rounded rectangle in DIPs; `a` < 255 blends it.
    pub(crate) unsafe fn rrect(&self, l: f32, t: f32, r: f32, b: f32, rad: f32, c: u32, a: u8) {
        let s = self.s;
        if let Some(path) = rrect_path((l * s).round(), (t * s).round(), (r * s).round(), (b * s).round(), rad * s, true, true) {
            self.ops.borrow_mut().push(Op::Fill { path, paint: if a == 255 { paint(c, true) } else { painta(c, a) }, rows: self.strip_rows() });
        }
    }
    /// A rounded rectangle cut (square) by the rows [top, bottom) DIPs, like a row sliding under a header. The shape is
    /// rendered once (per size and colour) and composited, so it comes out the same however a frame cuts it.
    pub(crate) unsafe fn rrect_in(&self, l: f32, t: f32, r: f32, b: f32, rad: f32, c: u32, a: u8, top: f32, bottom: f32) {
        let s = self.s;
        let (x, y) = ((l * s).round() as i32, (t * s).round() as i32);
        let (w, h) = (((r * s).round() as i32 - x).max(1) as u32, ((b * s).round() as i32 - y).max(1) as u32);
        let key = (w, h, c, a);
        let img = {
            let mut cache = self.shape_sprites.borrow_mut();
            if !cache.contains_key(&key) {
                let mut sp = ts::Pixmap::new(w, h).unwrap();
                if let Some(p) = rrect_path(0.0, 0.0, w as f32, h as f32, rad * s, true, true) {
                    sp.fill_path(&p, &if a == 255 { paint(c, true) } else { painta(c, a) }, ts::FillRule::Winding, ts::Transform::identity(), None);
                }
                if cache.len() > 32 { cache.clear(); }
                cache.insert(key, Rc::new(sp));
            }
            cache[&key].clone()
        };
        let (h0, h1) = self.strip_span();
        let (y0, y1) = (((top * s).round() as i32).max(h0), ((bottom * s).round() as i32).min(h1));
        self.ops.borrow_mut().push(Op::Sprite { img, x, y, y0, y1 });
    }
    /// A page icon: rendered once into a small sprite, then composited (per pixel, so a glide frame drawing it in two
    /// strips gets exactly what a full frame gets — a stroke cut by a pixmap's edge anti-aliases differently).
    pub(crate) unsafe fn page_icon(&self, ic: &icons::Icon, x: f32, y: f32, size: f32, color: u32) { self.page_icon_in(ic, x, y, size, color, -1e9, 1e9); }
    /// A page icon cut to the rows [top, bottom) DIPs (a mark in a list row sliding under its header).
    pub(crate) unsafe fn page_icon_in(&self, ic: &icons::Icon, x: f32, y: f32, size: f32, color: u32, top: f32, bottom: f32) {
        let s = self.s;
        let px = (size * s).ceil() as u32 + 2;
        let key = (ic as *const icons::Icon as usize, color, px);
        let img = {
            let mut cache = self.icon_sprites.borrow_mut();
            if !cache.contains_key(&key) {
                let mut sp = ts::Pixmap::new(px, px).unwrap();
                draw_icon(&mut sp.as_mut(), ic, 1.0 / s, 1.0 / s, size, color, s);
                if cache.len() > 64 { cache.clear(); }
                cache.insert(key, Rc::new(sp));
            }
            cache[&key].clone()
        };
        let (h0, h1) = self.strip_span();
        let (y0, y1) = (h0.max((top * s).round().max(-1e9) as i32), h1.min((bottom * s).round().min(1e9) as i32));
        self.ops.borrow_mut().push(Op::Sprite { img, x: (x * s).round() as i32 - 1, y: (y * s).round() as i32 - 1, y0, y1 });
    }
    /// One of the design's icons, its top-left at (x, y) DIPs, `size` DIPs.
    pub(crate) unsafe fn icon(&self, ic: &icons::Icon, x: f32, y: f32, size: f32, color: u32) { self.ops.borrow_mut().push(Op::Icon { ic, x, y, size, color }); }

    /// The pixel rows a glide frame draws (top, height), padded; None for a full frame.
    fn strip_rows(&self) -> Option<(i32, i32)> {
        let (a, z) = self.strip?;
        let ch = self.canvas.h as i32;
        let (y0, y1) = (((a * self.s).round() as i32 - self.strip_pad).clamp(0, ch), ((z * self.s).round() as i32 + self.strip_pad).clamp(0, ch));
        Some((y0, (y1 - y0).max(1)))
    }
    /// The pixel rows [from, to) a glide frame draws, or the whole frame's.
    fn strip_span(&self) -> (i32, i32) { self.strip_rows().map_or((0, self.canvas.h as i32), |(y0, n)| (y0, y0 + n)) }

    /// Paints everything asked for so far, in order. Cheap when there's nothing.
    pub(crate) unsafe fn flush(&self) {
        let ops = std::mem::take(&mut *self.ops.borrow_mut());
        if ops.is_empty() { return; }
        let (cw, ch) = (self.canvas.w as i32, self.canvas.h as i32);
        let whole = || ts::PixmapMut::from_bytes(std::slice::from_raw_parts_mut(self.canvas.bits, (cw * ch * 4) as usize), cw as u32, ch as u32).unwrap();
        // the sprites still being made: the UI thread makes its share while it waits
        self.collect_sprites(&ops);
        for op in ops {
            match op {
                Op::Rect { r, c } => whole().fill_rect(r, &paint(c, false), ts::Transform::identity(), None),
                Op::Fill { path, paint, rows: None } => whole().fill_path(&path, &paint, ts::FillRule::Winding, ts::Transform::identity(), None),
                Op::Fill { path, paint, rows: Some((y0, n)) } => {
                    let b = std::slice::from_raw_parts_mut(self.canvas.bits.add(y0 as usize * cw as usize * 4), cw as usize * n as usize * 4);
                    if let Some(mut pm) = ts::PixmapMut::from_bytes(b, cw as u32, n as u32) { pm.fill_path(&path, &paint, ts::FillRule::Winding, ts::Transform::from_translate(0.0, -(y0 as f32)), None); }
                }
                Op::Sprite { img, x, y, y0, y1 } => composite(std::slice::from_raw_parts_mut(self.canvas.bits, (cw * ch * 4) as usize), cw, ch, &img, x, y, y0, y1),
                Op::Icon { ic, x, y, size, color } => draw_icon(&mut whole(), &*ic, x, y, size, color, self.s),
                Op::Text { t, key: None, .. } => self.draw_texts(std::slice::from_ref(&t)), // straight, uncached
                Op::Text { t, key: Some(k), rows, cols, .. } => self.blend_sprite(&t, &k, rows, cols),
            }
        }
    }
    /// Waits for the sprites this list needs that the workers are making (making some itself meanwhile); any still
    /// missing (a worker that failed) are made here.
    unsafe fn collect_sprites(&self, ops: &[Op]) {
        // (only those not made when they were asked for: the rest are known to be there)
        let need: Vec<(&TextKey, &Text)> = ops.iter().filter_map(|o| match o { Op::Text { t, key: Some(k), ready: false, .. } => Some((k, t)), _ => None }).filter(|(k, _)| !self.sprites.borrow().contains_key(*k)).collect();
        if need.is_empty() { return; }
        let pool = self.text_pool.borrow();
        if let Some(p) = pool.as_ref() {
            let mut left: HashSet<&TextKey> = need.iter().map(|x| x.0).filter(|k| self.making.borrow().contains(*k)).collect();
            while !left.is_empty() {
                // a job of our own first (the workers may be busy), else wait for theirs
                let job = p.jobs.try_lock().ok().and_then(|rx| rx.try_recv().ok());
                let (k, sp) = match job {
                    Some((k, t, s, gen)) => { let sp = make_sprite(&self.dw, &self.fonts, &mut self.scratch.borrow_mut(), &self.gamma, &t, s, gen); (k, sp) }
                    None => match p.done.recv() { Ok(x) => x, Err(_) => break },
                };
                self.making.borrow_mut().remove(&k);
                left.remove(&k);
                if let Some(sp) = sp { self.sprites.borrow_mut().insert(k, sp); }
            }
            // what came back meanwhile for later lists
            while let Ok((k, sp)) = p.done.try_recv() { self.making.borrow_mut().remove(&k); if let Some(sp) = sp { self.sprites.borrow_mut().insert(k, sp); } }
        }
        drop(pool);
        for (k, t) in need {
            if self.sprites.borrow().contains_key(k) { continue; }
            self.making.borrow_mut().remove(k);
            if let Some(sp) = make_sprite(&self.dw, &self.fonts, &mut self.scratch.borrow_mut(), &self.gamma, t, self.s, self.sprite_gen) { self.sprites.borrow_mut().insert(k.clone(), sp); }
        }
    }
    /// A string's sprite blended into the frame in its colour, within its rows and columns.
    unsafe fn blend_sprite(&self, t: &Text, key: &TextKey, (clip0, clip1): (i32, i32), cols: Option<(i32, i32)>) {
        let s = self.s;
        let mut sprites = self.sprites.borrow_mut();
        let Some(sp) = sprites.get_mut(key) else { return };
        sp.used = self.sprite_gen;
        let (cw, ch) = (self.canvas.w as i32, self.canvas.h as i32);
        let dst = std::slice::from_raw_parts_mut(self.canvas.bits, (cw * ch * 4) as usize);
        let (ax, ay) = ((t.r.0 * s).floor(), (t.r.1 * s).floor());
        let (lin, inv) = (&self.gamma.lin, &self.gamma.inv);
        let lc = [lin[(t.color & 255) as usize] as u32, lin[(t.color >> 8 & 255) as usize] as u32, lin[(t.color >> 16 & 255) as usize] as u32];
        let (gx, gy) = (ax as i32 + sp.x0, ay as i32 + sp.y0);
        let (cx0, cx1) = cols.unwrap_or((0, cw));
        for y in gy.max(0).max(clip0)..(gy + sp.h).min(ch).min(clip1) {
            let srow = ((y - gy) * sp.w * 3) as usize;
            let drow = (y * cw) as usize * 4;
            for x in gx.max(0).max(cx0)..(gx + sp.w).min(cw).min(cx1) {
                let si = srow + ((x - gx) * 3) as usize;
                let a = &sp.a[si..si + 3];
                if a[0] | a[1] | a[2] == 0 { continue; }
                let di = drow + x as usize * 4;
                for k in 0..3 {
                    let ak = a[k] as u32;
                    let v = (lin[dst[di + k] as usize] as u32 * (255 - ak) + lc[k] * ak + 127) / 255;
                    dst[di + k] = inv[v as usize];
                }
            }
        }
    }
}
