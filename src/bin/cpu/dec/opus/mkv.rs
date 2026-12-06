//! A small Matroska / WebM (EBML) demuxer for one Opus audio track: the segment's Info (timestamp scale), Tracks
//! (the first audio track, its CodecPrivate = OpusHead, CodecDelay, SeekPreRoll), Cues, Tags and Attachments
//! (cover art), and the track's frames from SimpleBlocks and BlockGroups (with any lacing and DiscardPadding).
//! Clusters of unknown size (live recordings) are followed too.
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

const EBML: u32 = 0x1A45_DFA3;
const DOCTYPE: u32 = 0x4282;
const SEGMENT: u32 = 0x1853_8067;
const SEEKHEAD: u32 = 0x114D_9B74;
const SEEK: u32 = 0x4DBB;
const SEEKID: u32 = 0x53AB;
const SEEKPOS: u32 = 0x53AC;
const INFO: u32 = 0x1549_A966;
const TIMESCALE: u32 = 0x2A_D7B1;
const SEGTITLE: u32 = 0x7BA9;
const TRACKS: u32 = 0x1654_AE6B;
const TRACKENTRY: u32 = 0xAE;
const TRACKNUMBER: u32 = 0xD7;
const TRACKTYPE: u32 = 0x83;
const CODECID: u32 = 0x86;
const CODECPRIVATE: u32 = 0x63A2;
const CODECDELAY: u32 = 0x56AA;
const SEEKPREROLL: u32 = 0x56BB;
const CLUSTER: u32 = 0x1F43_B675;
const TIMECODE: u32 = 0xE7;
const SIMPLEBLOCK: u32 = 0xA3;
const BLOCKGROUP: u32 = 0xA0;
const BLOCK: u32 = 0xA1;
const DISCARDPADDING: u32 = 0x75A2;
const CUES: u32 = 0x1C53_BB6B;
const CUEPOINT: u32 = 0xBB;
const CUETIME: u32 = 0xB3;
const CUETRACKPOS: u32 = 0xB7;
const CUETRACK: u32 = 0xF7;
const CUECLUSTERPOS: u32 = 0xF1;
const TAGS: u32 = 0x1254_C367;
const TAG: u32 = 0x7373;
const TARGETS: u32 = 0x63C0;
const TARGETTYPEVALUE: u32 = 0x68CA;
const SIMPLETAG: u32 = 0x67C8;
const TAGNAME: u32 = 0x45A3;
const TAGSTRING: u32 = 0x4487;
const ATTACHMENTS: u32 = 0x1941_A469;
const ATTACHEDFILE: u32 = 0x61A7;
const FILEMIME: u32 = 0x4660;
const FILEDATA: u32 = 0x465C;
const FILENAME: u32 = 0x466E;
const CHAPTERS: u32 = 0x1043_A770;

/// Level-1 element ids: they end a cluster of unknown size.
fn top_level(id: u32) -> bool { matches!(id, CLUSTER | CUES | TAGS | ATTACHMENTS | CHAPTERS | SEEKHEAD | INFO | TRACKS | EBML | SEGMENT) }

const UNKNOWN: u64 = u64::MAX;

struct R { f: BufReader<File>, pos: u64, len: u64 }
impl R {
    fn seek(&mut self, at: u64) -> bool {
        if at == self.pos { return true; }
        let ok = if at > self.pos && at - self.pos < 1 << 14 { self.f.seek_relative((at - self.pos) as i64).is_ok() } else { self.f.seek(SeekFrom::Start(at)).is_ok() };
        self.pos = at;
        ok
    }
    fn byte(&mut self) -> Option<u8> {
        let mut b = [0u8];
        self.f.read_exact(&mut b).ok()?;
        self.pos += 1;
        Some(b[0])
    }
    fn bytes(&mut self, n: u64) -> Option<Vec<u8>> {
        if n > self.len.saturating_sub(self.pos) || n > 1 << 28 { return None; }
        let mut v = vec![0u8; n as usize];
        self.f.read_exact(&mut v).ok()?;
        self.pos += n;
        Some(v)
    }
    fn id(&mut self) -> Option<u32> {
        let b = self.byte()?;
        let n = b.leading_zeros() + 1;
        if n > 4 { return None; }
        let mut v = b as u32;
        for _ in 1..n { v = (v << 8) | self.byte()? as u32; }
        Some(v)
    }
    fn size(&mut self) -> Option<u64> {
        let b = self.byte()?;
        let n = b.leading_zeros() + 1;
        if n > 8 { return None; }
        let mut v = (b as u64) & (0xFF >> n);
        let mut all = v == (0xFF >> n) as u64;
        for _ in 1..n { let c = self.byte()?; all &= c == 0xFF; v = (v << 8) | c as u64; }
        Some(if all { UNKNOWN } else { v })
    }
    /// An element header: its id, its data's start, and its end (UNKNOWN for unknown sizes).
    fn header(&mut self) -> Option<(u32, u64, u64)> {
        let id = self.id()?;
        let size = self.size()?;
        let start = self.pos;
        Some((id, start, if size == UNKNOWN { UNKNOWN } else { start.checked_add(size)? }))
    }
    fn uint(&mut self, end: u64) -> Option<u64> {
        let n = end.checked_sub(self.pos)?;
        if n > 8 { return None; }
        let b = self.bytes(n)?;
        Some(b.iter().fold(0u64, |v, &x| (v << 8) | x as u64))
    }
    fn sint(&mut self, end: u64) -> Option<i64> {
        let n = end.checked_sub(self.pos)?;
        if n == 0 || n > 8 { return Some(0); }
        let b = self.bytes(n)?;
        let v = b.iter().fold(0u64, |v, &x| (v << 8) | x as u64);
        let sh = 64 - 8 * n as u32;
        Some(((v << sh) as i64) >> sh)
    }
    fn string(&mut self, end: u64) -> Option<String> {
        let b = self.bytes(end.checked_sub(self.pos)?)?;
        let z = b.iter().position(|&c| c == 0).unwrap_or(b.len());
        Some(String::from_utf8_lossy(&b[..z]).into_owned())
    }
}

/// What the file's header elements say.
#[derive(Default)]
pub struct Meta {
    pub track: u64,
    pub head: Vec<u8>,
    pub codec_delay_ns: u64,
    pub seek_preroll_ns: u64,
    pub scale: u64,
    /// (time in scale units, cluster offset)
    pub cues: Vec<(u64, u64)>,
    pub first_cluster: u64,
    pub seg_start: u64,
    pub seg_end: u64,
    pub tags: Vec<(String, String)>,
    pub art: Option<Vec<u8>>,
    /// The segment's Title (Info).
    pub title: String,
}

/// One frame of the track: its bytes, its timestamp in ns, the samples DiscardPadding drops from its end.
pub struct Frame { pub data: Vec<u8>, pub ns: i64, pub discard: u64 }

pub struct Mkv { r: R, pub meta: Meta, /// where the next element to read starts, and the current cluster's end and time
    at: u64, cluster_end: u64, cluster_ts: i64, in_cluster: bool, queue: std::collections::VecDeque<Frame> }

fn is_opus_track_first_audio(r: &mut R, end: u64) -> Option<(u64, bool, Vec<u8>, u64, u64)> {
    // one TrackEntry: (number, is_audio, private, delay, preroll) with the codec check folded into is_audio
    let (mut num, mut ty, mut codec, mut private, mut delay, mut pre) = (0u64, 0u64, String::new(), Vec::new(), 0u64, 0u64);
    while r.pos < end {
        let (id, s, e) = r.header()?;
        if e == UNKNOWN || e > end { return None; }
        match id {
            TRACKNUMBER => num = r.uint(e)?,
            TRACKTYPE => ty = r.uint(e)?,
            CODECID => codec = r.string(e)?,
            CODECPRIVATE => private = r.bytes(e - s)?,
            CODECDELAY => delay = r.uint(e)?,
            SEEKPREROLL => pre = r.uint(e)?,
            _ => {}
        }
        r.seek(e);
    }
    if ty != 2 { return Some((0, false, Vec::new(), 0, 0)); }
    Some((num, codec == "A_OPUS", private, delay, pre))
}

impl Mkv {
    pub fn open(path: &Path, want_tags: bool) -> Result<Mkv, String> {
        let f = File::open(path).map_err(|e| e.to_string())?;
        let len = f.metadata().map_err(|e| e.to_string())?.len();
        let mut r = R { f: BufReader::with_capacity(1 << 16, f), pos: 0, len };
        let (id, _, e) = r.header().ok_or("not a Matroska file")?;
        if id != EBML || e == UNKNOWN { return Err("not a Matroska file".into()); }
        let mut doctype = String::new();
        while r.pos < e { let (id, _, ce) = r.header().ok_or("bad EBML header")?; if ce == UNKNOWN { break; } if id == DOCTYPE { doctype = r.string(ce).unwrap_or_default(); } r.seek(ce); }
        if doctype != "matroska" && doctype != "webm" { return Err("not a Matroska file".into()); }
        r.seek(e);
        let (id, seg_start, seg_end) = r.header().ok_or("no Matroska segment")?;
        if id != SEGMENT { return Err("no Matroska segment".into()); }
        let seg_end = seg_end.min(len);
        let mut m = Meta { scale: 1_000_000, seg_start, seg_end, ..Default::default() };
        let mut found_audio = false;
        let mut later: Vec<(u32, u64)> = Vec::new(); // from the SeekHead
        let mut done: Vec<u32> = Vec::new();
        let mut at = seg_start;
        // the level-1 elements up to the first cluster
        while at < seg_end {
            if !r.seek(at) { break; }
            let Some((id, s, e)) = r.header() else { break };
            match id {
                CLUSTER => { m.first_cluster = at; break; }
                SEEKHEAD if e != UNKNOWN => {
                    while r.pos < e {
                        let Some((id2, _, e2)) = r.header() else { break };
                        if e2 == UNKNOWN || e2 > e { break; }
                        if id2 == SEEK {
                            let (mut sid, mut spos) = (0u32, 0u64);
                            while r.pos < e2 {
                                let Some((id3, s3, e3)) = r.header() else { break };
                                if e3 == UNKNOWN || e3 > e2 { break; }
                                if id3 == SEEKID { sid = r.uint(e3).unwrap_or(0) as u32; } else if id3 == SEEKPOS { spos = r.uint(e3).unwrap_or(0); }
                                let _ = s3;
                                r.seek(e3);
                            }
                            later.push((sid, seg_start + spos));
                        }
                        r.seek(e2);
                    }
                }
                INFO if e != UNKNOWN => {
                    while r.pos < e {
                        let Some((id2, _, e2)) = r.header() else { break };
                        if e2 == UNKNOWN || e2 > e { break; }
                        if id2 == TIMESCALE { m.scale = r.uint(e2).unwrap_or(1_000_000).max(1); }
                        // the segment's title: the track's, after any TITLE tag
                        if id2 == SEGTITLE && want_tags { m.title = r.string(e2).unwrap_or_default(); }
                        r.seek(e2);
                    }
                }
                TRACKS if e != UNKNOWN => {
                    while r.pos < e && !found_audio {
                        let Some((id2, _, e2)) = r.header() else { break };
                        if e2 == UNKNOWN || e2 > e { break; }
                        if id2 == TRACKENTRY {
                            // the first audio track decides (num 0: not an audio track)
                            if let Some((num, opus, private, delay, pre)) = is_opus_track_first_audio(&mut r, e2) {
                                if num != 0 {
                                    if !opus { return Err("the first audio track is not Opus".into()); }
                                    m.track = num; m.head = private; m.codec_delay_ns = delay; m.seek_preroll_ns = pre; found_audio = true;
                                }
                            }
                        }
                        r.seek(e2);
                    }
                    if !found_audio { return Err("no Opus audio track".into()); }
                }
                CUES | TAGS | ATTACHMENTS => { if read_l1(&mut r, id, e, &mut m, want_tags) { done.push(id); } }
                _ => {}
            }
            let _ = s;
            if e == UNKNOWN { break; }
            at = e;
        }
        if !found_audio || m.track == 0 { return Err("no Opus audio track".into()); }
        // Cues / Tags / Attachments after the clusters
        for (id, pos) in later {
            if !matches!(id, CUES | TAGS | ATTACHMENTS) || done.contains(&id) || (!want_tags && id != CUES) { continue; }
            if pos >= seg_end || !r.seek(pos) { continue; }
            if let Some((id2, _, e)) = r.header() { if id2 == id && read_l1(&mut r, id, e, &mut m, want_tags) { done.push(id); } }
        }
        let first = m.first_cluster;
        Ok(Mkv { r, meta: m, at: first, cluster_end: 0, cluster_ts: 0, in_cluster: false, queue: Default::default() })
    }

    /// Continues from the cluster at `at` (0: the first cluster).
    pub fn restart(&mut self, at: u64) {
        self.at = if at == 0 { self.meta.first_cluster } else { at };
        self.in_cluster = false;
        self.queue.clear();
    }

    /// The next frame of the track; None at the end.
    pub fn next(&mut self) -> Option<Frame> {
        loop {
            if let Some(f) = self.queue.pop_front() { return Some(f); }
            if self.at == 0 || self.at >= self.meta.seg_end { return None; }
            if !self.r.seek(self.at) { return None; }
            if self.in_cluster && self.at >= self.cluster_end { self.in_cluster = false; }
            let (id, s, e) = self.r.header()?;
            if !self.in_cluster || top_level(id) {
                // level 1
                self.in_cluster = false;
                if id == CLUSTER { self.in_cluster = true; self.cluster_end = e; self.cluster_ts = 0; self.at = s; continue; }
                if e == UNKNOWN { return None; }
                self.at = e;
                continue;
            }
            if e == UNKNOWN { return None; }
            match id {
                TIMECODE => self.cluster_ts = self.r.uint(e).unwrap_or(0) as i64,
                SIMPLEBLOCK => { let b = self.r.bytes(e - s); if let Some(b) = b { self.block(&b, 0); } }
                BLOCKGROUP => {
                    let (mut blk, mut disc) = (None, 0i64);
                    while self.r.pos < e {
                        let Some((id2, s2, e2)) = self.r.header() else { break };
                        if e2 == UNKNOWN || e2 > e { break; }
                        match id2 { BLOCK => blk = self.r.bytes(e2 - s2), DISCARDPADDING => disc = self.r.sint(e2).unwrap_or(0), _ => {} }
                        self.r.seek(e2);
                    }
                    if let Some(b) = blk { self.block(&b, disc.max(0) as u64); }
                }
                _ => {}
            }
            self.at = e;
        }
    }

    fn block(&mut self, b: &[u8], discard_ns: u64) {
        // track number (vint), relative timestamp (i16), flags, then the laced frames
        let Some(&b0) = b.first() else { return };
        let n = b0.leading_zeros() as usize + 1;
        if n > 8 || b.len() < n + 3 { return; }
        let mut tr = (b0 as u64) & (0xFF >> n);
        for &c in &b[1..n] { tr = (tr << 8) | c as u64; }
        if tr != self.meta.track { return; }
        let rel = i16::from_be_bytes([b[n], b[n + 1]]) as i64;
        let flags = b[n + 2];
        let mut p = n + 3;
        let ns = (self.cluster_ts + rel).saturating_mul(self.meta.scale as i64);
        let discard = ((discard_ns as u128 * 48000 + 500_000_000) / 1_000_000_000) as u64;
        let mut sizes: Vec<usize> = Vec::new();
        match (flags >> 1) & 3 {
            0 => { self.queue.push_back(Frame { data: b[p..].to_vec(), ns, discard }); return; }
            lacing => {
                let Some(&cnt) = b.get(p) else { return };
                p += 1;
                let count = cnt as usize + 1;
                match lacing {
                    1 => for _ in 0..count - 1 {
                        let mut s = 0usize;
                        loop { let Some(&v) = b.get(p) else { return }; p += 1; s += v as usize; if v != 255 { break; } }
                        sizes.push(s);
                    },
                    3 => {
                        let mut prev = 0i64;
                        for i in 0..count - 1 {
                            let Some(&c0) = b.get(p) else { return };
                            let l = c0.leading_zeros() as usize + 1;
                            if l > 8 || p + l > b.len() { return; }
                            let mut v = (c0 as u64) & (0xFF >> l);
                            for &c in &b[p + 1..p + l] { v = (v << 8) | c as u64; }
                            p += l;
                            let s = if i == 0 { v as i64 } else { prev + v as i64 - ((1i64 << (7 * l - 1)) - 1) };
                            if s < 0 { return; }
                            sizes.push(s as usize);
                            prev = s;
                        }
                    }
                    _ => {
                        let rest = b.len().saturating_sub(p);
                        if rest % count != 0 { return; }
                        for _ in 0..count - 1 { sizes.push(rest / count); }
                    }
                }
                let used: usize = sizes.iter().sum();
                if p + used > b.len() { return; }
                sizes.push(b.len() - p - used);
                for (i, &s) in sizes.iter().enumerate() {
                    // only the last frame of a laced block gets the discard
                    self.queue.push_back(Frame { data: b[p..p + s].to_vec(), ns, discard: if i + 1 == sizes.len() { discard } else { 0 } });
                    p += s;
                }
            }
        }
    }

    /// The offsets of all clusters with their times (from the cluster headers, skipping their contents where the
    /// size is known), from `from` on.
    pub fn clusters(&mut self, from: u64) -> Vec<(u64, i64)> {
        let mut v = Vec::new();
        let mut at = from;
        while at != 0 && at < self.meta.seg_end {
            if !self.r.seek(at) { break; }
            let Some((id, s, e)) = self.r.header() else { break };
            if id == CLUSTER {
                let mut ts = 0i64;
                if let Some((id2, _, e2)) = self.r.header() { if id2 == TIMECODE && e2 != UNKNOWN { ts = self.r.uint(e2).unwrap_or(0) as i64; } }
                v.push((at, ts));
                if e == UNKNOWN {
                    // walk its children to its end
                    let mut c = s;
                    loop {
                        if !self.r.seek(c) { return v; }
                        let Some((id2, _, e2)) = self.r.header() else { return v };
                        if top_level(id2) || e2 == UNKNOWN { break; }
                        c = e2;
                    }
                    at = c;
                    continue;
                }
            } else if e == UNKNOWN { break; }
            at = e;
        }
        v
    }
}

/// Reads a level-1 Cues / Tags / Attachments element whose data the reader is at. True when it was read.
fn read_l1(r: &mut R, id: u32, e: u64, m: &mut Meta, want_tags: bool) -> bool {
    if e == UNKNOWN { return false; }
    match id {
        CUES => {
            while r.pos < e {
                let Some((id2, _, e2)) = r.header() else { break };
                if e2 == UNKNOWN || e2 > e { break; }
                if id2 == CUEPOINT {
                    let (mut t, mut pos) = (0u64, None);
                    while r.pos < e2 {
                        let Some((id3, _, e3)) = r.header() else { break };
                        if e3 == UNKNOWN || e3 > e2 { break; }
                        if id3 == CUETIME { t = r.uint(e3).unwrap_or(0); }
                        if id3 == CUETRACKPOS {
                            let (mut tr, mut cp) = (0u64, None);
                            while r.pos < e3 {
                                let Some((id4, _, e4)) = r.header() else { break };
                                if e4 == UNKNOWN || e4 > e3 { break; }
                                if id4 == CUETRACK { tr = r.uint(e4).unwrap_or(0); } else if id4 == CUECLUSTERPOS { cp = r.uint(e4); }
                                r.seek(e4);
                            }
                            if tr == m.track || pos.is_none() { if let Some(cp) = cp { pos = Some(cp); } }
                        }
                        r.seek(e3);
                    }
                    if let Some(p) = pos { m.cues.push((t, m.seg_start + p)); }
                }
                r.seek(e2);
            }
            m.cues.sort();
            true
        }
        TAGS if want_tags => {
            while r.pos < e {
                let Some((id2, _, e2)) = r.header() else { break };
                if e2 == UNKNOWN || e2 > e { break; }
                if id2 == TAG {
                    let mut level = 50u64;
                    let mut explicit = false;
                    let mut items = Vec::new();
                    while r.pos < e2 {
                        let Some((id3, _, e3)) = r.header() else { break };
                        if e3 == UNKNOWN || e3 > e2 { break; }
                        if id3 == TARGETS {
                            while r.pos < e3 {
                                let Some((id4, _, e4)) = r.header() else { break };
                                if e4 == UNKNOWN || e4 > e3 { break; }
                                if id4 == TARGETTYPEVALUE { level = r.uint(e4).unwrap_or(50); explicit = true; }
                                r.seek(e4);
                            }
                        } else if id3 == SIMPLETAG {
                            let (mut name, mut val) = (String::new(), String::new());
                            while r.pos < e3 {
                                let Some((id4, _, e4)) = r.header() else { break };
                                if e4 == UNKNOWN || e4 > e3 { break; }
                                if id4 == TAGNAME { name = r.string(e4).unwrap_or_default(); } else if id4 == TAGSTRING { val = r.string(e4).unwrap_or_default(); }
                                r.seek(e4);
                            }
                            items.push((name, val));
                        }
                        r.seek(e3);
                    }
                    for (n, v) in items {
                        // an album-level TITLE (explicitly targeted) is the album's name
                        let n = if explicit && level >= 50 && n.eq_ignore_ascii_case("TITLE") { "ALBUM".to_string() } else { n };
                        m.tags.push((n, v));
                    }
                }
                r.seek(e2);
            }
            true
        }
        ATTACHMENTS if want_tags => {
            while r.pos < e {
                let Some((id2, _, e2)) = r.header() else { break };
                if e2 == UNKNOWN || e2 > e { break; }
                if id2 == ATTACHEDFILE && m.art.is_none() {
                    let (mut mime, mut name, mut data) = (String::new(), String::new(), None);
                    while r.pos < e2 {
                        let Some((id3, s3, e3)) = r.header() else { break };
                        if e3 == UNKNOWN || e3 > e2 { break; }
                        match id3 { FILEMIME => mime = r.string(e3).unwrap_or_default(), FILENAME => name = r.string(e3).unwrap_or_default(), FILEDATA => data = r.bytes(e3 - s3), _ => {} }
                        r.seek(e3);
                    }
                    let n = name.to_ascii_lowercase();
                    if mime.starts_with("image/") || n.ends_with(".jpg") || n.ends_with(".jpeg") || n.ends_with(".png") { m.art = data; }
                }
                r.seek(e2);
            }
            true
        }
        _ => false,
    }
}

/// Whether the file is Matroska / WebM whose first audio track is Opus.
pub fn sniff(path: &Path) -> bool { Mkv::open(path, false).is_ok() }
