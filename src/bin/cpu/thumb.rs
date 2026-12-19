//! The taskbar's preview of the window: a card with the playing track (its art; title, artist and album; where it is),
//! and Aero Peek's full-size look at the window. Windows asks for them only while it shows them.
use crate::*;

/// The card's size in DIPs; Windows' largest preview is scaled to fit it.
const CW: f32 = 248.0;
const CH: f32 = 140.0;
const ART: f32 = 100.0;
const PAD: f32 = 14.0;
const AY: f32 = (CH - ART) / 2.0; // the art's top: centred

impl App {
    /// The card, as a bitmap no larger than mw×mh pixels, for DwmSetIconicThumbnail (the caller deletes it).
    pub(crate) unsafe fn thumb_card(&mut self, mw: u32, mh: u32) -> Option<HBITMAP> {
        let s = (mw as f32 / CW).min(mh as f32 / CH);
        if s <= 0.1 { return None; }
        let (pw, ph) = ((CW * s).round() as u32, (CH * s).round() as u32);
        let mut canvas = self.new_canvas(pw, ph, s)?;
        // its frame buffer and scale stand in for the window's while it draws (as the settings window's do)
        std::mem::swap(&mut self.canvas, &mut canvas);
        let (w0, h0, s0) = (self.w, self.h, self.s);
        let hits0 = std::mem::take(&mut self.hits);
        let (strip0, clip0, paging0) = (self.strip.take(), self.text_clip.take(), self.paging);
        self.paging = false;
        (self.w, self.h, self.s) = (CW, CH, s);
        if s != s0 { let _ = self.scratch.borrow().target.SetPixelsPerDip(s); }
        self.draw_card();
        if s != s0 { let _ = self.scratch.borrow().target.SetPixelsPerDip(s0); }
        let bmp = dib_copy(self.px(), pw, ph);
        std::mem::swap(&mut self.canvas, &mut canvas);
        (self.w, self.h, self.s) = (w0, h0, s0);
        self.hits = hits0;
        (self.strip, self.text_clip, self.paging) = (strip0, clip0, paging0);
        if let Ok(p) = std::env::var("RT_CARDSHOT") { let _ = std::fs::write(&p, dib_bytes(bmp, pw, ph)); println!("card {pw}x{ph}"); } // testing
        bmp
    }

    unsafe fn draw_card(&mut self) {
        let s = self.s;
        self.rect(0.0, 0.0, CW, CH, 0x181818);
        let cur = self.cur();
        let tr = self.lib.track(cur);
        let al = self.lib.album(tr.album);
        // the art: the track's own, else its album's (decoded once per track and size)
        let ap = (ART * s).round() as u32;
        if self.card_art.as_ref().map(|(t, p)| (*t, p.width())) != Some((cur, ap)) {
            let own = crate::scan::art(&self.lib.path(cur)).and_then(|b| decode_at(&self.wic, &b, ap, ap));
            let img = own.or_else(|| al.cover.and_then(|c| std::fs::read(self.lib.cover_path(c)).ok()).and_then(|b| decode_at(&self.wic, &b, ap, ap)));
            self.card_art = img.map(|p| (cur, p));
        }
        let (ax, ay) = ((PAD * s).round() as i32, (AY * s).round() as i32);
        match &self.card_art {
            Some((_, img)) => blit(self.px(), self.canvas.w as i32, self.canvas.h as i32, img, ax, ay, 0, self.canvas.h as i32),
            None => {
                self.rect(PAD, AY, PAD + ART, AY + ART, 0x262626);
                let mut pm = self.pm();
                draw_icon(&mut pm, &self.ic.disc, PAD + ART / 2.0 - 14.0, AY + ART / 2.0 - 14.0, 28.0, 0x555555, s);
            }
        }
        // title, artist, album; then where the track is
        let x = PAD + ART + 12.0;
        let r = CW - 12.0;
        let pos = self.now().min(tr.secs);
        let frac = if tr.secs > 0.0 { pos / tr.secs } else { 0.0 };
        self.text(Text { s: w16(&tr.title), font: F_BAR_TITLE, r: (x, AY + 2.0, r, AY + 22.0), color: T1, right: false, spacing: false });
        self.text(Text { s: w16(&tr.artist), font: F_SMALL, r: (x, AY + 22.0, r, AY + 40.0), color: T2, right: false, spacing: false });
        self.text(Text { s: w16(&al.title), font: F_SMALL, r: (x, AY + 40.0, r, AY + 58.0), color: T3, right: false, spacing: false });
        self.text(Text { s: w16(&fmt_time(pos)), font: F_TINY, r: (x, AY + ART - 14.0, r, AY + ART), color: T3, right: false, spacing: false });
        self.text(Text { s: w16(&fmt_time(tr.secs)), font: F_TINY, r: (x, AY + ART - 14.0, r, AY + ART), color: T3, right: true, spacing: false });
        let by = AY + ART - 22.0;
        self.rrect(x, by, r, by + 3.0, 1.5, 0x3a3a3a, 255);
        if frac > 0.0 { self.rrect(x, by, x + (r - x) * frac, by + 3.0, 1.5, if self.playing { 0xdcdcdc } else { 0x8a8a8a }, 255); }
        self.flush();
    }

    /// Aero Peek's look at the window (pointing at the preview): the last frame drawn.
    pub(crate) unsafe fn peek_bitmap(&self) -> Option<HBITMAP> { dib_copy(self.px(), self.canvas.w, self.canvas.h) }
}

/// A top-down 32-bit DIB with the pixels (opaque: the frame's alpha channel carries nothing).
unsafe fn dib_copy(px: &[u8], w: u32, h: u32) -> Option<HBITMAP> {
    let bi = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: w as i32, biHeight: -(h as i32), biPlanes: 1, biBitCount: 32, biCompression: BI_RGB.0, ..Default::default() }, ..Default::default() };
    let mut bits: *mut c_void = std::ptr::null_mut();
    let bmp = CreateDIBSection(HDC::default(), &bi, DIB_RGB_COLORS, &mut bits, HANDLE::default(), 0).ok()?;
    if bits.is_null() { let _ = DeleteObject(bmp); return None; }
    let dst = std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize);
    for (d, s) in dst.chunks_exact_mut(4).zip(px.chunks_exact(4)) { d[0] = s[0]; d[1] = s[1]; d[2] = s[2]; d[3] = 255; }
    Some(bmp)
}

/// Testing: the bitmap's pixels.
unsafe fn dib_bytes(bmp: Option<HBITMAP>, w: u32, h: u32) -> Vec<u8> {
    let Some(b) = bmp else { return Vec::new() };
    let mut ds = DIBSECTION::default();
    if GetObjectW(b, size_of::<DIBSECTION>() as i32, Some(&mut ds as *mut _ as *mut c_void)) == 0 || ds.dsBm.bmBits.is_null() { return Vec::new(); }
    std::slice::from_raw_parts(ds.dsBm.bmBits as *const u8, (w * h * 4) as usize).to_vec()
}
