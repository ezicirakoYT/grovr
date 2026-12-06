//! Ogg (RFC 3533) for Ogg Opus (RFC 7845): pages (CRC-checked, resynchronising after damage), the packets of
//! the first logical stream, its headers, the granule positions for exact length, and bisection seeking.
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

fn crc_table() -> &'static [u32; 256] {
    static T: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, e) in t.iter_mut().enumerate() {
            let mut r = (i as u32) << 24;
            for _ in 0..8 { r = if r & 0x8000_0000 != 0 { (r << 1) ^ 0x04C1_1DB7 } else { r << 1 }; }
            *e = r;
        }
        t
    })
}
fn crc(c: u32, b: &[u8]) -> u32 {
    let t = crc_table();
    b.iter().fold(c, |c, &x| (c << 8) ^ t[((c >> 24) as u8 ^ x) as usize])
}

/// A page: where it is, its header fields, lacing and body.
pub struct Page { pub off: u64, pub next: u64, pub flags: u8, pub granule: i64, pub serial: u32, pub lacing: Vec<u8>, pub body: Vec<u8> }

/// Reads pages from a file with a read-ahead buffer.
pub struct Pages { f: File, pub len: u64, buf: Vec<u8>, buf_at: u64 }

impl Pages {
    pub fn open(path: &Path) -> Result<Pages, String> {
        let f = File::open(path).map_err(|e| e.to_string())?;
        let len = f.metadata().map_err(|e| e.to_string())?.len();
        Ok(Pages { f, len, buf: Vec::new(), buf_at: 0 })
    }
    /// `n` bytes at `off` (fewer at the end of the file), through the buffer.
    fn bytes(&mut self, off: u64, n: usize) -> &[u8] {
        let end = off.saturating_add(n as u64).min(self.len);
        if off < self.buf_at || end > self.buf_at + self.buf.len() as u64 {
            let want = ((end - off.min(end)) as usize).max(1 << 16);
            let take = (self.len.saturating_sub(off) as usize).min(want);
            self.buf.resize(take, 0);
            let ok = self.f.seek(SeekFrom::Start(off)).is_ok() && self.f.read_exact(&mut self.buf).is_ok();
            if !ok { self.buf.clear(); }
            self.buf_at = off;
        }
        let s = (off - self.buf_at) as usize;
        let e = ((end - self.buf_at) as usize).min(self.buf.len());
        if s >= e { &[] } else { &self.buf[s..e] }
    }
    /// The valid page starting exactly at `off`.
    pub fn page_at(&mut self, off: u64) -> Option<Page> {
        let h = self.bytes(off, 27);
        if h.len() < 27 || &h[0..4] != b"OggS" || h[4] != 0 { return None; }
        let flags = h[5];
        let granule = i64::from_le_bytes(h[6..14].try_into().unwrap());
        let serial = u32::from_le_bytes(h[14..18].try_into().unwrap());
        let want_crc = u32::from_le_bytes(h[22..26].try_into().unwrap());
        let nseg = h[26] as usize;
        let lacing = self.bytes(off + 27, nseg).to_vec();
        if lacing.len() < nseg { return None; }
        let body_len: usize = lacing.iter().map(|&l| l as usize).sum();
        let hdr = 27 + nseg;
        let all = self.bytes(off, hdr + body_len);
        if all.len() < hdr + body_len { return None; }
        let mut c = crc(0, &all[..22]);
        c = crc(c, &[0, 0, 0, 0]);
        c = crc(c, &all[26..]);
        if c != want_crc { return None; }
        let body = all[hdr..].to_vec();
        Some(Page { off, next: off + (hdr + body_len) as u64, flags, granule, serial, lacing, body })
    }
    /// The first valid page at or after `off`, looking no further than `limit` bytes.
    pub fn page_from(&mut self, off: u64, limit: u64) -> Option<Page> {
        let mut at = off;
        let stop = off.saturating_add(limit).min(self.len);
        while at + 27 <= self.len && at < stop {
            let chunk = self.bytes(at, 1 << 16).to_vec();
            if chunk.len() < 4 { return None; }
            let mut i = 0usize;
            while i + 4 <= chunk.len() {
                if &chunk[i..i + 4] == b"OggS" {
                    if let Some(p) = self.page_at(at + i as u64) { return Some(p); }
                }
                i += 1;
            }
            at += (chunk.len() - 3) as u64;
        }
        None
    }
}

/// Packets of one logical stream, in order, from a starting page.
pub struct Packets {
    pub pages: Pages,
    pub serial: u32,
    next_page: u64,
    partial: Vec<u8>,
    /// Drop data until the first packet boundary (after seeking into the middle of a packet).
    sync: bool,
    ready: std::collections::VecDeque<Vec<u8>>,
    pub eos: bool,
    /// Skip the packets that complete on the first page read (seeking: they end at that page's granule).
    skip_first: bool,
    /// The granule of the last page of the stream read.
    pub granule: i64,
}

impl Packets {
    pub fn new(pages: Pages, serial: u32, at: u64, skip_first: bool) -> Packets {
        Packets { pages, serial, next_page: at, partial: Vec::new(), sync: false, ready: Default::default(), eos: false, skip_first, granule: -1 }
    }
    /// Restarts at page offset `at` (see `skip_first`).
    pub fn restart(&mut self, at: u64, skip_first: bool) {
        self.next_page = at;
        self.partial.clear();
        self.ready.clear();
        self.sync = false;
        self.eos = false;
        self.skip_first = skip_first;
    }
    /// Whether the packets of the last page read have all been handed out (so `granule` is where they end).
    pub fn drained(&self) -> bool { self.ready.is_empty() }
    /// The next whole packet; None at the end of the stream.
    pub fn next(&mut self) -> Option<Vec<u8>> {
        loop {
            if let Some(p) = self.ready.pop_front() { return Some(p); }
            if self.eos { return None; }
            let page = match self.pages.page_at(self.next_page) {
                Some(p) => p,
                None => {
                    // damage: find the next good page, and resynchronise the packets
                    let p = self.pages.page_from(self.next_page + 1, u64::MAX)?;
                    self.partial.clear();
                    self.sync = true;
                    p
                }
            };
            self.next_page = page.next;
            if page.serial != self.serial { continue; }
            if page.flags & 1 == 0 { if !self.partial.is_empty() { self.partial.clear(); } self.sync = false; }
            else if self.partial.is_empty() { self.sync = true; }
            self.granule = page.granule;
            let skip = std::mem::replace(&mut self.skip_first, false);
            let mut at = 0usize;
            for &l in &page.lacing {
                let l = l as usize;
                if !self.sync { self.partial.extend_from_slice(&page.body[at..at + l]); }
                if self.partial.len() > 64 << 20 { self.partial.clear(); self.sync = true; }
                at += l;
                if l < 255 {
                    let p = std::mem::take(&mut self.partial);
                    if !self.sync && !skip { self.ready.push_back(p); }
                    self.sync = false;
                }
            }
            if page.flags & 4 != 0 { self.eos = true; }
        }
    }
}

/// Where a stream's headers are: its serial, the OpusHead and OpusTags packets, and where audio pages start.
pub struct Headers { pub serial: u32, pub head: Vec<u8>, pub tags: Vec<u8>, pub data_at: u64 }

/// The first logical stream's two header packets (the second only if `want_tags`; otherwise skipped over).
pub fn headers(pages: &mut Pages) -> Result<Headers, String> {
    let first = pages.page_at(0).ok_or("not an Ogg file")?;
    if first.flags & 2 == 0 { return Err("not an Ogg file (no stream start)".into()); }
    let serial = first.serial;
    let mut pk = Packets::new(Pages { f: pages.f.try_clone().map_err(|e| e.to_string())?, len: pages.len, buf: Vec::new(), buf_at: 0 }, serial, 0, false);
    let head = pk.next().ok_or("no OpusHead")?;
    if head.len() < 19 || &head[0..8] != b"OpusHead" { return Err("not an Ogg Opus file".into()); }
    let tags = pk.next().unwrap_or_default();
    // audio starts on the page after the one the tags end on
    let data_at = pk.next_page;
    Ok(Headers { serial, head, tags, data_at })
}

/// The last granule position of stream `serial` (searching back from the end).
pub fn last_granule(pages: &mut Pages, serial: u32, from: u64) -> Option<i64> {
    let mut end = pages.len;
    let mut step = 1u64 << 16;
    while end > from {
        let start = end.saturating_sub(step).max(from);
        let mut at = start;
        let mut best = None;
        while let Some(p) = pages.page_from(at, end.saturating_sub(at)) {
            if p.off >= end { break; }
            if p.serial == serial && p.granule != -1 { best = Some(p.granule); }
            at = p.next;
        }
        if best.is_some() { return best; }
        end = start;
        step = (step * 2).min(1 << 24);
    }
    None
}

/// The offset and granule of the last page of `serial` whose granule is ≤ `target` (pages from `from` on),
/// found by bisection; None when no page qualifies.
pub fn seek_page(pages: &mut Pages, serial: u32, from: u64, target: i64) -> Option<(u64, i64)> {
    let mut lo = from;
    let mut hi = pages.len;
    let mut best: Option<(u64, i64)> = None;
    // the first page with a granule at or after `off` (and before `hi`)
    let probe = |pages: &mut Pages, off: u64, hi: u64| -> Option<(u64, i64)> {
        let mut at = off;
        while let Some(p) = pages.page_from(at, hi.saturating_sub(at).max(1)) {
            if p.off >= hi { return None; }
            if p.serial == serial && p.granule != -1 { return Some((p.off, p.granule)); }
            at = p.next;
        }
        None
    };
    while hi - lo > 1 << 17 {
        let mid = lo + (hi - lo) / 2;
        match probe(pages, mid, hi) {
            Some((off, g)) if g <= target => { lo = off; best = Some((off, g)); }
            _ => hi = mid,
        }
    }
    // linear over what's left
    let mut at = lo;
    while let Some(p) = pages.page_from(at, pages.len.saturating_sub(at)) {
        if p.serial == serial && p.granule != -1 {
            if p.granule > target { break; }
            best = Some((p.off, p.granule));
        }
        at = p.next;
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn crc_of_known_page() {
        // "OggS" header bytes with a zero CRC field are checked against the table's poly via a self-consistency test
        let a = crc(0, b"123456789");
        assert_eq!(a, 0x89A1_897F); // CRC-32/MPEG-2 without the final xor and init 0 (Ogg's)
    }
}
