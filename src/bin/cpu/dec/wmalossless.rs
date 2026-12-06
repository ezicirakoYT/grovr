//! Windows Media Audio Lossless (.wma, codec id 0x0163) in the ASF container: Grovr's own demuxer and decoder.
//!
//! The file has two independent halves:
//!   * the ASF demuxer (header objects, tags and art, data packets and their payloads, media-object reassembly,
//!     the indexes), which knows nothing about the codec, so the lossy WMA decoders can reuse it as it is;
//!   * the WMA Lossless decoder: the bit reservoir that joins frames across packets, the tile/subframe layout,
//!     the residual coding, and the inverse filters (CDLMS cascades, the multichannel MCLMS, inter-channel
//!     decorrelation, the AC filter). It follows the behaviour of FFmpeg's reverse-engineered decoder exactly, so
//!     the output is the same to the bit.
//!
//! Seeking: the Simple Index (or the Index object, or a bisection over the packets' timestamps) finds the last packet
//! with a seekable frame at or before the wanted time; decoding starts there from a fresh state and runs to the first
//! frame that stands on its own (only raw-PCM tiles before its first seekable tile, where every filter restarts). Its
//! place in the stream follows from its packet's timestamp; the frames before the wanted one are dropped.
//!
//! The length is exact: the frames after the last such packet are counted by parsing them (no filtering).
use super::{tags, Info, Stream};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

pub const EXTS: &[&str] = &["wma"];

// =====================================================================================================================
// ASF demuxer
// =====================================================================================================================

type Guid = [u8; 16];

/// A GUID in its on-disk (little-endian first three fields) layout.
const fn guid(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> Guid {
    let a = d1.to_le_bytes();
    let b = d2.to_le_bytes();
    let c = d3.to_le_bytes();
    [a[0], a[1], a[2], a[3], b[0], b[1], c[0], c[1], d4[0], d4[1], d4[2], d4[3], d4[4], d4[5], d4[6], d4[7]]
}
const G_HEADER: Guid = guid(0x75B2_2630, 0x668E, 0x11CF, [0xA6, 0xD9, 0x00, 0xAA, 0x00, 0x62, 0xCE, 0x6C]);
const G_DATA: Guid = guid(0x75B2_2636, 0x668E, 0x11CF, [0xA6, 0xD9, 0x00, 0xAA, 0x00, 0x62, 0xCE, 0x6C]);
const G_FILE_PROPS: Guid = guid(0x8CAB_DCA1, 0xA947, 0x11CF, [0x8E, 0xE4, 0x00, 0xC0, 0x0C, 0x20, 0x53, 0x65]);
const G_STREAM_PROPS: Guid = guid(0xB7DC_0791, 0xA9B7, 0x11CF, [0x8E, 0xE6, 0x00, 0xC0, 0x0C, 0x20, 0x53, 0x65]);
const G_AUDIO_MEDIA: Guid = guid(0xF869_9E40, 0x5B4D, 0x11CF, [0xA8, 0xFD, 0x00, 0x80, 0x5F, 0x5C, 0x44, 0x2B]);
const G_AUDIO_SPREAD: Guid = guid(0xBFC3_CD50, 0x618F, 0x11CF, [0x8B, 0xB2, 0x00, 0xAA, 0x00, 0xB4, 0xE2, 0x20]);
const G_CONTENT_DESC: Guid = guid(0x75B2_2633, 0x668E, 0x11CF, [0xA6, 0xD9, 0x00, 0xAA, 0x00, 0x62, 0xCE, 0x6C]);
const G_EXT_CONTENT_DESC: Guid = guid(0xD2D0_A440, 0xE307, 0x11D2, [0x97, 0xF0, 0x00, 0xA0, 0xC9, 0x5E, 0xA8, 0x50]);
const G_HEADER_EXT: Guid = guid(0x5FBF_03B5, 0xA92E, 0x11CF, [0x8E, 0xE3, 0x00, 0xC0, 0x0C, 0x20, 0x53, 0x65]);
const G_METADATA: Guid = guid(0xC5F8_CBEA, 0x5BAF, 0x4877, [0x84, 0x67, 0xAA, 0x8C, 0x44, 0xFA, 0x4C, 0xCA]);
const G_METADATA_LIB: Guid = guid(0x4423_1C94, 0x9498, 0x49D1, [0xA1, 0x41, 0x1D, 0x13, 0x4E, 0x45, 0x70, 0x54]);
const G_EXT_STREAM_PROPS: Guid = guid(0x14E6_A5CB, 0xC672, 0x4332, [0x83, 0x99, 0xA9, 0x69, 0x52, 0x06, 0x5B, 0x5A]);
const G_CONTENT_ENCRYPTION: Guid = guid(0x2211_B3FB, 0xBD23, 0x11D2, [0xB4, 0xB7, 0x00, 0xA0, 0xC9, 0x55, 0xFC, 0x6E]);
const G_EXT_CONTENT_ENCRYPTION: Guid = guid(0x298A_E614, 0x2622, 0x4C17, [0xB9, 0x35, 0xDA, 0xE0, 0x7E, 0xE9, 0x28, 0x9C]);
const G_SIMPLE_INDEX: Guid = guid(0x3300_0890, 0xE5B1, 0x11CF, [0x89, 0xF4, 0x00, 0xA0, 0xC9, 0x03, 0x49, 0xCB]);
const G_INDEX: Guid = guid(0xD6E2_29D3, 0x35DA, 0x11D1, [0x90, 0x34, 0x00, 0xA0, 0xC9, 0x03, 0x49, 0xBE]);

/// WAVEFORMATEX format tags of the WMA family.
pub const TAG_WMA_LOSSLESS: u16 = 0x0163;
pub const TAG_WMA_PRO: u16 = 0x0162;
pub const TAG_WMA_V2: u16 = 0x0161;
pub const TAG_WMA_V1: u16 = 0x0160;
pub const TAG_WMA_VOICE: u16 = 0x000A;

/// A little-endian reader over a byte slice; every read is checked (None past the end).
struct Cur<'a> {
    b: &'a [u8],
    p: usize,
}
impl<'a> Cur<'a> {
    fn new(b: &'a [u8]) -> Self { Cur { b, p: 0 } }
    fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.b.get(self.p..self.p.checked_add(n)?)?;
        self.p += n;
        Some(s)
    }
    fn skip(&mut self, n: usize) -> Option<()> { self.bytes(n).map(|_| ()) }
    fn u8(&mut self) -> Option<u8> { self.bytes(1).map(|s| s[0]) }
    fn u16(&mut self) -> Option<u16> { self.bytes(2).map(|s| u16::from_le_bytes([s[0], s[1]])) }
    fn u32(&mut self) -> Option<u32> { self.bytes(4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]])) }
    fn u64(&mut self) -> Option<u64> {
        self.bytes(8).map(|s| u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]))
    }
    fn guid(&mut self) -> Option<Guid> { self.bytes(16).map(|s| { let mut g = [0u8; 16]; g.copy_from_slice(s); g }) }
    /// A field whose width is given by a 2-bit ASF length type (0, 1, 2 or 4 bytes); `default` when absent.
    fn var(&mut self, t: u8, default: u32) -> Option<u32> {
        match t & 3 {
            0 => Some(default),
            1 => self.u8().map(u32::from),
            2 => self.u16().map(u32::from),
            _ => self.u32(),
        }
    }
    fn left(&self) -> usize { self.b.len().saturating_sub(self.p) }
}

/// UTF-16LE bytes to a string, up to the first NUL.
fn utf16(b: &[u8]) -> String {
    let u: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&c| c != 0).collect();
    String::from_utf16_lossy(&u)
}

/// The audio stream an ASF file carries (its Stream Properties object and WAVEFORMATEX).
#[derive(Clone, Debug, Default)]
pub struct AsfAudio {
    pub number: u8,
    pub format_tag: u16,
    pub channels: u16,
    pub rate: u32,
    #[allow(dead_code)] // for the lossy WMA decoders
    pub byte_rate: u32,
    pub block_align: u16,
    #[allow(dead_code)] // for the lossy WMA decoders
    pub bits: u16,
    /// The codec's extra data (what follows cbSize).
    pub extra: Vec<u8>,
    pub encrypted: bool,
    /// Audio spread (descrambling) parameters: span, virtual packet length, virtual chunk length.
    pub ds_span: u8,
    pub ds_packet: u16,
    pub ds_chunk: u16,
}

/// An ASF file's headers: the first audio stream, the timing, the packet layout, the index, and the tags.
#[derive(Clone, Debug, Default)]
pub struct Asf {
    pub audio: AsfAudio,
    /// Title, artist, album… and art (secs is left for the codec to fill in).
    pub info: Info,
    /// File Properties: the play duration (100 ns units, includes the preroll) and the preroll (ms).
    pub play_100ns: u64,
    pub preroll_ms: u64,
    pub packet_size: u32,
    /// Where the first data packet starts, and how many whole packets the file holds.
    pub data_start: u64,
    pub packets: u64,
    /// Bytes of a cut-off last packet after those (a truncated file), read as far as they go.
    pub tail: u64,
    /// Packet numbers at every `index_ms` of presentation time (from the Simple Index or the Index object).
    pub index: Vec<u32>,
    pub index_ms: u64,
}

/// Reads an ASF file's headers. `art`: keep embedded pictures (the library scan wants them; playback doesn't).
pub fn asf_read(path: &Path, art: bool) -> Result<Asf, String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let file_len = f.metadata().map_err(|e| e.to_string())?.len();
    let mut h = [0u8; 30];
    f.read_exact(&mut h).map_err(|_| "not an ASF file")?;
    let mut c = Cur::new(&h);
    if c.guid() != Some(G_HEADER) { return Err("not an ASF file".into()); }
    let hsize = c.u64().unwrap_or(0);
    let count = c.u32().unwrap_or(0);
    if hsize < 30 || hsize > file_len || hsize > 256 << 20 { return Err("bad ASF header".into()); }
    let mut hb = vec![0u8; (hsize - 30) as usize];
    f.read_exact(&mut hb).map_err(|_| "truncated ASF header")?;
    let mut a = Asf::default();
    let mut t = Tags { info: Info::default(), art, front: false };
    let mut audio: Option<AsfAudio> = None;
    let mut have_props = false;
    let mut encrypted = false;
    let mut c = Cur::new(&hb);
    for _ in 0..count.min(4096) {
        let Some((g, body)) = next_object(&mut c) else { break };
        match g {
            G_FILE_PROPS => {
                let mut o = Cur::new(body);
                (|| {
                    o.skip(16 + 8 + 8 + 8)?; // file id, file size, creation date, data packets
                    a.play_100ns = o.u64()?;
                    o.u64()?; // send duration
                    a.preroll_ms = o.u64()?;
                    o.u32()?; // flags
                    let min = o.u32()?;
                    let max = o.u32()?;
                    a.packet_size = if min == max { min } else { 0 };
                    have_props = true;
                    Some(())
                })();
            }
            G_STREAM_PROPS => {
                if audio.is_none() { audio = stream_props(body); }
            }
            G_CONTENT_DESC => content_desc(body, &mut t.info),
            G_EXT_CONTENT_DESC => ext_content_desc(body, &mut t),
            G_CONTENT_ENCRYPTION | G_EXT_CONTENT_ENCRYPTION => encrypted = true,
            G_HEADER_EXT => {
                // reserved GUID, reserved u16, data size, then objects
                let mut o = Cur::new(body);
                if o.skip(18).is_none() { continue; }
                let Some(n) = o.u32() else { continue };
                let Some(inner) = o.bytes((n as usize).min(o.left())) else { continue };
                let mut ic = Cur::new(inner);
                for _ in 0..4096 {
                    let Some((g2, b2)) = next_object(&mut ic) else { break };
                    match g2 {
                        G_METADATA | G_METADATA_LIB => metadata(b2, &mut t),
                        G_EXT_STREAM_PROPS if audio.is_none() => audio = ext_stream_props(b2),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    if !have_props || a.packet_size == 0 || a.packet_size > 1 << 20 { return Err("unsupported ASF layout".into()); }
    a.info = t.info;
    let mut au = audio.ok_or("no audio stream")?;
    au.encrypted |= encrypted;
    a.audio = au;
    // the data object
    let mut d = [0u8; 50];
    f.seek(SeekFrom::Start(hsize)).map_err(|e| e.to_string())?;
    f.read_exact(&mut d).map_err(|_| "no ASF data")?;
    let mut c = Cur::new(&d);
    if c.guid() != Some(G_DATA) { return Err("no ASF data".into()); }
    let dsize = c.u64().unwrap_or(0);
    c.skip(16);
    let declared = c.u64().unwrap_or(0);
    a.data_start = hsize + 50;
    let data_end = if dsize >= 50 && hsize.saturating_add(dsize) <= file_len { hsize + dsize } else { file_len };
    let fit = data_end.saturating_sub(a.data_start) / a.packet_size as u64;
    a.packets = if declared > 0 { declared.min(fit) } else { fit };
    let rem = data_end.saturating_sub(a.data_start) % a.packet_size as u64;
    if (declared == 0 || declared > fit) && rem > 0 { a.tail = rem; }
    // the index objects after the data
    if dsize >= 50 { read_indexes(&mut f, hsize + dsize, file_len, &mut a); }
    Ok(a)
}

/// The next object in a list: (GUID, body), the cursor moved past it.
fn next_object<'a>(c: &mut Cur<'a>) -> Option<(Guid, &'a [u8])> {
    let g = c.guid()?;
    let size = c.u64()?;
    if size < 24 { return None; }
    let n = ((size - 24) as usize).min(c.left());
    Some((g, c.bytes(n)?))
}

/// Stream Properties: the first audio stream's number and WAVEFORMATEX.
fn stream_props(b: &[u8]) -> Option<AsfAudio> {
    let mut o = Cur::new(b);
    let kind = o.guid()?;
    let ecc = o.guid()?;
    o.u64()?; // time offset
    let ts_len = o.u32()? as usize;
    let ec_len = o.u32()? as usize;
    let flags = o.u16()?;
    o.u32()?;
    let ts = o.bytes(ts_len)?;
    let ec = o.bytes(ec_len.min(o.left()))?;
    if kind != G_AUDIO_MEDIA { return None; }
    let mut w = Cur::new(ts);
    let mut au = AsfAudio {
        number: (flags & 0x7F) as u8,
        format_tag: w.u16()?,
        channels: w.u16()?,
        rate: w.u32()?,
        byte_rate: w.u32()?,
        block_align: w.u16()?,
        bits: w.u16().unwrap_or(0),
        encrypted: flags & 0x8000 != 0,
        ..Default::default()
    };
    if let Some(cb) = w.u16() { au.extra = w.bytes((cb as usize).min(w.left()))?.to_vec(); }
    if ecc == G_AUDIO_SPREAD {
        let mut e = Cur::new(ec);
        if let (Some(span), Some(p), Some(ch)) = (e.u8(), e.u16(), e.u16()) {
            au.ds_span = span;
            au.ds_packet = p;
            au.ds_chunk = ch;
            // descrambling only when the layout makes sense (as other demuxers do)
            if span > 1 && (ch == 0 || p / ch <= 1 || p % ch != 0) { au.ds_span = 0; }
        }
    }
    Some(au)
}

/// Extended Stream Properties: may embed a Stream Properties object after its own fields.
fn ext_stream_props(b: &[u8]) -> Option<AsfAudio> {
    let mut o = Cur::new(b);
    o.skip(8 + 8 + 4 + 4 + 4 + 4 + 4 + 4 + 4 + 4)?; // times, rates, buffers, flags
    o.u16()?; // stream number
    o.u16()?; // language index
    o.u64()?; // average time per frame
    let names = o.u16()?;
    let exts = o.u16()?;
    for _ in 0..names {
        o.u16()?;
        let n = o.u16()? as usize;
        o.skip(n)?;
    }
    for _ in 0..exts {
        o.skip(16 + 2)?;
        let n = o.u32()? as usize;
        o.skip(n)?;
    }
    let (g, body) = next_object(&mut o)?;
    if g == G_STREAM_PROPS { stream_props(body) } else { None }
}

/// The Content Description object: title, author (the other three strings are not tags Grovr shows).
fn content_desc(b: &[u8], i: &mut Info) {
    let mut o = Cur::new(b);
    let lens: Vec<usize> = (0..5).map_while(|_| o.u16().map(|v| v as usize)).collect();
    if lens.len() < 5 { return; }
    let title = o.bytes(lens[0]).map(utf16).unwrap_or_default();
    let author = o.bytes(lens[1]).map(utf16).unwrap_or_default();
    tags::set(i, "title", &title);
    tags::set(i, "artist", &author);
}

/// Tags being collected: whether pictures are wanted, and whether the one kept is the front cover.
struct Tags {
    info: Info,
    art: bool,
    front: bool,
}

/// One ASF tag (name, data type, value bytes) into Info.
fn asf_tag(t: &mut Tags, name: &str, kind: u16, v: &[u8]) {
    let n = name.to_ascii_lowercase();
    if n == "wm/picture" {
        if t.art { picture(t, v); }
        return;
    }
    let i = &mut t.info;
    let s = match kind {
        0 => utf16(v),
        2 | 3 => v.get(..4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]).to_string()).unwrap_or_default(),
        4 => v.get(..8).map(|b| u64::from_le_bytes(b.try_into().unwrap_or([0; 8])).to_string()).unwrap_or_default(),
        5 => v.get(..2).map(|b| u16::from_le_bytes([b[0], b[1]]).to_string()).unwrap_or_default(),
        _ => return,
    };
    let key = match n.as_str() {
        "title" => "title",
        "author" | "wm/author" | "artist" => "artist",
        "wm/albumtitle" => "album",
        "wm/albumartist" => "albumartist",
        "wm/year" | "year" | "date" | "wm/originalreleaseyear" => "year",
        "wm/tracknumber" => "tracknumber",
        "wm/partofset" => "discnumber",
        "wm/track" => {
            // the old zero-based track number, used only when there's no WM/TrackNumber
            if i.track == 0 { if let Ok(t) = s.trim().parse::<u32>() { i.track = t + 1; } }
            return;
        }
        k if k.starts_with("replaygain_") => k,
        _ => return,
    };
    tags::set(i, key, &s);
}

/// WM/Picture: type, size, MIME (UTF-16, NUL-ended), description (UTF-16, NUL-ended), the picture. The front cover
/// (type 3) wins over any other picture.
fn picture(t: &mut Tags, v: &[u8]) {
    let mut o = Cur::new(v);
    let Some(kind) = o.u8() else { return };
    let Some(len) = o.u32() else { return };
    for _ in 0..2 {
        // skip a NUL-terminated UTF-16 string
        loop {
            match o.u16() { Some(0) | None => break, _ => {} }
        }
    }
    let Some(data) = o.bytes((len as usize).min(o.left())) else { return };
    if data.is_empty() { return; }
    // the front cover replaces an earlier picture of another kind; otherwise the first one stays
    if t.info.art.is_none() || (kind == 3 && !t.front) {
        t.info.art = Some(data.to_vec());
        t.front = kind == 3;
    }
}

/// The Extended Content Description object: name / type / value records.
fn ext_content_desc(b: &[u8], t: &mut Tags) {
    let mut o = Cur::new(b);
    let Some(n) = o.u16() else { return };
    for _ in 0..n {
        let r = (|| {
            let nl = o.u16()? as usize;
            let name = utf16(o.bytes(nl)?);
            let kind = o.u16()?;
            let vl = o.u16()? as usize;
            let v = o.bytes(vl)?;
            Some((name, kind, v))
        })();
        let Some((name, kind, v)) = r else { return };
        asf_tag(t, &name, kind, v);
    }
}

/// The Metadata and Metadata Library objects (in the Header Extension): records with a 32-bit value length.
fn metadata(b: &[u8], t: &mut Tags) {
    let mut o = Cur::new(b);
    let Some(n) = o.u16() else { return };
    for _ in 0..n {
        let r = (|| {
            o.u16()?; // language (reserved in Metadata)
            o.u16()?; // stream
            let nl = o.u16()? as usize;
            let kind = o.u16()?;
            let vl = o.u32()? as usize;
            let name = utf16(o.bytes(nl)?);
            let v = o.bytes(vl)?;
            Some((name, kind, v))
        })();
        let Some((name, kind, v)) = r else { return };
        asf_tag(t, &name, kind, v);
    }
}

/// The Simple Index and Index objects after the data object (packet numbers at a fixed time step).
fn read_indexes(f: &mut File, mut at: u64, file_len: u64, a: &mut Asf) {
    for _ in 0..16 {
        if at + 24 > file_len || f.seek(SeekFrom::Start(at)).is_err() { return; }
        let mut h = [0u8; 24];
        if f.read_exact(&mut h).is_err() { return; }
        let mut c = Cur::new(&h);
        let g = c.guid().unwrap_or([0; 16]);
        let size = c.u64().unwrap_or(0);
        if size < 24 || at + size > file_len { return; }
        // the Simple Index wins over an Index object when a file has both
        if (g == G_SIMPLE_INDEX || (g == G_INDEX && a.index.is_empty())) && size <= 64 << 20 {
            let mut b = vec![0u8; (size - 24) as usize];
            if f.read_exact(&mut b).is_err() { return; }
            let mut o = Cur::new(&b);
            if g == G_SIMPLE_INDEX {
                (|| {
                    o.skip(16)?;
                    let step = o.u64()? / 10_000;
                    o.u32()?;
                    let n = o.u32()?;
                    let mut v = Vec::with_capacity((n as usize).min(o.left() / 6));
                    for _ in 0..n {
                        let p = o.u32()?;
                        o.u16()?;
                        v.push(p);
                    }
                    if step > 0 { a.index = v; a.index_ms = step; }
                    Some(())
                })();
            } else {
                (|| {
                    let step = o.u32()? as u64;
                    let specs = o.u16()? as usize;
                    let blocks = o.u32()?;
                    if specs == 0 { return None; }
                    // the audio stream's column (else the first)
                    let mut col = 0;
                    for k in 0..specs {
                        let s = o.u16()?;
                        o.u16()?;
                        if s as u8 == a.audio.number { col = k; }
                    }
                    let mut v = Vec::new();
                    for _ in 0..blocks {
                        let n = o.u32()?;
                        let mut pos = 0u64;
                        for k in 0..specs { let p = o.u64()?; if k == col { pos = p; } }
                        for _ in 0..n {
                            let mut off = 0u32;
                            for k in 0..specs { let x = o.u32()?; if k == col { off = x; } }
                            v.push(((pos + off as u64) / a.packet_size as u64).min(u32::MAX as u64) as u32);
                        }
                    }
                    if step > 0 { a.index = v; a.index_ms = step; }
                    Some(())
                })();
            }
        }
        at += size;
    }
}

/// One payload of a data packet: a piece (or the whole) of a media object of one stream.
#[derive(Clone, Copy, Debug)]
pub struct Payload {
    pub stream: u8,
    pub object: u32,
    /// Where this piece goes in its media object, and that object's whole size.
    pub offset: u32,
    pub object_size: u32,
    /// Presentation time in ms (the preroll included).
    pub pts: u32,
    /// The bytes, as a range of the packet.
    pub start: usize,
    pub len: usize,
}

/// A data packet's payloads into `out` (cleared first). False when the packet is unreadable.
pub fn asf_packet(p: &[u8], packet_size: u32, out: &mut Vec<Payload>) -> bool {
    out.clear();
    (|| {
        let mut c = Cur::new(p);
        let mut flags = c.u8()?;
        if flags & 0x80 != 0 {
            // error correction data
            if flags & 0x60 == 0 { c.skip((flags & 0x0F) as usize)?; }
            flags = c.u8()?;
        }
        let prop = c.u8()?;
        let packet_len = c.var(flags >> 5, packet_size)?;
        c.var(flags >> 1, 0)?; // sequence
        let padding = c.var(flags >> 3, 0)?;
        let send = c.u32()?;
        c.u16()?; // duration
        if packet_len == 0 || packet_len as usize > p.len() || padding >= packet_len { return None; }
        let end = (packet_len - padding) as usize;
        let (count, len_type) = if flags & 1 != 0 { let b = c.u8()?; (b & 0x3F, b >> 6) } else { (1, 0) };
        for _ in 0..count {
            let sn = c.u8()?;
            let object = c.var(prop >> 4, 0)?;
            let offset = c.var(prop >> 2, 0)?;
            let repl = c.var(prop, 0)? as usize;
            let (mut size, mut pts, mut delta) = (0u32, send, 0u32);
            if repl >= 8 {
                let r = c.bytes(repl)?;
                size = u32::from_le_bytes([r[0], r[1], r[2], r[3]]);
                pts = u32::from_le_bytes([r[4], r[5], r[6], r[7]]);
            } else if repl == 1 {
                pts = offset;
                delta = c.u8()? as u32;
            } else if repl != 0 {
                return None;
            }
            let len = if flags & 1 != 0 { c.var(len_type, 0)? as usize } else { end.saturating_sub(c.p) };
            let start = c.p;
            // a payload may run into the padding (some muxers count it so), never past the packet
            if start + len > packet_len as usize { return None; }
            c.skip(len)?;
            let stream = sn & 0x7F;
            if repl == 1 {
                // compressed payload: sub-payloads, each a whole media object
                let mut s = start;
                let mut k = 0u32;
                while s < start + len {
                    let n = p[s] as usize;
                    s += 1;
                    if n == 0 || s + n > start + len { break; }
                    out.push(Payload { stream, object: object.wrapping_add(k), offset: 0, object_size: n as u32, pts: pts.wrapping_add(k * delta), start: s, len: n });
                    s += n;
                    k += 1;
                }
            } else {
                if repl == 0 { size = len as u32; }
                out.push(Payload { stream, object, offset: if repl == 0 { 0 } else { offset }, object_size: size, pts, start, len });
            }
        }
        Some(())
    })()
    .is_some()
}

/// A media object of the audio stream, reassembled from its payloads.
pub struct Object {
    pub data: Vec<u8>,
    pub pts: u32,
    /// The packet its first byte came from.
    #[allow(dead_code)] // for the lossy WMA decoders
    pub packet: u64,
}

/// Reads the audio stream's media objects in order from a position in the data packets.
pub struct AsfReader {
    pub asf: Asf,
    file: BufReader<File>,
    next: u64,
    buf: Vec<u8>,
    pays: Vec<Payload>,
    pi: usize,
    cur_packet: u64,
    /// How much of `buf` is real (less than a packet only for a cut-off last packet).
    avail: usize,
    // the object being put together
    obj: Vec<u8>,
    obj_fill: usize,
    obj_num: u32,
    obj_pts: u32,
    obj_packet: u64,
    obj_on: bool,
}

impl AsfReader {
    pub fn new(path: &Path, asf: Asf) -> Result<Self, String> {
        let f = File::open(path).map_err(|e| e.to_string())?;
        let ps = asf.packet_size as usize;
        let mut r = AsfReader { asf, file: BufReader::with_capacity(64 << 10, f), next: 0, buf: vec![0; ps], pays: Vec::new(), pi: 0, cur_packet: 0, avail: 0, obj: Vec::new(), obj_fill: 0, obj_num: 0, obj_pts: 0, obj_packet: 0, obj_on: false };
        r.seek_packet(0);
        Ok(r)
    }

    /// The next read starts at packet `n` (anything half-read is dropped).
    pub fn seek_packet(&mut self, n: u64) {
        self.next = n.min(self.asf.packets + (self.asf.tail > 0) as u64);
        self.pays.clear();
        self.pi = 0;
        self.obj_on = false;
        let _ = self.file.seek(SeekFrom::Start(self.asf.data_start + self.next * self.asf.packet_size as u64));
    }

    /// Reads packet `next` into the payload list. False at the end of the data.
    fn load(&mut self) -> bool {
        let end = self.asf.packets + (self.asf.tail > 0) as u64;
        while self.next < end {
            let n = self.next;
            self.next += 1;
            if n < self.asf.packets {
                if self.file.read_exact(&mut self.buf).is_err() { self.next = end; return false; }
                self.avail = self.buf.len();
            } else {
                // the cut-off last packet: what's there, zeros after
                let t = (self.asf.tail as usize).min(self.buf.len());
                self.buf.fill(0);
                if self.file.read_exact(&mut self.buf[..t]).is_err() { return false; }
                self.avail = t;
            }
            if asf_packet(&self.buf, self.asf.packet_size, &mut self.pays) {
                self.pi = 0;
                self.cur_packet = n;
                return true;
            }
        }
        false
    }

    /// The first audio payload in packet `n` that starts a media object: its timestamp and first byte (None: no
    /// such payload). Moves the file position; `seek_packet` before reading on.
    pub fn packet_start(&mut self, n: u64) -> Option<(u32, u8)> {
        if n >= self.asf.packets { return None; }
        let ps = self.asf.packet_size as u64;
        self.file.seek(SeekFrom::Start(self.asf.data_start + n * ps)).ok()?;
        let mut b = vec![0u8; ps as usize];
        self.file.read_exact(&mut b).ok()?;
        let mut v = Vec::new();
        if !asf_packet(&b, self.asf.packet_size, &mut v) { return None; }
        let num = self.asf.audio.number;
        v.iter().find(|p| p.stream == num && p.offset == 0 && p.len > 0).and_then(|p| Some((p.pts, *b.get(p.start)?)))
    }

    /// The next whole media object of the audio stream (None at the end).
    pub fn next_object(&mut self) -> Option<Object> {
        let num = self.asf.audio.number;
        loop {
            if self.pi >= self.pays.len() && !self.load() { return None; }
            let Some(&p) = self.pays.get(self.pi) else { continue };
            self.pi += 1;
            if p.stream != num || p.len == 0 { continue; }
            // a payload cut off by the end of a truncated file ends its object there
            let cut = p.start + p.len > self.avail;
            let len = if cut { self.avail.saturating_sub(p.start) } else { p.len };
            if len == 0 { continue; }
            let Some(src) = self.buf.get(p.start..p.start + len) else { continue };
            if p.offset == 0 {
                // a new object (an unfinished one before it is dropped)
                if p.object_size as usize > 16 << 20 || p.object_size == 0 { self.obj_on = false; continue; }
                self.obj.clear();
                self.obj.resize(p.object_size as usize, 0);
                self.obj_fill = 0;
                self.obj_num = p.object;
                self.obj_pts = p.pts;
                self.obj_packet = self.cur_packet;
                self.obj_on = true;
            } else if !self.obj_on || p.object != self.obj_num || p.object_size as usize != self.obj.len() {
                self.obj_on = false;
                continue;
            }
            let o = p.offset as usize;
            if o + len > self.obj.len() { self.obj_on = false; continue; }
            self.obj[o..o + len].copy_from_slice(src);
            self.obj_fill += len;
            if cut { self.obj.truncate(o + len); }
            if self.obj_fill >= self.obj.len() || cut {
                self.obj_on = false;
                let mut data = std::mem::take(&mut self.obj);
                self.descramble(&mut data);
                return Some(Object { data, pts: self.obj_pts, packet: self.obj_packet });
            }
        }
    }

    /// Audio spread: the object's chunks were interleaved over `span` rows; put them back in order.
    fn descramble(&self, d: &mut Vec<u8>) {
        let a = &self.asf.audio;
        let (span, ps, cs) = (a.ds_span as usize, a.ds_packet as usize, a.ds_chunk as usize);
        if span <= 1 || cs == 0 || d.len() != ps * span { return; }
        let mut n = vec![0u8; d.len()];
        let mut off = 0;
        while off + cs <= d.len() {
            let k = off / cs;
            let (row, col) = (k / span, k % span);
            let idx = row + col * ps / cs;
            if (idx + 1) * cs > d.len() { return; }
            n[off..off + cs].copy_from_slice(&d[idx * cs..idx * cs + cs]);
            off += cs;
        }
        *d = n;
    }
}

// =====================================================================================================================
// WMA Lossless decoder
// =====================================================================================================================

const MAX_CH: usize = 8;
const MAX_SUBFRAMES: usize = 32;
const MAX_ORDER: usize = 256;
const BLOCK_MAX: usize = 1 << 14;
const MAX_FRAMESIZE: usize = 32768;
const MC_RING: usize = 4096;

/// floor(log2(x)), 0 for 0.
#[inline]
fn ilog2(x: u32) -> u32 { if x == 0 { 0 } else { 31 - x.leading_zeros() } }
#[inline]
fn sign(x: i32) -> i32 { (x > 0) as i32 - (x < 0) as i32 }

/// A big-endian 64-bit window at byte `i` (zeros past the end).
#[inline]
fn be64(b: &[u8], i: usize) -> u64 {
    if let Some(s) = b.get(i..i + 8) {
        u64::from_be_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]])
    } else {
        let mut w = 0u64;
        for k in 0..8 { w = (w << 8) | *b.get(i + k).unwrap_or(&0) as u64; }
        w
    }
}

/// An MSB-first bit position over a buffer `size` bits long; reads past the end are clamped (8 bits of slack, as
/// FFmpeg's checked reader), so a corrupt stream can't run away.
#[derive(Clone, Copy, Default)]
struct Br {
    pos: usize,
    size: usize,
}
impl Br {
    #[inline]
    fn show(&self, b: &[u8], n: u32) -> u32 {
        if n == 0 { return 0; }
        let w = be64(b, self.pos >> 3) << (self.pos & 7);
        (w >> (64 - n)) as u32
    }
    #[inline]
    fn skip(&mut self, n: usize) { self.pos = self.pos.saturating_add(n).min(self.size + 8); }
    #[inline]
    fn get(&mut self, b: &[u8], n: u32) -> u32 {
        let v = self.show(b, n);
        self.skip(n as usize);
        v
    }
    #[inline]
    fn get1(&mut self, b: &[u8]) -> bool { self.get(b, 1) != 0 }
    /// n bits, sign-extended (1..=32).
    #[inline]
    fn sget(&mut self, b: &[u8], n: u32) -> i32 {
        if n == 0 { return 0; }
        let v = self.get(b, n);
        ((v << (32 - n)) as i32) >> (32 - n)
    }
    #[inline]
    fn left(&self) -> isize { self.size as isize - self.pos as isize }
}

/// Appends the low `n` bits of `v` (n ≤ 32) at bit `pb` of `d`.
fn put_bits(d: &mut [u8], pb: &mut usize, n: u32, v: u32) {
    let mut left = n;
    while left > 0 {
        let byte = *pb >> 3;
        let off = (*pb & 7) as u32;
        let room = 8 - off;
        let take = room.min(left);
        let bits = (v >> (left - take)) & ((1u32 << take) - 1);
        if let Some(x) = d.get_mut(byte) {
            let mask = (((1u32 << take) - 1) << (room - take)) as u8;
            *x = (*x & !mask) | ((bits << (room - take)) as u8);
        }
        *pb += take as usize;
        left -= take;
    }
}

/// Copies `n` bits from byte `src_byte` of `s` to bit `pb` of `d`.
fn copy_bits(d: &mut [u8], pb: &mut usize, s: &[u8], src_byte: usize, n: usize) {
    let whole = n / 8;
    if *pb & 7 == 0 {
        let db = *pb >> 3;
        for k in 0..whole {
            if let Some(x) = d.get_mut(db + k) { *x = *s.get(src_byte + k).unwrap_or(&0); }
        }
        *pb += whole * 8;
    } else {
        for k in 0..whole { put_bits(d, pb, 8, *s.get(src_byte + k).unwrap_or(&0) as u32); }
    }
    let rest = (n % 8) as u32;
    if rest > 0 { put_bits(d, pb, rest, (*s.get(src_byte + whole).unwrap_or(&0) >> (8 - rest)) as u32); }
}

/// One cascade stage of the per-channel adaptive (CDLMS) filter. The arrays are padded as the reference's are (the
/// 16-bit path runs its dot product over the order rounded up to 16).
struct Lms {
    order: usize,
    scaling: u32,
    coefs: [i16; MAX_ORDER + 8],
    /// The history: 16-bit streams keep it in 16 bits (their samples fit, and the dot product then maps onto 16×16
    /// multiply-adds), 24-bit streams in 32.
    prev16: [i16; (MAX_ORDER * 2 + 8) * 2],
    prev32: [i32; MAX_ORDER * 2 + 8],
    upd: [i16; MAX_ORDER * 2 + 8],
    recent: usize,
    /// Every update weight from here on is zero (the reference clears that tail after every sample; this keeps it so
    /// without the cost).
    zero_from: usize,
}
impl Lms {
    fn new() -> Self {
        Lms { order: 0, scaling: 0, coefs: [0; MAX_ORDER + 8], prev16: [0; (MAX_ORDER * 2 + 8) * 2], prev32: [0; MAX_ORDER * 2 + 8], upd: [0; MAX_ORDER * 2 + 8], recent: 0, zero_from: 0 }
    }
    fn clear(&mut self) {
        self.coefs = [0; MAX_ORDER + 8];
        self.prev16 = [0; (MAX_ORDER * 2 + 8) * 2];
        self.prev32 = [0; MAX_ORDER * 2 + 8];
        self.upd = [0; MAX_ORDER * 2 + 8];
        self.zero_from = 0;
    }
}

/// A history sample of a CDLMS stage (i16 or i32).
trait Hist: Copy {
    fn of(v: i32) -> Self;
    fn mac(c: i16, p: Self) -> i32;
}
impl Hist for i16 {
    #[inline(always)]
    fn of(v: i32) -> i16 { v as i16 }
    #[inline(always)]
    fn mac(c: i16, p: i16) -> i32 { c as i32 * p as i32 }
}
impl Hist for i32 {
    #[inline(always)]
    fn of(v: i32) -> i32 { v }
    #[inline(always)]
    fn mac(c: i16, p: i32) -> i32 { (c as i32).wrapping_mul(p) }
}

/// One CDLMS stage's state, borrowed apart from its history.
struct Stage<'a> {
    coefs: &'a mut [i16; MAX_ORDER + 8],
    upd: &'a mut [i16; MAX_ORDER * 2 + 8],
    recent: &'a mut usize,
    zero_from: &'a mut usize,
    order: usize,
    scaling: u32,
    /// The dot product's length: the order rounded up as the reference does (to 16 for 16-bit, 8 for 24-bit).
    len: usize,
    range: i32,
    speed: i32,
}

/// The weights · the history (wrapping, as the reference's 32-bit sum). Slices as arguments, so the compiler knows
/// they don't overlap and vectorizes.
#[inline(always)]
fn dot<T: Hist>(c: &[i16], p: &[T]) -> i32 { c.iter().zip(p).fold(0i32, |a, (&x, &y)| a.wrapping_add(T::mac(x, y))) }
#[inline(always)]
fn add_to(c: &mut [i16], u: &[i16]) { for (x, &y) in c.iter_mut().zip(u) { *x = x.wrapping_add(y); } }
#[inline(always)]
fn sub_from(c: &mut [i16], u: &[i16]) { for (x, &y) in c.iter_mut().zip(u) { *x = x.wrapping_sub(y); } }

#[inline(always)]
fn mc_dot(p: &[i32], c: &[i16]) -> i32 { p.iter().zip(c).fold(0i32, |a, (&v, &k)| a.wrapping_add(v.wrapping_mul(k as i32))) }
#[inline(always)]
fn mc_add(c: &mut [i16], u: &[i32]) { for (x, &y) in c.iter_mut().zip(u) { *x = x.wrapping_add(y as i16); } }
#[inline(always)]
fn mc_sub(c: &mut [i16], u: &[i32]) { for (x, &y) in c.iter_mut().zip(u) { *x = x.wrapping_sub(y as i16); } }

/// Runs one CDLMS stage over a tile's residues, in place: predict from the history, adapt the weights by the
/// residue's sign, push the reconstructed sample.
#[inline(always)]
fn lms_run<T: Hist>(st: &mut Stage, prev: &mut [T], res: &mut [i32]) {
    let (order, len) = (st.order, st.len);
    let round = (1u32 << st.scaling) >> 1;
    for r in res.iter_mut() {
        let residue = *r;
        let rc = *st.recent;
        let c = &mut st.coefs[..len];
        let p = &prev[rc..rc + len];
        let u = &st.upd[rc..rc + len];
        let acc = dot(c, p);
        if residue > 0 { add_to(c, u) } else if residue < 0 { sub_from(c, u) }
        let pred = round.wrapping_add(acc as u32);
        let input = residue.wrapping_add((pred as i32) >> st.scaling);
        // the history and the update weights move on
        let mut recent = rc;
        if recent > 0 {
            recent -= 1;
        } else {
            prev.copy_within(0..order, order);
            st.upd.copy_within(0..order, order);
            recent = order - 1;
            *st.zero_from = (*st.zero_from).max(2 * order);
        }
        prev[recent] = T::of(input.clamp(-st.range, st.range - 1));
        st.upd[recent] = (sign(input) * st.speed) as i16;
        st.upd[recent + (order >> 4)] >>= 2;
        st.upd[recent + (order >> 3)] >>= 1;
        *st.recent = recent;
        let z = recent + order;
        if z < *st.zero_from {
            if *st.zero_from == z + 1 { st.upd[z] = 0 } else { st.upd[z..*st.zero_from].fill(0) }
            *st.zero_from = z;
        }
        *r = input;
    }
}

/// The same loop compiled for AVX2 (picked at run time when the CPU has it).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn lms_run_avx2<T: Hist>(st: &mut Stage, prev: &mut [T], res: &mut [i32]) { lms_run(st, prev, res) }

fn lms_stage<T: Hist>(avx2: bool, st: &mut Stage, prev: &mut [T], res: &mut [i32]) {
    #[cfg(target_arch = "x86_64")]
    if avx2 {
        // SAFETY: only called when the CPU reports AVX2
        unsafe { lms_run_avx2(st, prev, res) };
        return;
    }
    let _ = avx2;
    lms_run(st, prev, res)
}

#[derive(Clone, Copy)]
struct Chan {
    num_subframes: usize,
    subframe_len: [usize; MAX_SUBFRAMES + 1],
    cur_subframe: usize,
    decoded: usize,
    transient_counter: i32,
}

/// The decoder: fed one ASF media object at a time through `decode_packet`, which (like the reference) produces at
/// most one frame per call and says how many bytes it used.
struct Wmall {
    // stream setup
    bps: u32,
    nch: usize,
    spf: usize,
    log2_frame_size: u32,
    max_subframes: usize,
    min_spf: usize,
    len_prefix: bool,
    drc: bool,
    v3rtm: bool,
    block_align: usize,
    max_frame_size: usize,
    // packet state
    pgb: Br,
    buf_bit_size: isize,
    next_packet_start: usize,
    packet_offset: usize,
    seq: u32,
    packet_loss: bool,
    packet_done: bool,
    // the bit reservoir (frame data joined across packets)
    fd: Vec<u8>,
    pb: usize,
    num_saved_bits: usize,
    frame_offset: usize,
    gb: Br,
    // frame state
    ch: [Chan; MAX_CH],
    nb: i32,
    opos: [usize; MAX_CH],
    out: Vec<i32>,
    parsed_all: bool,
    /// Whether the frame being decoded stands on its own: its tiles before the first seekable one are all raw PCM
    /// (None while only raw tiles have been seen), and whether it decoded cleanly.
    frame_sync: Option<bool>,
    frame_ok: bool,
    /// Only parse (count frames): skip the filters and the samples.
    parse_only: bool,
    /// The CPU has AVX2 (the filters then run a build of their loop for it).
    avx2: bool,
    // tile state
    nsub: usize,
    sub_ch: [usize; MAX_CH],
    seekable_tile: bool,
    do_ac: bool,
    do_icd: bool,
    do_mclms: bool,
    ac_order: usize,
    ac_scaling: u32,
    ac_coefs: [i16; 16],
    ac_prev: [[i32; 16]; MAX_CH],
    mc_order: usize,
    mc_scaling: u32,
    mc_coefs: Vec<i16>,
    mc_cur: [i16; MAX_CH * MAX_CH],
    /// The MCLMS history and signs: a window of order × channels sliding down a longer buffer (the reference's is
    /// two windows long; the same window in a longer one moves less often).
    mc_prev: Vec<i32>,
    mc_upd: Vec<i32>,
    mc_recent: usize,
    movave: u32,
    quant: i32,
    lms: Vec<Lms>,
    ttl: [usize; MAX_CH],
    coded: [bool; MAX_CH],
    speed: [i32; MAX_CH],
    ave_sum: [u32; MAX_CH],
    res: Vec<i32>,
    /// Where each part of the reservoir came from: bits before `seg_split` from media object `seg_a`, the rest from
    /// `seg_b`; and the object being fed now. A frame's own object is where its first bit was.
    seg_a: u64,
    seg_b: u64,
    seg_split: usize,
    cur_obj: u64,
    frame_obj: u64,
}

/// log2 of the samples per frame (version 3 of the WMA family).
fn frame_len_bits(rate: u32, flags: u32) -> u32 {
    let mut b = if rate <= 16000 { 9 } else if rate <= 22050 { 10 } else if rate <= 48000 { 11 } else if rate <= 96000 { 12 } else { 13 };
    match flags & 6 {
        2 => b += 1,
        4 => b -= 1,
        6 => b -= 2,
        _ => {}
    }
    b
}

impl Wmall {
    fn new(au: &AsfAudio) -> Result<Box<Wmall>, String> {
        let e = &au.extra;
        if e.len() < 18 { return Err("WMA Lossless: unsupported codec data".into()); }
        let bps = u16::from_le_bytes([e[0], e[1]]) as u32;
        let mask = u32::from_le_bytes([e[2], e[3], e[4], e[5]]);
        let flags = u16::from_le_bytes([e[14], e[15]]) as u32;
        if bps != 16 && bps != 24 { return Err(format!("WMA Lossless: {bps}-bit isn't supported")); }
        let nch = if mask != 0 { mask.count_ones() as usize } else { au.channels as usize };
        if nch == 0 || nch > MAX_CH { return Err("WMA Lossless: unsupported channel count".into()); }
        let ba = au.block_align as usize;
        if ba == 0 { return Err("WMA Lossless: no block size".into()); }
        if au.rate == 0 { return Err("WMA Lossless: no sample rate".into()); }
        let spf = 1usize << frame_len_bits(au.rate, flags);
        let max_subframes = 1usize << ((flags & 0x38) >> 3);
        if max_subframes > MAX_SUBFRAMES || spf > BLOCK_MAX { return Err("WMA Lossless: unsupported frame layout".into()); }
        let max_frame_size = MAX_FRAMESIZE * nch;
        let chan = Chan { num_subframes: 0, subframe_len: [0; MAX_SUBFRAMES + 1], cur_subframe: 0, decoded: 0, transient_counter: 0 };
        let lms = (0..MAX_CH * 9).map(|_| Lms::new()).collect();
        Ok(Box::new(Wmall {
            bps,
            nch,
            spf,
            log2_frame_size: ilog2(ba as u32) + 4,
            max_subframes,
            min_spf: spf / max_subframes,
            len_prefix: flags & 0x40 != 0,
            drc: flags & 0x80 != 0,
            v3rtm: flags & 0x100 != 0,
            block_align: ba,
            max_frame_size,
            pgb: Br::default(),
            buf_bit_size: 0,
            next_packet_start: 0,
            packet_offset: 0,
            seq: 0,
            packet_loss: true,
            packet_done: false,
            fd: vec![0; max_frame_size + 64],
            pb: 0,
            num_saved_bits: 0,
            frame_offset: 0,
            gb: Br::default(),
            ch: [chan; MAX_CH],
            nb: 0,
            opos: [0; MAX_CH],
            out: vec![0; MAX_CH * BLOCK_MAX],
            parsed_all: false,
            frame_sync: None,
            frame_ok: false,
            parse_only: false,
            #[cfg(target_arch = "x86_64")]
            avx2: std::arch::is_x86_feature_detected!("avx2"),
            #[cfg(not(target_arch = "x86_64"))]
            avx2: false,
            nsub: 0,
            sub_ch: [0; MAX_CH],
            seekable_tile: false,
            do_ac: false,
            do_icd: false,
            do_mclms: false,
            ac_order: 0,
            ac_scaling: 0,
            ac_coefs: [0; 16],
            ac_prev: [[0; 16]; MAX_CH],
            mc_order: 0,
            mc_scaling: 0,
            mc_coefs: vec![0; MAX_CH * MAX_CH * 32],
            mc_cur: [0; MAX_CH * MAX_CH],
            mc_prev: vec![0; MC_RING + MAX_CH * 32],
            mc_upd: vec![0; MC_RING + MAX_CH * 32],
            mc_recent: 0,
            movave: 0,
            quant: 1,
            lms,
            ttl: [0; MAX_CH],
            coded: [false; MAX_CH],
            speed: [0; MAX_CH],
            ave_sum: [0; MAX_CH],
            res: vec![0; MAX_CH * BLOCK_MAX],
            seg_a: 0,
            seg_b: 0,
            seg_split: usize::MAX,
            cur_obj: 0,
            frame_obj: 0,
        }))
    }

    // ---------- packets and the bit reservoir

    /// One step over the rest of a media object (`buf`; empty to drain at the end of the stream). Returns the bytes
    /// used (< 0: drop the rest of the object) and whether a frame is ready (`nb` samples in `out`).
    fn decode_packet(&mut self, buf: &[u8]) -> (isize, bool) {
        self.nb = 0;
        let buf_size = buf.len();
        if buf_size == 0 {
            self.packet_done = false;
            if self.num_saved_bits <= self.gb.pos { return (0, false); }
            if self.decode_frame() == 0 { self.num_saved_bits = 0; }
        } else if self.packet_done || self.packet_loss {
            self.packet_done = false;
            let bs = self.block_align.min(buf_size);
            self.next_packet_start = buf_size - bs;
            self.buf_bit_size = (bs * 8) as isize;
            self.pgb = Br { pos: 0, size: bs * 8 };
            let mut pgb = self.pgb;
            let seq = pgb.get(buf, 4);
            pgb.skip(1); // seekable frame in packet
            pgb.skip(1); // spliced packet
            let mut prev_bits = pgb.get(buf, self.log2_frame_size) as isize;
            if !self.packet_loss && (self.seq + 1) & 0xF != seq { self.packet_loss = true; }
            self.seq = seq;
            if prev_bits > 0 {
                let remaining = self.buf_bit_size - pgb.pos as isize;
                if prev_bits >= remaining {
                    prev_bits = remaining;
                    self.packet_done = true;
                }
                // the rest of the frame begun in the previous packet
                self.save_bits(buf, &mut pgb, prev_bits, true);
                if prev_bits < remaining && !self.packet_loss { self.decode_frame(); }
            }
            if self.packet_loss {
                self.num_saved_bits = 0;
                self.packet_loss = false;
                self.pb = 0;
            }
            self.pgb = pgb;
        } else {
            self.buf_bit_size = ((buf_size as isize - self.next_packet_start as isize) * 8).max(0);
            let mut pgb = Br { pos: 0, size: self.buf_bit_size as usize };
            pgb.skip(self.packet_offset);
            let remaining = self.buf_bit_size - pgb.pos as isize;
            let frame_size = pgb.show(buf, self.log2_frame_size) as isize;
            if self.len_prefix && remaining > self.log2_frame_size as isize && frame_size != 0 && frame_size <= remaining {
                self.save_bits(buf, &mut pgb, frame_size, false);
                if !self.packet_loss { self.packet_done = self.decode_frame() == 0; }
            } else if !self.len_prefix && self.num_saved_bits > self.gb.pos {
                // frames without a length prefix are decoded from the reservoir, one packet behind
                self.packet_done = self.decode_frame() == 0;
            } else {
                self.packet_done = true;
            }
            self.pgb = pgb;
        }
        let mut pgb = self.pgb;
        let remaining = self.buf_bit_size - pgb.pos as isize;
        if remaining < 0 { self.packet_loss = true; }
        if self.packet_done && !self.packet_loss && remaining > 0 {
            // keep the rest for the frame that continues in the next packet
            self.save_bits(buf, &mut pgb, remaining, false);
        }
        self.pgb = pgb;
        self.packet_offset = pgb.pos & 7;
        let got = self.nb > 0;
        if self.packet_loss { (-1, got) } else { ((pgb.pos >> 3) as isize, got) }
    }

    /// Adds `len` bits at the packet reader to the reservoir (`append`), or starts the reservoir over with them.
    fn save_bits(&mut self, buf: &[u8], pgb: &mut Br, len: isize, append: bool) {
        if !append {
            self.frame_offset = pgb.pos & 7;
            self.num_saved_bits = self.frame_offset;
            self.pb = 0;
            self.seg_a = self.cur_obj;
            self.seg_split = usize::MAX;
        } else if self.seg_split == usize::MAX {
            self.seg_split = self.num_saved_bits;
            self.seg_b = self.cur_obj;
        } else {
            self.seg_b = self.cur_obj;
        }
        let buflen = (self.num_saved_bits as isize + len + 8) >> 3;
        if len <= 0 || buflen > self.max_frame_size as isize {
            self.packet_loss = true;
            self.num_saved_bits = 0;
            return;
        }
        let mut len = len as usize;
        self.num_saved_bits += len;
        if !append {
            copy_bits(&mut self.fd, &mut self.pb, buf, pgb.pos >> 3, self.num_saved_bits);
        } else {
            let align = (8 - (pgb.pos & 7)).min(len);
            let v = pgb.get(buf, align as u32);
            put_bits(&mut self.fd, &mut self.pb, align as u32, v);
            len -= align;
            copy_bits(&mut self.fd, &mut self.pb, buf, pgb.pos >> 3, len);
        }
        pgb.skip(len);
        // the last byte's unused bits read as zero
        if self.pb & 7 != 0 {
            if let Some(x) = self.fd.get_mut(self.pb >> 3) { *x &= !(0xFFu8 >> (self.pb & 7)); }
        }
        self.gb = Br { pos: 0, size: self.num_saved_bits };
        self.gb.skip(self.frame_offset);
    }

    // ---------- frames

    /// Decodes one frame from the reservoir: < 0 on a broken header, 0 when it was the packet's last frame (or a
    /// tile failed), 1 when more frames follow.
    fn decode_frame(&mut self) -> i32 {
        self.nb = self.spf as i32;
        self.opos = [0; MAX_CH];
        self.frame_sync = None;
        self.frame_ok = false;
        self.frame_obj = if self.gb.pos < self.seg_split { self.seg_a } else { self.seg_b };
        let mut len = 0usize;
        if self.len_prefix { len = self.gb.get(&self.fd, self.log2_frame_size) as usize; }
        if !self.decode_tilehdr() {
            self.packet_loss = true;
            self.nb = 0;
            return -1;
        }
        if self.drc { self.gb.get(&self.fd, 8); }
        if self.gb.get1(&self.fd) {
            let n = ilog2(self.spf as u32 * 2);
            if self.gb.get1(&self.fd) { self.gb.get(&self.fd, n); } // start skip: not applied
            if self.gb.get1(&self.fd) {
                let skip = self.gb.get(&self.fd, n) as i32;
                self.nb -= skip;
                if self.nb <= 0 { return -1; }
            }
        }
        self.parsed_all = false;
        for c in 0..self.nch {
            self.ch[c].decoded = 0;
            self.ch[c].cur_subframe = 0;
        }
        let mut guard = 0;
        while !self.parsed_all {
            let decoded = self.ch[0].decoded;
            guard += 1;
            if guard > MAX_CH * (MAX_SUBFRAMES + 1) + 1 || self.decode_subframe() < 0 {
                self.packet_loss = true;
                if self.nb != 0 { self.nb = decoded as i32; }
                return 0;
            }
        }
        if self.len_prefix {
            let used = self.gb.pos - self.frame_offset.min(self.gb.pos);
            if len != used + 2 {
                self.packet_loss = true;
                return 0;
            }
            self.gb.skip(len - used - 1);
        }
        self.frame_ok = true;
        self.gb.get1(&self.fd) as i32
    }

    fn decode_subframe_length(&mut self, offset: usize) -> Option<usize> {
        if offset == self.spf - self.min_spf { return Some(self.min_spf); }
        let len = ilog2(self.max_subframes as u32 - 1) + 1;
        let ratio = self.gb.get(&self.fd, len) as usize;
        let sl = self.min_spf * (ratio + 1);
        if sl < self.min_spf || sl > self.spf { None } else { Some(sl) }
    }

    /// How the frame is split into subframes in each channel.
    fn decode_tilehdr(&mut self) -> bool {
        let nch = self.nch;
        let mut num = [0usize; MAX_CH];
        let mut contains = [false; MAX_CH];
        let mut for_cur = nch;
        let mut min_len = 0usize;
        for c in 0..nch { self.ch[c].num_subframes = 0; }
        let aligned = self.gb.get1(&self.fd);
        let fixed = self.max_subframes == 1 || aligned;
        loop {
            let mut in_use = false;
            for c in 0..nch {
                if num[c] == min_len {
                    contains[c] = if fixed || for_cur == 1 || min_len == self.spf - self.min_spf { true } else { self.gb.get1(&self.fd) };
                    in_use |= contains[c];
                } else {
                    contains[c] = false;
                }
            }
            if !in_use { return false; }
            let Some(sl) = self.decode_subframe_length(min_len) else { return false };
            if sl == 0 { return false; }
            min_len += sl;
            for c in 0..nch {
                if contains[c] {
                    let ch = &mut self.ch[c];
                    if ch.num_subframes >= MAX_SUBFRAMES { return false; }
                    ch.subframe_len[ch.num_subframes] = sl;
                    num[c] += sl;
                    ch.num_subframes += 1;
                    if num[c] > self.spf { return false; }
                } else if num[c] <= min_len {
                    if num[c] < min_len {
                        for_cur = 0;
                        min_len = num[c];
                    }
                    for_cur += 1;
                }
            }
            if min_len >= self.spf { break; }
        }
        true
    }

    // ---------- tile parameters

    fn decode_ac_filter(&mut self) {
        let (fd, gb) = (&self.fd, &mut self.gb);
        self.ac_order = gb.get(fd, 4) as usize + 1;
        self.ac_scaling = gb.get(fd, 4);
        for i in 0..self.ac_order { self.ac_coefs[i] = (gb.get(fd, self.ac_scaling) + 1) as i16; }
    }

    fn decode_mclms(&mut self) {
        let (fd, gb) = (&self.fd, &mut self.gb);
        self.mc_order = (gb.get(fd, 4) as usize + 1) * 2;
        self.mc_scaling = gb.get(fd, 4);
        if gb.get1(fd) {
            let mut cbits = ilog2(self.mc_scaling + 1);
            if (1 << cbits) < self.mc_scaling + 1 { cbits += 1; }
            let send = gb.get(fd, cbits) + 2;
            let n = self.nch;
            for i in 0..self.mc_order * n * n { self.mc_coefs[i] = gb.get(fd, send) as i16; }
            for i in 0..n {
                for c in 0..i { self.mc_cur[i * n + c] = gb.get(fd, send) as i16; }
            }
        }
    }

    fn decode_cdlms(&mut self) -> bool {
        let (fd, gb) = (&self.fd, &mut self.gb);
        let send = gb.get1(fd);
        for c in 0..self.nch {
            self.ttl[c] = gb.get(fd, 3) as usize + 1;
            for i in 0..self.ttl[c] {
                let order = (gb.get(fd, 7) as usize + 1) * 8;
                self.lms[c * 9 + i].order = order;
                if order > MAX_ORDER {
                    self.lms[0].order = 0;
                    return false;
                }
            }
            for i in 0..self.ttl[c] { self.lms[c * 9 + i].scaling = gb.get(fd, 4); }
            if send {
                for i in 0..self.ttl[c] {
                    let f = &mut self.lms[c * 9 + i];
                    let mut cbits = ilog2(f.order as u32);
                    if (1usize << cbits) < f.order { cbits += 1; }
                    let coefsend = gb.get(fd, cbits) as usize + 1;
                    let mut cbits = ilog2(f.scaling + 1);
                    if (1u32 << cbits) < f.scaling + 1 { cbits += 1; }
                    let bitsend = gb.get(fd, cbits) + 2;
                    let shl = 32 - bitsend;
                    let shr = 32 - f.scaling - 2;
                    for j in 0..coefsend.min(MAX_ORDER + 8) { f.coefs[j] = ((gb.get(fd, bitsend) << shl) >> shr) as i16; }
                }
            }
            for i in 0..self.ttl[c] {
                let f = &mut self.lms[c * 9 + i];
                let o = f.order;
                f.coefs[o..o + 8].fill(0);
            }
        }
        true
    }

    fn decode_lpc(&mut self) {
        // read and ignored: the reference doesn't apply it either
        let (fd, gb) = (&self.fd, &mut self.gb);
        let order = gb.get(fd, 5) + 1;
        let scaling = gb.get(fd, 4);
        let intbits = gb.get(fd, 3) + 1;
        for _ in 0..self.nch * order as usize { gb.sget(fd, scaling + intbits); }
    }

    fn clear_codec_buffers(&mut self) {
        self.ac_coefs = [0; 16];
        self.ac_prev = [[0; 16]; MAX_CH];
        self.mc_coefs.fill(0);
        self.mc_cur = [0; MAX_CH * MAX_CH];
        self.mc_prev.fill(0);
        self.mc_upd.fill(0);
        for c in 0..self.nch {
            for i in 0..self.ttl[c] { self.lms[c * 9 + i].clear(); }
            self.ave_sum[c] = 0;
        }
    }

    fn reset_codec(&mut self) {
        self.mc_recent = self.mc_order * self.nch;
        for c in 0..self.nch {
            for i in 0..self.ttl[c] {
                let f = &mut self.lms[c * 9 + i];
                f.recent = f.order;
            }
            self.ch[c].transient_counter = self.spf as i32;
        }
    }

    // ---------- residues and the inverse filters

    fn decode_channel_residues(&mut self, ch: usize, tile: usize) {
        let (fd, gb) = (&self.fd, &mut self.gb);
        let res = &mut self.res[ch * BLOCK_MAX..(ch + 1) * BLOCK_MAX];
        if gb.get1(fd) {
            gb.get(fd, ilog2(tile as u32)); // transient position
            let c = &mut self.ch[ch];
            c.transient_counter = c.transient_counter.max(self.spf as i32 / 2);
        }
        let ms = self.movave;
        let mut ave = self.ave_sum[ch];
        let mut i = 0;
        if self.seekable_tile {
            let mean = gb.get(fd, self.bps);
            ave = mean.wrapping_shl(ms + 1);
            res[0] = gb.sget(fd, if self.do_icd { self.bps + 1 } else { self.bps });
            i = 1;
        }
        'samples: while i < tile {
            // unary quotient; running into the end of the data stops the tile
            let mut quo: u32 = 0;
            loop {
                let avail = gb.left();
                let k = gb.show(fd, 32).leading_ones();
                if avail <= 0 {
                    gb.skip(1);
                    if k > 0 { break 'samples; }
                    break;
                }
                if k as isize >= avail {
                    gb.skip(avail as usize);
                    break 'samples;
                }
                gb.skip(k as usize);
                quo += k;
                if k < 32 {
                    gb.skip(1);
                    break;
                }
            }
            if quo >= 32 {
                let n = gb.get(fd, 5) + 1;
                quo = quo.wrapping_add(gb.get(fd, n));
            }
            let mean = ave.wrapping_add(1 << ms) >> (ms + 1);
            let residue = if mean <= 1 {
                quo
            } else {
                let rb = ilog2((mean - 1) << 1);
                let rem = gb.get(fd, rb);
                quo.wrapping_shl(rb).wrapping_add(rem)
            };
            ave = residue.wrapping_add(ave).wrapping_sub(ave >> ms);
            res[i] = ((residue >> 1) ^ 0u32.wrapping_sub(residue & 1)) as i32;
            i += 1;
        }
        self.ave_sum[ch] = ave;
    }

    fn use_high_update_speed(&mut self, ch: usize) {
        if self.speed[ch] != 16 {
            for i in 0..self.ttl[ch] {
                let f = &mut self.lms[ch * 9 + i];
                let (o, r) = (f.order.min(MAX_ORDER), if self.v3rtm { f.recent.min(MAX_ORDER) } else { 0 });
                for u in &mut f.upd[r..r + o] { *u = u.wrapping_mul(2); }
            }
        }
        self.speed[ch] = 16;
    }

    fn use_normal_update_speed(&mut self, ch: usize) {
        if self.speed[ch] != 8 {
            for i in 0..self.ttl[ch] {
                let f = &mut self.lms[ch * 9 + i];
                let (o, r) = (f.order.min(MAX_ORDER), if self.v3rtm { f.recent.min(MAX_ORDER) } else { 0 });
                for u in &mut f.upd[r..r + o] { *u /= 2; }
            }
        }
        self.speed[ch] = 8;
    }

    /// The CDLMS cascade, last stage first, over the tile's residues of one channel.
    fn revert_cdlms(&mut self, ch: usize, n: usize) {
        let wide = self.bps > 16;
        let range = 1i32 << (self.bps - 1);
        let speed = self.speed[ch];
        let avx2 = self.avx2;
        let res = &mut self.res[ch * BLOCK_MAX..ch * BLOCK_MAX + n];
        for i in (0..self.ttl[ch]).rev() {
            let f = &mut self.lms[ch * 9 + i];
            let order = f.order;
            if order == 0 || order > MAX_ORDER || f.recent > order { continue; }
            let len = if wide { (order + 7) & !7 } else { (order + 15) & !15 };
            let mut st = Stage { coefs: &mut f.coefs, upd: &mut f.upd, recent: &mut f.recent, zero_from: &mut f.zero_from, order, scaling: f.scaling, len, range, speed };
            if wide { lms_stage(avx2, &mut st, &mut f.prev32, res) } else { lms_stage(avx2, &mut st, &mut f.prev16, res) }
        }
    }

    /// The multichannel LMS filter across all channels, sample by sample.
    fn revert_mclms(&mut self, n: usize) {
        match self.nch {
            1 => self.mclms::<1>(n),
            2 => self.mclms::<2>(n),
            3 => self.mclms::<3>(n),
            4 => self.mclms::<4>(n),
            5 => self.mclms::<5>(n),
            6 => self.mclms::<6>(n),
            7 => self.mclms::<7>(n),
            _ => self.mclms::<8>(n),
        }
    }

    /// The MCLMS filter for N channels (N known when compiling, so the per-channel loops unroll).
    fn mclms<const N: usize>(&mut self, n: usize) {
        let on = self.mc_order * N;
        if on == 0 || on > MAX_CH * 32 || self.nch != N { return; }
        let range = 1i32 << (self.bps - 1);
        let round = ((1u32 << self.mc_scaling) >> 1) as i32;
        let sc = self.mc_scaling;
        let coded = self.coded;
        let coefs = &mut self.mc_coefs[..on * N];
        let cur = &mut self.mc_cur;
        let prev = &mut self.mc_prev[..];
        let upd = &mut self.mc_upd[..];
        let (res, _) = self.res.split_at_mut(N * BLOCK_MAX);
        let mut recent = self.mc_recent;
        if recent < N || recent > MC_RING || recent % N != 0 { recent = on; }
        for icoef in 0..n {
            let mut x = [0i32; N];
            for c in 0..N { x[c] = res[c * BLOCK_MAX + icoef]; }
            // predict each channel from the history of all and the channels before it in this sample
            let mut pred = [0i32; N];
            let pv = &prev[recent..recent + on];
            for ich in 0..N {
                if !coded[ich] { continue; }
                let mut p = mc_dot(pv, &coefs[on * ich..on * ich + on]);
                for i in 0..ich { p = p.wrapping_add(x[i].wrapping_mul(cur[i + N * ich] as i32)); }
                p = p.wrapping_add(round) >> sc;
                pred[ich] = p;
                x[ich] = x[ich].wrapping_add(p);
            }
            // adapt by the sign of each prediction's error
            let up = &upd[recent..recent + on];
            for ich in 0..N {
                let e = x[ich].wrapping_sub(pred[ich]);
                if e == 0 { continue; }
                let co = &mut coefs[ich * on..ich * on + on];
                if e > 0 {
                    mc_add(co, up);
                    for j in 0..ich { let c = &mut cur[ich * N + j]; *c = c.wrapping_add(sign(x[j]) as i16); }
                } else {
                    mc_sub(co, up);
                    for j in 0..ich { let c = &mut cur[ich * N + j]; *c = c.wrapping_sub(sign(x[j]) as i16); }
                }
            }
            for ich in (0..N).rev() {
                recent -= 1;
                prev[recent] = x[ich].clamp(-range, range - 1);
                upd[recent] = sign(x[ich]);
            }
            if recent == 0 {
                prev.copy_within(0..on, MC_RING);
                upd.copy_within(0..on, MC_RING);
                recent = MC_RING;
            }
            for c in 0..N { res[c * BLOCK_MAX + icoef] = x[c]; }
        }
        self.mc_recent = recent;
    }

    fn revert_inter_ch_decorr(&mut self, n: usize) {
        if self.nch != 2 || !(self.coded[0] || self.coded[1]) { return; }
        let (a, b) = self.res.split_at_mut(BLOCK_MAX);
        for i in 0..n {
            a[i] = a[i].wrapping_sub(b[i] >> 1);
            b[i] = b[i].wrapping_add(a[i]);
        }
    }

    fn revert_acfilter(&mut self, n: usize) {
        let order = self.ac_order;
        let sc = self.ac_scaling;
        let co = self.ac_coefs;
        for ich in 0..self.nch {
            let prev = &mut self.ac_prev[ich];
            let res = &mut self.res[ich * BLOCK_MAX..(ich + 1) * BLOCK_MAX];
            for i in 0..order {
                let mut p = 0i32;
                for j in 0..order {
                    let x = if i <= j { prev[j - i] } else { res[i - j - 1] };
                    p = p.wrapping_add((co[j] as i32).wrapping_mul(x));
                }
                res[i] = res[i].wrapping_add(p >> sc);
            }
            for i in order..n {
                let mut p = 0i32;
                for j in 0..order { p = p.wrapping_add(res[i - j - 1].wrapping_mul(co[j] as i32)); }
                res[i] = res[i].wrapping_add(p >> sc);
            }
            for j in (0..order).rev() {
                prev[j] = if n <= j { prev[j - n] } else { res[n - j - 1] };
            }
        }
    }

    /// One subframe (tile): its parameters (on a seekable tile), the residues of every channel, the filters, and
    /// the samples of the channels it covers. < 0 on an error.
    fn decode_subframe(&mut self) -> i32 {
        let nch = self.nch;
        let mut offset = self.spf;
        let mut sl = self.spf;
        let mut total = (self.spf * nch) as isize;
        for i in 0..nch {
            let c = &self.ch[i];
            if offset > c.decoded {
                offset = c.decoded;
                sl = c.subframe_len[c.cur_subframe.min(MAX_SUBFRAMES)];
            }
        }
        self.nsub = 0;
        for i in 0..nch {
            let c = &mut self.ch[i];
            let cs = c.cur_subframe.min(MAX_SUBFRAMES);
            total -= c.decoded as isize;
            if offset == c.decoded && sl == c.subframe_len[cs] {
                total -= c.subframe_len[cs] as isize;
                c.decoded += c.subframe_len[cs];
                self.sub_ch[self.nsub] = i;
                self.nsub += 1;
            }
        }
        if total == 0 { self.parsed_all = true; }

        self.seekable_tile = self.gb.get1(&self.fd);
        if self.seekable_tile {
            self.clear_codec_buffers();
            if self.gb.get1(&self.fd) { return -1; } // arithmetic coding: never seen
            self.do_ac = self.gb.get1(&self.fd);
            self.do_icd = self.gb.get1(&self.fd);
            self.do_mclms = self.gb.get1(&self.fd);
            if self.do_ac { self.decode_ac_filter(); }
            if self.do_mclms { self.decode_mclms(); }
            if !self.decode_cdlms() { return -1; }
            self.movave = self.gb.get(&self.fd, 3);
            self.quant = self.gb.get(&self.fd, 8) as i32 + 1;
            self.reset_codec();
        }
        let raw = self.gb.get1(&self.fd);
        if self.frame_sync.is_none() && (self.seekable_tile || !raw) { self.frame_sync = Some(self.seekable_tile); }
        if !raw && self.lms[0].order == 0 {
            // waiting for a seekable tile
            self.nb = 0;
            return -1;
        }
        self.coded = [true; MAX_CH];
        if !raw {
            for i in 0..nch { self.coded[i] = self.gb.get1(&self.fd); }
            if self.v3rtm && self.gb.get1(&self.fd) { self.decode_lpc(); }
        }
        if self.gb.left() < 1 { return -1; }
        let pad = if self.gb.get1(&self.fd) { self.gb.get(&self.fd, 5) } else { 0 };
        if raw {
            if self.bps <= pad { return -1; }
            let bits = self.bps - pad;
            for i in 0..nch {
                for j in 0..sl { self.res[i * BLOCK_MAX + j] = self.gb.sget(&self.fd, bits); }
            }
        } else {
            if self.bps < pad { return -1; }
            for i in 0..nch {
                if self.coded[i] {
                    self.decode_channel_residues(i, sl);
                    if self.parse_only { continue; }
                    if self.seekable_tile { self.use_high_update_speed(i) } else { self.use_normal_update_speed(i) }
                    self.revert_cdlms(i, sl);
                } else {
                    self.res[i * BLOCK_MAX..i * BLOCK_MAX + sl].fill(0);
                }
            }
            if self.parse_only { return self.next_subframe(); }
            if self.do_mclms { self.revert_mclms(sl); }
            if self.do_icd { self.revert_inter_ch_decorr(sl); }
            if self.do_ac { self.revert_acfilter(sl); }
            if self.quant != 1 {
                let q = self.quant;
                for i in 0..nch {
                    for r in &mut self.res[i * BLOCK_MAX..i * BLOCK_MAX + sl] { *r = r.wrapping_mul(q); }
                }
            }
        }
        if self.parse_only { return self.next_subframe(); }
        // the samples of the channels in this subframe
        for k in 0..self.nsub {
            let c = self.sub_ch[k];
            let len = self.ch[c].subframe_len[self.ch[c].cur_subframe.min(MAX_SUBFRAMES)];
            let base = c * BLOCK_MAX;
            for j in 0..len {
                let p = self.opos[c];
                if p >= BLOCK_MAX { break; }
                let r = self.res[base + j];
                self.out[base + p] = if self.bps == 16 {
                    ((r as i16 as i32).wrapping_shl(pad)) as i16 as i32
                } else {
                    // a 24-bit sample: the reference keeps it in the top of 32 bits
                    (r.wrapping_mul(256u32.wrapping_shl(pad) as i32)) >> 8
                };
                self.opos[c] = p + 1;
            }
        }
        self.next_subframe()
    }

    /// The channels of the subframe just decoded move on to their next one.
    fn next_subframe(&mut self) -> i32 {
        for k in 0..self.nsub {
            let c = &mut self.ch[self.sub_ch[k]];
            if c.cur_subframe >= c.num_subframes { return -1; }
            c.cur_subframe += 1;
        }
        0
    }
}

// =====================================================================================================================
// The stream (decoder over the demuxer), seeking, the exact length, and the format entry points
// =====================================================================================================================

struct WmaLossless {
    rd: AsfReader,
    dec: Box<Wmall>,
    rate: u32,
    nch: usize,
    bps: u32,
    obj: Vec<u8>,
    obj_pos: usize,
    have_obj: bool,
    /// Media objects fed since the start (or the last restart), and the recent ones' timestamps.
    objects: u64,
    obj_pts: std::collections::VecDeque<(u64, u32)>,
    last_frame_obj: u64,
    stall: u32,
    draining: bool,
    done: bool,
    /// Frames to drop before the first one handed out (seeking), and samples already decoded for the next read.
    skip: u64,
    pending: Vec<f32>,
}

enum Step {
    Frame,
    Nothing,
    End,
}

impl WmaLossless {
    fn new(rd: AsfReader, parse_only: bool) -> Result<Self, String> {
        let mut dec = Wmall::new(&rd.asf.audio)?;
        dec.parse_only = parse_only;
        let (rate, nch, bps) = (rd.asf.audio.rate, dec.nch, dec.bps);
        Ok(WmaLossless { rd, dec, rate, nch, bps, obj: Vec::new(), obj_pos: 0, have_obj: false, objects: 0, obj_pts: Default::default(), last_frame_obj: u64::MAX, stall: 0, draining: false, done: false, skip: 0, pending: Vec::new() })
    }

    /// Starts over at data packet `packet` with a fresh decoder.
    fn restart(&mut self, packet: u64) -> Result<(), String> {
        let parse_only = self.dec.parse_only;
        self.dec = Wmall::new(&self.rd.asf.audio)?;
        self.dec.parse_only = parse_only;
        self.rd.seek_packet(packet);
        self.have_obj = false;
        self.objects = 0;
        self.obj_pts.clear();
        self.last_frame_obj = u64::MAX;
        self.stall = 0;
        self.draining = false;
        self.done = false;
        self.skip = 0;
        self.pending.clear();
        Ok(())
    }

    /// One decode step: feeds the decoder the rest of the current media object (fetching the next when it's used
    /// up), or drains it at the end.
    fn step(&mut self) -> Step {
        if self.done { return Step::End; }
        if self.draining {
            let before = self.dec.gb.pos;
            let (_, got) = self.dec.decode_packet(&[]);
            if got && self.dec.gb.pos != before { return Step::Frame; }
            self.done = true;
            return Step::End;
        }
        if !self.have_obj {
            match self.rd.next_object() {
                Some(o) => {
                    self.obj = o.data;
                    self.obj_pos = 0;
                    self.have_obj = true;
                    self.dec.cur_obj = self.objects;
                    if self.obj_pts.len() >= 256 { self.obj_pts.pop_front(); }
                    self.obj_pts.push_back((self.objects, o.pts));
                    self.objects += 1;
                    self.stall = 0;
                }
                None => {
                    self.draining = true;
                    return Step::Nothing;
                }
            }
        }
        let rest = &self.obj[self.obj_pos..];
        let (ret, got) = self.dec.decode_packet(rest);
        if ret < 0 || ret as usize >= rest.len() {
            self.have_obj = false;
        } else {
            self.obj_pos += ret as usize;
            if ret == 0 && !got {
                // the reference loops like this only while it makes progress; never forever
                self.stall += 1;
                if self.stall > 64 { self.have_obj = false; }
            } else {
                self.stall = 0;
            }
        }
        if got { Step::Frame } else { Step::Nothing }
    }

    /// After a frame: whether decoding can start here (its state doesn't reach back, and it is its object's first
    /// frame), and if so its index in the stream.
    fn sync_point(&mut self) -> Option<u64> {
        let first = self.dec.frame_obj != self.last_frame_obj;
        self.last_frame_obj = self.dec.frame_obj;
        if !first || self.dec.frame_sync != Some(true) || !self.dec.frame_ok { return None; }
        let fo = self.dec.frame_obj;
        let pts = self.obj_pts.iter().find(|e| e.0 == fo)?.1;
        Some(pts_frame(&self.rd.asf, pts, self.dec.spf))
    }

    /// Decodes on to the first frame decoding can start from; its index (the frame stays in the decoder).
    fn sync(&mut self) -> Option<u64> {
        for _ in 0..1 << 22 {
            match self.step() {
                Step::Frame => {
                    if let Some(k) = self.sync_point() { return Some(k); }
                }
                Step::Nothing => {
                    if self.objects > 256 { return None; }
                }
                Step::End => return None,
            }
        }
        None
    }

    /// The decoded frame's samples (after any frames still to skip) onto `out`, interleaved.
    fn emit(&mut self, out: &mut Vec<f32>) -> usize {
        let n = (self.dec.nb.max(0) as usize).min(BLOCK_MAX);
        let drop = (self.skip.min(n as u64)) as usize;
        self.skip -= drop as u64;
        let scale = 1.0 / (1u32 << (self.bps - 1)) as f32;
        let base = out.len();
        out.reserve((n - drop) * self.nch);
        for j in drop..n {
            for c in 0..self.nch { out.push(self.dec.out[c * BLOCK_MAX + j] as f32 * scale); }
        }
        (out.len() - base) / self.nch.max(1)
    }
}

impl Stream for WmaLossless {
    fn rate(&self) -> u32 { self.rate }
    fn channels(&self) -> u16 { self.nch as u16 }
    fn bits(&self) -> u16 { self.bps as u16 }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        let mut frames = self.pending.len() / self.nch.max(1);
        out.append(&mut self.pending);
        // whole frames until ~16k frames would be passed, stopping early only at the end
        for _ in 0..1 << 22 {
            if frames > 0 && frames + self.dec.spf > 16384 { return true; }
            match self.step() {
                Step::Frame => frames += self.emit(out),
                Step::Nothing => {}
                Step::End => return frames > 0,
            }
        }
        frames > 0
    }
}

/// Where a media object's first frame starts (in samples), from its timestamp (ms, the preroll included): the
/// encoders stamp each packet with its first frame's start, truncated to the ms, so the nearest frame boundary is it.
fn pts_frame(a: &Asf, pts: u32, spf: usize) -> u64 {
    let t = (pts as u64).saturating_sub(a.preroll_ms) as u128;
    let unit = 1000 * spf as u128;
    ((t * a.audio.rate as u128 * 2 + unit) / (2 * unit) * spf as u128).min(u64::MAX as u128 / 2) as u64
}

/// Packet `n`'s first frame (by its timestamp) and whether a decode can start in it (the WMA packet header's
/// seekable flag).
fn packet_frame(rd: &mut AsfReader, n: u64, spf: usize) -> Option<(u64, bool)> {
    let (pts, b0) = rd.packet_start(n)?;
    Some((pts_frame(&rd.asf, pts, spf), b0 & 0x08 != 0))
}

/// The latest packet before `bound` with a seekable frame whose first frame is at or before `want`: the index (or
/// a bisection over the timestamps) gives a first guess, then a short walk settles it.
fn locate(rd: &mut AsfReader, want: u64, bound: u64, spf: usize) -> Option<u64> {
    let bound = bound.min(rd.asf.packets);
    if bound == 0 { return None; }
    let rate = rd.asf.audio.rate as u64;
    let le = |rd: &mut AsfReader, p: u64| -> Option<bool> { packet_frame(rd, p, spf).map(|(k, _)| k <= want) };
    let mut p = if want == u64::MAX {
        bound - 1
    } else if !rd.asf.index.is_empty() && rd.asf.index_ms > 0 {
        let ms = want.saturating_mul(1000) / rate.max(1);
        let i = ((ms + rd.asf.preroll_ms) / rd.asf.index_ms).min(rd.asf.index.len() as u64 - 1) as usize;
        // one entry back: the index may count from the preroll or not
        (rd.asf.index[i.saturating_sub(1)] as u64).min(bound - 1)
    } else {
        // the last packet whose first frame is at or before `want`
        let (mut lo, mut hi) = (0u64, bound);
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            let mut v = None;
            for q in mid..(mid + 8).min(hi) {
                if let Some(x) = le(rd, q) { v = Some(x); break; }
            }
            if v.unwrap_or(false) { lo = mid } else { hi = mid }
        }
        lo
    };
    // forward while the next packets still start at or before `want`
    for _ in 0..512 {
        if p + 1 >= bound || le(rd, p + 1) != Some(true) { break; }
        p += 1;
    }
    // back to a packet a decode can start from
    for _ in 0..4096 {
        if let Some((k, seekable)) = packet_frame(rd, p, spf) {
            if seekable && k <= want { return Some(p); }
        }
        if p == 0 { return None; }
        p -= 1;
    }
    None
}

/// A WMA file's headers, with the lossy/lossless verdict.
fn read_headers(path: &Path, art: bool) -> Result<Asf, String> {
    let a = asf_read(path, art)?;
    if a.audio.encrypted { return Err("protected (DRM) WMA isn't supported".into()); }
    match a.audio.format_tag {
        TAG_WMA_LOSSLESS => Ok(a),
        TAG_WMA_V1 | TAG_WMA_V2 | TAG_WMA_PRO | TAG_WMA_VOICE => Err("WMA (lossy) isn't supported yet".into()),
        t => Err(format!("unsupported ASF audio codec 0x{t:04X}")),
    }
}

/// Frames by the header's play duration less the preroll (ms precision only).
fn header_frames(a: &Asf) -> u64 {
    let d = a.play_100ns.saturating_sub(a.preroll_ms * 10_000);
    ((d as u128 * a.audio.rate as u128 + 5_000_000) / 10_000_000) as u64
}

/// The exact number of frames: the last ones are counted from the last packet a decode can start from (parsing
/// only, no filtering); every frame is counted when the timestamps can't be trusted.
fn exact_frames(path: &Path, a: &Asf) -> Result<u64, String> {
    let mut s = WmaLossless::new(AsfReader::new(path, a.clone())?, true)?;
    let spf = s.dec.spf;
    let guess = header_frames(a);
    let count = |s: &mut WmaLossless| -> u64 {
        let mut n = 0u64;
        for _ in 0..1u64 << 40 {
            match s.step() {
                Step::Frame => n += s.dec.nb.max(0) as u64,
                Step::Nothing => {}
                Step::End => break,
            }
        }
        n
    };
    let end = a.packets + (a.tail > 0) as u64;
    if let Some(p) = locate(&mut s.rd, u64::MAX, end, spf) {
        s.restart(p)?;
        if let Some(k) = s.sync() {
            let n = k + s.dec.nb.max(0) as u64 + count(&mut s);
            // the header's duration is only to the ms; far off means the timestamps are off
            let tol = (a.audio.rate as u64 / 5).max(4 * spf as u64);
            if n.abs_diff(guess) <= tol { return Ok(n); }
        }
    }
    s.restart(0)?;
    Ok(count(&mut s))
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let a = read_headers(path, false)?;
    let rate = a.audio.rate;
    let mut s = WmaLossless::new(AsfReader::new(path, a.clone())?, false)?;
    if !(at > 0.0) { return Ok((Box::new(s), 0)); }
    let total = exact_frames(path, &a)?;
    let want = ((at * rate as f64).round() as u64).min(total);
    let spf = s.dec.spf;
    let mut bound = a.packets + (a.tail > 0) as u64;
    for _ in 0..4 {
        let Some(p) = locate(&mut s.rd, want, bound, spf) else { break };
        s.restart(p)?;
        match s.sync() {
            Some(k) if k <= want => {
                s.skip = want - k;
                let mut first = Vec::new();
                s.emit(&mut first);
                s.pending = first;
                return Ok((Box::new(s), want));
            }
            // the timestamps disagree with the frames: start further back
            _ => bound = p,
        }
    }
    // no place to start from: decode from the start and drop what comes before
    s.restart(0)?;
    s.skip = want;
    Ok((Box::new(s), want))
}

pub fn probe(path: &Path) -> Option<Info> {
    let a = asf_read(path, true).ok()?;
    let mut i = a.info.clone();
    if a.audio.rate == 0 { return Some(i); }
    let frames = if a.audio.format_tag == TAG_WMA_LOSSLESS && !a.audio.encrypted {
        exact_frames(path, &a).unwrap_or_else(|_| header_frames(&a))
    } else {
        header_frames(&a)
    };
    i.secs = frames as f64 / a.audio.rate as f64;
    Some(i)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guid_layout() {
        // 75B22630-668E-11CF-A6D9-00AA0062CE6C on disk
        assert_eq!(G_HEADER[..4], [0x30, 0x26, 0xB2, 0x75]);
        assert_eq!(G_HEADER[4..8], [0x8E, 0x66, 0xCF, 0x11]);
    }

    #[test]
    fn bits_roundtrip() {
        let mut d = vec![0u8; 16];
        let mut pb = 3;
        put_bits(&mut d, &mut pb, 13, 0x1ABC);
        let mut r = Br { pos: 3, size: 128 };
        assert_eq!(r.get(&d, 13), 0x1ABC);
        let src = [0xDE, 0xAD, 0xBE, 0xEF];
        let mut pb = 5;
        copy_bits(&mut d, &mut pb, &src, 0, 27);
        let mut r = Br { pos: 5, size: 128 };
        assert_eq!(r.get(&d, 27), 0xDEADBEEF >> 5);
    }

    #[test]
    fn garbage_never_panics() {
        let mut seed = 0x1234_5678u32;
        let mut rnd = || { seed ^= seed << 13; seed ^= seed >> 17; seed ^= seed << 5; seed };
        let au = AsfAudio { format_tag: TAG_WMA_LOSSLESS, channels: 2, rate: 44100, block_align: 2048, extra: vec![16, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xE0, 0, 0, 0], ..Default::default() };
        let mut d = Wmall::new(&au).unwrap();
        for _ in 0..300 {
            let pkt: Vec<u8> = (0..2048).map(|_| rnd() as u8).collect();
            let mut pos = 0;
            for _ in 0..200 {
                let (r, _) = d.decode_packet(&pkt[pos..]);
                if r < 0 || pos + r as usize >= pkt.len() { break; }
                pos += r as usize;
            }
        }
    }
}
