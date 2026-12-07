//! The PSF container as GSF uses it (version byte $22): "PSF", the version, the reserved area's size (unused by GSF),
//! the compressed program's size and CRC-32, the reserved area, the program (zlib), then an optional "[TAG]" section of
//! "name=value" lines (a name repeated continues its value on a new line; names are case-insensitive; text is UTF-8
//! when the file says utf8=1 or when it parses as UTF-8, else Shift-JIS when it parses as that, else Latin-1).
//!
//! The GSF program: entry point, load offset, size (32-bit little-endian each), then the data, placed at the load
//! offset within the 32 MiB cartridge space ($08000000) or, for a multiboot image (entry in $02xxxxxx), EWRAM.
//!
//! Libraries (.minigsf + .gsflib): the order psflib (foobar2000's foo_psf, lazygsf) and the PSF spec use: the file
//! named by `_lib` (recursively), then the file's own program over it, then `_lib2`, `_lib3`, … in turn (recursively).
//! The entry point is the first program's (the deepest `_lib`'s). Library paths are relative to the file naming them.
//! The CRC isn't checked (a damaged program fails in zlib, or plays what it holds).
use super::{inflate, sjis};
use std::path::Path;

pub const VERSION: u8 = 0x22;
/// The cartridge space a program can fill.
pub const SPACE: usize = 0x200_0000;
/// The most a file may be (a whole 32 MiB ROM compresses to less).
const MAX_FILE: u64 = 64 << 20;
const MAX_TAGS: u64 = 1 << 20;
/// How deep `_lib`s may nest (more is a loop).
const MAX_DEPTH: u32 = 10;

#[derive(Default, Debug, Clone)]
pub struct Tags(Vec<(String, String)>);

impl Tags {
    pub fn get(&self, key: &str) -> Option<&str> { self.0.iter().find(|t| t.0 == key).map(|t| t.1.as_str()) }
    pub fn iter(&self) -> impl Iterator<Item = &(String, String)> { self.0.iter() }
}

/// The memory a GSF (and its libraries) fills: the entry point and the cartridge-space bytes.
pub struct Image {
    pub entry: u32,
    pub data: Vec<u8>,
}

/// The program's position and the tag section's: (program start, program length), checked against the file.
fn layout(head: &[u8], len: u64) -> Result<(u64, u64), String> {
    if head.len() < 16 || &head[0..3] != b"PSF" { return Err("not a PSF file".into()); }
    if head[3] != VERSION { return Err(format!("not a GSF (PSF version ${:02X})", head[3])); }
    let reserved = u32::from_le_bytes(head[4..8].try_into().unwrap()) as u64;
    let program = u32::from_le_bytes(head[8..12].try_into().unwrap()) as u64;
    if 16 + reserved + program > len { return Err("GSF file truncated".into()); }
    Ok((16 + reserved, program))
}

fn unzlib(d: &[u8]) -> Result<Vec<u8>, String> {
    if d.len() < 2 || d[0] & 15 != 8 || (d[0] as u32 * 256 + d[1] as u32) % 31 != 0 || d[1] & 0x20 != 0 { return Err("GSF program isn't zlib".into()); }
    let out = inflate::inflate(&d[2..], SPACE + 12);
    if out.len() < 12 { return Err("GSF program damaged".into()); }
    Ok(out)
}

/// A tag value's bytes as text (see the top).
fn text(b: &[u8], utf8: bool) -> String {
    static SJIS: std::sync::OnceLock<Vec<char>> = std::sync::OnceLock::new();
    if utf8 { return String::from_utf8_lossy(b).into_owned(); }
    if let Ok(s) = std::str::from_utf8(b) { return s.to_string(); }
    let mut s = String::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        match c {
            0x00..=0x7F => s.push(c as char),
            0xA1..=0xDF => s.push(char::from_u32(0xFF61 + (c - 0xA1) as u32).unwrap_or('\u{FFFD}')),
            0x81..=0x9F | 0xE0..=0xFC if i + 1 < b.len() && matches!(b[i + 1], 0x40..=0x7E | 0x80..=0xFC) => {
                let lead = if c < 0xA0 { c - 0x81 } else { c - 0xE0 + 31 } as usize;
                let t = b[i + 1];
                let trail = if t < 0x7F { t - 0x40 } else { t - 0x80 + 63 } as usize;
                let table = SJIS.get_or_init(|| sjis::TABLE.chars().collect());
                s.push(table.get(lead * 188 + trail).copied().unwrap_or('\u{FFFD}'));
                i += 1;
            }
            _ => return b.iter().map(|&c| c as char).collect(),
        }
        i += 1;
    }
    s
}

fn trim(b: &[u8]) -> &[u8] {
    let s = b.iter().position(|&c| c > b' ').unwrap_or(b.len());
    let e = b.iter().rposition(|&c| c > b' ').map_or(s, |e| e + 1);
    &b[s..e]
}

/// The tag section (what follows the program), "[TAG]" and its lines.
pub fn parse_tags(b: &[u8]) -> Tags {
    let mut t = Tags::default();
    let Some(body) = b.strip_prefix(b"[TAG]") else { return t };
    let lines: Vec<(&[u8], &[u8])> = body.split(|&c| c == b'\n').filter_map(|l| {
        let eq = l.iter().position(|&c| c == b'=')?;
        let name = trim(&l[..eq]);
        if name.is_empty() { None } else { Some((name, trim(&l[eq + 1..]))) }
    }).collect();
    let utf8 = lines.iter().any(|(n, v)| n.eq_ignore_ascii_case(b"utf8") && *v == b"1");
    for (n, v) in lines {
        let name = String::from_utf8_lossy(n).to_ascii_lowercase();
        let value = text(v, utf8);
        match t.0.iter_mut().find(|e| e.0 == name) {
            Some(e) => { e.1.push('\n'); e.1.push_str(&value); }
            None => t.0.push((name, value)),
        }
    }
    t
}

/// A file's tags, reading only its header and tag section.
pub fn read_tags(path: &Path) -> Result<Tags, String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    let mut head = [0u8; 16];
    f.read_exact(&mut head).map_err(|_| "not a PSF file".to_string())?;
    let (start, n) = layout(&head, len)?;
    f.seek(SeekFrom::Start(start + n)).map_err(|e| e.to_string())?;
    let mut rest = Vec::new();
    f.take(MAX_TAGS).read_to_end(&mut rest).map_err(|e| e.to_string())?;
    Ok(parse_tags(&rest))
}

/// "[[h:]m:]s[.frac]" (a comma works as the decimal point) → seconds.
pub fn parse_time(s: &str) -> Option<f64> {
    let s = s.trim().replace(',', ".");
    if s.is_empty() { return None; }
    let mut t = 0.0;
    for part in s.split(':') {
        let v: f64 = part.trim().parse().ok()?;
        if !(v >= 0.0) || !v.is_finite() { return None; }
        t = t * 60.0 + v;
    }
    Some(t)
}

/// A GSF with its libraries loaded: the memory image and the file's own tags.
pub fn load(path: &Path) -> Result<(Image, Tags), String> {
    let mut img = Image { entry: 0, data: Vec::new() };
    let mut entry = None;
    let tags = load_into(path, &mut img, &mut entry, 0)?;
    img.entry = entry.ok_or("GSF without a program")?;
    Ok((img, tags))
}

fn load_into(path: &Path, img: &mut Image, entry: &mut Option<u32>, depth: u32) -> Result<Tags, String> {
    if depth > MAX_DEPTH { return Err("GSF libraries nest too deep".into()); }
    let len = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?.len();
    if len > MAX_FILE { return Err("GSF file too large".into()); }
    let b = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let (start, n) = layout(&b, len)?;
    let (start, end) = (start as usize, (start + n) as usize);
    let tags = parse_tags(&b[end..]);
    let dir = path.parent().unwrap_or(Path::new(""));
    if let Some(lib) = tags.get("_lib") { load_into(&dir.join(lib), img, entry, depth + 1)?; }
    if n > 0 { place(img, entry, &unzlib(&b[start..end])?); }
    for k in 2.. {
        let Some(lib) = tags.get(&format!("_lib{k}")) else { break };
        load_into(&dir.join(lib), img, entry, depth + 1)?;
    }
    Ok(tags)
}

/// A program's data into the image.
fn place(img: &mut Image, entry: &mut Option<u32>, p: &[u8]) {
    let word = |i: usize| u32::from_le_bytes(p[i..i + 4].try_into().unwrap());
    let (e, offset, size) = (word(0), word(4), word(8) as usize);
    entry.get_or_insert(e);
    let data = &p[12..];
    let at = (offset as usize) & (SPACE - 1);
    let n = if size == 0 { data.len() } else { size.min(data.len()) }.min(SPACE - at);
    if img.data.len() < at + n { img.data.resize(at + n, 0); }
    img.data[at..at + n].copy_from_slice(&data[..n]);
}
