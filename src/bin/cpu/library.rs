//! The music library: a SQLite database (tools/libdb.py writes it) that the UI reads one screenful at a time.
//! Scales to ~10M tracks: every list on screen is fetched by rank with an index lookup (ids and rank columns follow
//! the display orders), search uses FTS5 trigram indexes, a search's matches live in temp tables, and only the rows
//! being drawn are kept in memory (small caches, cleared when they grow).
use rusqlite::{params, Connection, OptionalExtension};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

#[allow(dead_code)] // section and n_tracks: for the scanner and future views
pub struct AlbumRow { pub title: String, pub artist: String, pub year: String, pub section: u64, pub cover: Option<u64>, pub n_tracks: u64, pub multi_disc: bool }
#[allow(dead_code)]
/// Songs opened from outside the music folders: they play like the library's own but live only in memory (never in the
/// database), numbered from OUTSIDE up so no library number is ever one of theirs. Each folder they're in is an album.
pub const OUTSIDE: u64 = 1 << 62;
pub fn is_outside(id: u64) -> bool { id & OUTSIDE != 0 }
#[derive(Default)]
pub struct Outside { tracks: Vec<(PathBuf, Rc<TrackRow>)>, by_path: HashMap<PathBuf, usize>, albums: Vec<(PathBuf, Rc<AlbumRow>)>, marks: HashMap<u64, (bool, u8)>, unread: Vec<u64> }

pub struct TrackRow { pub album: u64, pub no: u16, pub title: String, pub artist: String, pub secs: f32, pub format: String }
/// A folder of the library's real folder tree (folder 0 is the root). cover_album: the first album with art inside it.
#[allow(dead_code)]
pub struct FolderRow { pub parent: Option<u64>, pub name: String, pub n_folders: u64, pub n_tracks: u64, pub n_all: u64, pub cover_album: Option<u64> }
#[allow(dead_code)] // cover: the scanner still writes it
#[allow(dead_code)]
pub struct ArtistRow { pub name: String, pub n_albums: u64, pub n_tracks: u64, pub secs: u64, pub cover: Option<u64>, pub pic: bool, pub backdrop: bool, pub years: String, pub bio: String }

/// The lists the UI shows. Each has a length and is read by rank ranges.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum List { Albums, Section(u64), Artists, Tracks, ArtistAlbums(u64), #[allow(dead_code)] ArtistTracks(u64), Folders(u64), FolderFiles(u64), Genres, GenreAlbums(u64), Home(Shelf, u64) }
/// Home's rows of albums (List::Home also gives how many it shows at most).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Shelf { Added, Played, Most }

/// Where Auto DJ picks from (main.rs Dj, as the library answers it).
pub enum DjFrom<'a> { Similar(u64), Library, Genre(&'a str), Search(&'a str) }
/// A song Auto DJ may pick: its artist (search key), how much it's wanted, when it was last heard.
pub struct Cand { pub id: u64, pub artist: String, pub weight: f64, pub last: i64 }

/// A genre as the Genres tab shows it. cover: the album whose cover stands for it.
pub struct GenreRow { pub name: String, pub n_albums: u64, pub n_tracks: u64, pub cover: Option<u64> }

/// The lists the Playlists tab makes from the library itself (no tracks of their own).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Smart { RecentlyAdded, MostPlayed, RecentlyPlayed, NeverPlayed, Loved, TopRated, MissingTags, NoCover, Duplicates }
impl Smart {
    pub const ALL: [Smart; 9] = [Smart::RecentlyAdded, Smart::MostPlayed, Smart::RecentlyPlayed, Smart::NeverPlayed, Smart::Loved, Smart::TopRated, Smart::MissingTags, Smart::NoCover, Smart::Duplicates];
    pub fn name(self) -> &'static str {
        match self {
            Smart::RecentlyAdded => "Recently added", Smart::MostPlayed => "Most played", Smart::RecentlyPlayed => "Recently played", Smart::NeverPlayed => "Never played",
            Smart::Loved => "Loved", Smart::TopRated => "Top rated", Smart::MissingTags => "Missing tags", Smart::NoCover => "No cover art", Smart::Duplicates => "Possible duplicates",
        }
    }
    /// The library-health ones (shown under their own heading, only when they hold something).
    pub fn health(self) -> bool { matches!(self, Smart::MissingTags | Smart::NoCover | Smart::Duplicates) }
}

const SORT_COL: [&str; 4] = ["id", "o_title", "o_year", "o_added"];
const SEC_COL: [&str; 4] = ["s_artist", "s_title", "s_year", "s_added"];
const CACHE_MAX: usize = 4096;
/// A word that names a file format ("flac", "mp3"): it also finds the tracks of that format.
fn is_format(w: &str) -> bool {
    matches!(w, "flac" | "mp3" | "m4a" | "m4b" | "mp4" | "aac" | "alac" | "wav" | "dsf" | "dff" | "dsd" | "ogg" | "oga" | "opus" | "ape" | "wv" | "tta" | "tak" | "shn"
        | "wma" | "aif" | "aiff" | "caf" | "mpc" | "ofr" | "ac3" | "dts" | "mka" | "webm" | "mkv" | "spc" | "nsf" | "nsfe" | "gbs" | "vgm" | "vgz" | "psf" | "minipsf" | "gsf" | "minigsf"
        | "mid" | "midi" | "mod" | "xm" | "it" | "s3m" | "mptm" | "mp2" | "amr" | "spx" | "adx" | "hca" | "at3" | "brstm")
}
/// An album's own search text (SQL over `al`): what an artist's album must hold for a plain search to list them.
const ALBUM_TEXT: &str = "(al.nt || '|' || al.na || '|' || al.year)";

pub struct Library {
    pub(crate) db: Connection,
    pub dir: PathBuf,
    pub size: u64,
    pub sections: Vec<String>,
    pub n_albums: u64, pub n_tracks: u64, pub n_artists: u64, pub n_genres: u64,
    sort: usize,
    v9: bool, // the library has the search columns of version 9 (sx, fd, lyric_s); older ones are searched without
    pub v10: bool, // and version 10's genres, tag flags and problem files
    filtered: bool, // a search is active: its matches are in temp tables v_albums / v_artists / v_tracks
    build: Option<Build>, // a broad search still being written, a slice at a time
    /// RT_FAKE=<n>: the Tracks list pretends to hold n rows (each one a real track, repeated) — for testing scrolling at
    /// sizes no disk could hold. Never set in normal use.
    pub fake: Option<u64>,
    counts: RefCell<HashMap<List, u64>>,
    shelves: RefCell<HashMap<Shelf, std::rc::Rc<Vec<u64>>>>, // Home's rows, made when first asked for (again after plays are written)
    albums: RefCell<HashMap<u64, Rc<AlbumRow>>>,
    tracks: RefCell<HashMap<u64, Rc<TrackRow>>>,
    artists: RefCell<HashMap<u64, Rc<ArtistRow>>>,
    genres: RefCell<HashMap<u64, Rc<GenreRow>>>,
    folders: RefCell<HashMap<u64, Rc<FolderRow>>>,
    discs: RefCell<HashMap<u64, Rc<Vec<(u16, u64)>>>>,
    first_cover: RefCell<HashMap<u64, Option<u64>>>,
    secs: RefCell<HashMap<u64, f64>>,
    out: RefCell<Outside>,
    plays: RefCell<Vec<(u64, bool, i64)>>, // plays and skips not written yet: (track, whole, when)
}

/// A library let go (a rescan replaced it, the app ends) writes what it noted first.
impl Drop for Library { fn drop(&mut self) { self.flush_plays(); } }

/// A broad search is written in display order, a chunk at a time while the app is idle: the first screen is there at
/// once and the rest fills in (the counts grow) without ever freezing the window. Lists: 0 albums, 1 artists, 2 tracks.
struct Build { tc: String, arc: String, cur: [u64; 3], done: [bool; 3], n: [u64; 3], sec_n: Vec<u64> }
const CHUNK: [u64; 3] = [600, 1500, 15000]; // albums (by rank), artists, tracks (by id) per slice

/// Where the library is: RT_LIB; else a "library" folder next to the exe that holds one (a portable copy, and how
/// the first installs keep theirs); else the development location, when it exists; else the user's own app-data
/// folder (%LOCALAPPDATA%\Grovr\library, made on first use) — so the exe alone works from anywhere on any PC.
pub fn find_dir() -> PathBuf {
    if let Ok(d) = std::env::var("RT_LIB") { return PathBuf::from(d); }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(p) = exe.parent() { let d = p.join("library"); if d.join("library.db").exists() { return d; } }
    }
    let dev = PathBuf::from(r"D:\Flac AUDIO\_player_ui\library");
    if dev.join("library.db").exists() && std::env::var_os("RT_NODEV").is_none() { return dev; } // RT_NODEV: testing as another PC
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).or_else(|| std::env::var_os("APPDATA").map(PathBuf::from)).unwrap_or_else(std::env::temp_dir);
    let d = base.join("Grovr").join("library");
    let _ = std::fs::create_dir_all(&d);
    d
}

/// The search key: lower case, spaces and punctuation dropped ("Out-For Love!" -> "outforlove"), accents and
/// compatibility forms folded ("Gokū" -> "goku", "Ｚ" -> "z", "②" -> "2"), every alphabet kept (kana, kanji and
/// Hangul exactly as they are).
pub fn norm(s: &str) -> String {
    if s.is_ascii() { return s.bytes().filter(|b| b.is_ascii_alphanumeric()).map(|b| b.to_ascii_lowercase() as char).collect(); }
    let mut out = String::with_capacity(s.len());
    fold(s, |c, _, _| out.push(c));
    out
}
/// The search key, and for each of its characters the UTF-16 span of the source character it came from (to mark
/// where a search matched).
pub fn norm_map(s: &str) -> (Vec<char>, Vec<(usize, usize)>) {
    let (mut out, mut map) = (Vec::new(), Vec::new());
    fold(s, |c, a, b| { out.push(c); map.push((a, b)); });
    (out, map)
}
/// The key before accents were folded (libraries scanned before version 9 matched artists' pictures by it).
pub fn norm_v1(s: &str) -> String {
    s.to_lowercase().chars().filter(|c| c.is_ascii_alphanumeric() || ('\u{3040}'..='\u{30ff}').contains(c) || ('\u{3400}'..='\u{9fff}').contains(c)).collect()
}
fn fold(s: &str, mut emit: impl FnMut(char, usize, usize)) {
    thread_local! { static SEEN: RefCell<HashMap<char, String>> = RefCell::new(HashMap::new()); }
    let mut at = 0;
    for c in s.chars() {
        let (a, b) = (at, at + c.len_utf16());
        at = b;
        if c.is_ascii() { if c.is_ascii_alphanumeric() { emit(c.to_ascii_lowercase(), a, b); } continue; }
        // kana, kanji and Hangul as they are (decomposing would split voiced kana and Hangul syllables)
        if matches!(c, '\u{3040}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}' | '\u{ac00}'..='\u{d7af}') { emit(c, a, b); continue; }
        let f = SEEN.with(|m| {
            if let Some(f) = m.borrow().get(&c) { return f.clone(); }
            let mut f = String::new();
            for l in c.to_lowercase() {
                // letters with no decomposition of their own
                let sp = match l { 'ø' => "o", 'ł' => "l", 'æ' => "ae", 'œ' => "oe", 'ß' => "ss", 'đ' | 'ð' => "d", 'þ' => "th", 'ħ' => "h", 'ı' => "i", 'ŧ' => "t", 'ĸ' => "k", 'ŋ' => "n", _ => "" };
                if !sp.is_empty() { f.push_str(sp); continue; }
                let mut src = [0u16; 2];
                let src = l.encode_utf16(&mut src);
                let mut dst = [0u16; 32];
                let n = unsafe { windows::Win32::Globalization::NormalizeString(windows::Win32::Globalization::NormalizationKD, src, Some(&mut dst)) };
                let parts: Vec<char> = if n > 0 { char::decode_utf16(dst[..n as usize].iter().copied()).flatten().collect() } else { vec![l] };
                for d in parts { for d in d.to_lowercase() { if !('\u{300}'..='\u{36f}').contains(&d) && d.is_alphanumeric() { f.push(d); } } }
            }
            let mut m = m.borrow_mut();
            if m.len() > 4096 { m.clear(); }
            m.insert(c, f.clone());
            f
        });
        for d in f.chars() { emit(d, a, b); }
    }
}

/// Where the words of a search appear in a text (UTF-16 ranges, merged), to mark them.
pub fn marks(s: &str, words: &[String]) -> Vec<(usize, usize)> {
    if words.is_empty() { return Vec::new(); }
    let (k, map) = norm_map(s);
    let mut r: Vec<(usize, usize)> = Vec::new();
    for w in words {
        let w: Vec<char> = w.chars().collect();
        if w.is_empty() || w.len() > k.len() { continue; }
        let mut i = 0;
        while i + w.len() <= k.len() {
            if k[i..i + w.len()] == w[..] { r.push((map[i].0, map[i + w.len() - 1].1)); i += w.len(); } else { i += 1; }
        }
    }
    r.sort_unstable();
    let mut out: Vec<(usize, usize)> = Vec::new();
    for x in r { match out.last_mut() { Some(l) if x.0 <= l.1 => l.1 = l.1.max(x.1), _ => out.push(x) } }
    out
}

/// A search as typed: plain words (each must appear, in any order, in a track's title, artist, album, album artist,
/// year, format or folders), "quoted phrases", and filters — artist: album: title: folder: format: lyrics:
/// year:2010 year:2000-2010 year>2005 rating:5 rating>=4 is:loved.
#[derive(Clone, Default, Debug, PartialEq)]
pub struct Query { pub words: Vec<String>, pub phrase: String, filters: Vec<Filter> }
#[derive(Clone, Debug, PartialEq)]
enum Filter { Text(Field, String), Year(i64, i64), Rating(i64, i64), Plays(i64, i64), Loved }
#[derive(Clone, Copy, Debug, PartialEq)]
enum Field { Artist, Album, Title, Folder, Format, Lyrics, Genre }

impl Query {
    pub fn parse(q: &str) -> Query {
        let mut toks: Vec<String> = Vec::new();
        let (mut cur, mut quoted) = (String::new(), false);
        for c in q.chars() {
            if c == '"' { quoted = !quoted; cur.push(c); }
            else if c.is_whitespace() && !quoted { if !cur.is_empty() { toks.push(std::mem::take(&mut cur)); } }
            else { cur.push(c); }
        }
        if !cur.is_empty() { toks.push(cur); }
        let mut out = Query::default();
        for t in toks {
            if let Some(i) = t.find([':', '<', '>', '=']).filter(|&i| i > 0) {
                let key = t[..i].to_lowercase();
                let rest = &t[i..];
                let rest = rest.strip_prefix(':').unwrap_or(rest);
                let (op, v) = [">=", "<=", ">", "<", "="].iter().find_map(|o| rest.strip_prefix(o).map(|v| (*o, v))).unwrap_or(("", rest));
                let v = v.trim_matches('"');
                let field = match key.as_str() {
                    "artist" | "by" => Some(Field::Artist), "album" => Some(Field::Album), "title" | "track" | "song" => Some(Field::Title),
                    "folder" | "path" => Some(Field::Folder), "format" | "type" | "codec" => Some(Field::Format), "lyrics" | "lyric" => Some(Field::Lyrics), "genre" => Some(Field::Genre), _ => None,
                };
                let num = |v: &str| v.trim().parse::<i64>().ok();
                let range = |v: &str| -> Option<(i64, i64)> {
                    match op {
                        ">" => num(v).map(|n| (n + 1, i64::MAX)), ">=" => num(v).map(|n| (n, i64::MAX)),
                        "<" => num(v).map(|n| (i64::MIN, n - 1)), "<=" => num(v).map(|n| (i64::MIN, n)),
                        _ => match v.split_once('-') { Some((a, b)) => Some((num(a)?, num(b)?)), None => num(v).map(|n| (n, n)) },
                    }
                };
                let known = field.is_some() || matches!(key.as_str(), "year" | "rating" | "stars" | "plays" | "played" | "is");
                if known {
                    // a filter still being typed ("artist:", "year>") asks nothing yet
                    match (field, key.as_str()) {
                        (Some(f), _) => { let v = norm(v); if !v.is_empty() { out.filters.push(Filter::Text(f, v)); } }
                        (_, "year") => if let Some((a, b)) = range(v) { out.filters.push(Filter::Year(a, b)); },
                        (_, "rating" | "stars") => if let Some((a, b)) = range(v) { out.filters.push(Filter::Rating(a, b)); },
                        (_, "plays" | "played") => if let Some((a, b)) = range(v) { out.filters.push(Filter::Plays(a, b)); },
                        _ => match v.to_lowercase().as_str() {
                            "loved" | "liked" | "favorite" | "favourite" | "heart" => out.filters.push(Filter::Loved),
                            "rated" => out.filters.push(Filter::Rating(1, i64::MAX)),
                            _ => {}
                        },
                    }
                    continue;
                }
            }
            let w = norm(t.trim_matches('"'));
            if !w.is_empty() { out.phrase.push_str(&w); out.words.push(w); }
        }
        out
    }
    pub fn is_empty(&self) -> bool { self.words.is_empty() && self.filters.is_empty() }
    /// The strings to mark in what a search shows: its words and its text filters' values.
    pub fn marks(&self) -> Vec<String> {
        let mut v = self.words.clone();
        for f in &self.filters { if let Filter::Text(k, x) = f { if !matches!(k, Field::Lyrics | Field::Format | Field::Genre) { v.push(x.clone()); } } }
        v
    }
    /// The text a lyrics search looks for: a lyrics: filter, else the plain words as one phrase.
    pub fn lyric_phrase(&self) -> String {
        self.filters.iter().find_map(|f| match f { Filter::Text(Field::Lyrics, v) => Some(v.clone()), _ => None }).unwrap_or_else(|| self.phrase.clone())
    }
}

impl Library {
    pub fn open() -> Library {
        let dir = find_dir();
        let db = Connection::open(dir.join("library.db")).unwrap_or_else(|_| Connection::open_in_memory().unwrap());
        Self::with(dir, db)
    }
    /// An empty library: holds the place while the files are swapped after a scan.
    pub fn empty() -> Library { Self::with(find_dir(), Connection::open_in_memory().unwrap()) }
    fn with(dir: PathBuf, db: Connection) -> Library {
        // libraries from the first native scanner stored an artist's cover file instead of their album: repair once
        let ver: String = db.query_row("SELECT value FROM meta WHERE key='version'", [], |r| r.get(0)).unwrap_or_default();
        if ver == "2" {
            let _ = db.execute_batch("UPDATE artists SET cover = coalesce((SELECT aa.album FROM artist_albums aa JOIN albums al ON al.id = aa.album
                WHERE aa.artist = artists.id AND al.cover >= 0 ORDER BY al.n_tracks DESC LIMIT 1), -1);
                UPDATE meta SET value='3' WHERE key='version';");
        }
        // a small page cache (4 MB) and temp tables on disk: memory stays flat whatever the library's size
        let _ = db.execute_batch("PRAGMA cache_size=-4096; PRAGMA temp_store=FILE; PRAGMA mmap_size=0;");
        // finding a track by its file (an opened file, a rescan's queue): libraries scanned before the index have it made
        let _ = db.execute_batch("CREATE INDEX IF NOT EXISTS tracks_path ON tracks(path COLLATE NOCASE);");
        let one = |q: &str| db.query_row(q, [], |r| r.get::<_, i64>(0)).unwrap_or(0) as u64;
        // ids are dense (0..n), so the counts are the largest id + 1: an index seek, not a 10M-row count
        let (n_albums, n_tracks, n_artists) = (one("SELECT coalesce(max(id) + 1, 0) FROM albums"), one("SELECT coalesce(max(id) + 1, 0) FROM tracks"), one("SELECT coalesce(max(id) + 1, 0) FROM artists"));
        let n_genres = one("SELECT coalesce(max(id) + 1, 0) FROM genres");
        // plays, skips and when last played: counted from now on, even before the rescan that carries them over
        for c in ["plays", "skips", "last_played"] { let _ = db.execute_batch(&format!("ALTER TABLE user_tracks ADD COLUMN {c} INTEGER DEFAULT 0")); }
        let size = db.query_row("SELECT value FROM meta WHERE key='size'", [], |r| r.get::<_, String>(0)).ok().and_then(|v| v.parse().ok()).unwrap_or(0);
        let sections = db.prepare("SELECT name FROM sections ORDER BY id").and_then(|mut s| s.query_map([], |r| r.get(0))?.collect()).unwrap_or_default();
        let v9 = ver.parse::<u32>().unwrap_or(1) >= 9;
        let v10 = ver.parse::<u32>().unwrap_or(1) >= 10;
        Library { db, dir, size, sections, n_albums, n_tracks, n_artists, n_genres, sort: 0, v9, v10, filtered: false, build: None, fake: std::env::var("RT_FAKE").ok().and_then(|v| v.replace(',', "").parse().ok()), counts: RefCell::default(), shelves: RefCell::default(),
            albums: RefCell::default(), tracks: RefCell::default(), artists: RefCell::default(), genres: RefCell::default(), folders: RefCell::default(), discs: RefCell::default(), first_cover: RefCell::default(), secs: RefCell::default(), out: RefCell::default(), plays: RefCell::default() }
    }

    /// The scanner version that wrote this library (the Python tools wrote 1).
    pub fn version(&self) -> u32 { self.db.query_row("SELECT value FROM meta WHERE key='version'", [], |r| r.get::<_, String>(0)).ok().and_then(|v| v.parse().ok()).unwrap_or(1) }
    /// The folder the library's paths are relative to ("" when they're absolute, as the scanner writes them).
    pub fn root(&self) -> String { self.db.query_row("SELECT value FROM meta WHERE key='root'", [], |r| r.get(0)).unwrap_or_default() }
    /// Every track's file, to find tracks again after a rescan renumbered them.
    pub fn all_paths(&self) -> HashMap<PathBuf, u64> {
        let root = PathBuf::from(self.root());
        self.db.prepare("SELECT id, path FROM tracks").and_then(|mut s| s.query_map([], |r| Ok((root.join(r.get::<_, String>(1)?), r.get::<_, i64>(0)? as u64)))?.collect()).unwrap_or_default()
    }
    /// Tracks' artists as search keys (norm), in one query (the scanner stored them): to keep an artist's songs apart.
    pub fn artist_keys(&self, ids: &[u64]) -> HashMap<u64, String> {
        let mut m: HashMap<u64, String> = HashMap::new();
        let (out, lib): (Vec<u64>, Vec<u64>) = ids.iter().partition(|&&t| is_outside(t));
        for t in out { m.insert(t, norm(&self.track(t).artist)); }
        for c in lib.chunks(500) {
            let list = c.iter().map(|t| t.to_string()).collect::<Vec<_>>().join(",");
            if let Ok(mut st) = self.db.prepare(&format!("SELECT id, na FROM tracks WHERE id IN ({list})")) {
                if let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, String>(1)?))) { m.extend(rows.flatten()); }
            }
        }
        m
    }
    /// The track of a file, if the library has it.
    pub fn track_by_path(&self, p: &std::path::Path) -> Option<u64> {
        let root = self.root();
        let ps = p.to_string_lossy();
        let rel = ps.get(..root.len()).filter(|h| h.eq_ignore_ascii_case(&root)).and_then(|_| ps.get(root.len()..))?.trim_start_matches(['\\', '/']);
        self.db.query_row("SELECT id FROM tracks WHERE path = ?1 COLLATE NOCASE LIMIT 1", [rel], |r| r.get::<_, i64>(0)).ok().map(|v| v as u64)
    }
    /// An artist's first album (in their page's year order) that has a cover: their picture when they have no photo.
    pub fn artist_first_cover(&self, artist: u64) -> Option<u64> {
        if let Some(v) = self.first_cover.borrow().get(&artist) { return *v; }
        let v = self.db.query_row("SELECT aa.album FROM artist_albums aa JOIN albums al ON al.id = aa.album WHERE aa.artist=?1 AND al.cover >= 0 ORDER BY aa.pos LIMIT 1", [artist], |r| r.get::<_, i64>(0)).ok().map(|v| v as u64);
        let mut c = self.first_cover.borrow_mut();
        if c.len() > CACHE_MAX { c.clear(); }
        c.insert(artist, v);
        v
    }
    /// The covers the albums use (so a rescan can delete the ones nothing uses any more).
    pub fn cover_ids(&self) -> std::collections::HashSet<u64> {
        self.db.prepare("SELECT cover FROM albums WHERE cover >= 0").and_then(|mut s| s.query_map([], |r| Ok(r.get::<_, i64>(0)? as u64))?.collect()).unwrap_or_default()
    }
    /// A track's file: the library's root and the path stored relative to it.
    pub fn path(&self, id: u64) -> PathBuf {
        if is_outside(id) { return self.out.borrow().tracks.get((id & !OUTSIDE) as usize).map(|t| t.0.clone()).unwrap_or_default(); }
        let id = if self.fake.is_some() { id % self.n_tracks.max(1) } else { id };
        let root: String = self.db.query_row("SELECT value FROM meta WHERE key='root'", [], |r| r.get(0)).unwrap_or_default();
        let rel: String = self.db.query_row("SELECT path FROM tracks WHERE id=?", [id], |r| r.get(0)).unwrap_or_default();
        PathBuf::from(root).join(rel)
    }
    pub fn cover_path(&self, cover: u64) -> PathBuf { self.dir.join("covers").join(format!("{cover}.jpg")) }
    pub fn pic_path(&self, artist: u64) -> PathBuf { self.dir.join("artists").join(format!("{artist}.jpg")) }

    // ---------- rows (cached while they are on screen)

    pub fn album(&self, id: u64) -> Rc<AlbumRow> {
        if is_outside(id) { if let Some(a) = self.out.borrow().albums.get((id & !OUTSIDE) as usize) { return a.1.clone(); } }
        if let Some(r) = self.albums.borrow().get(&id) { return r.clone(); }
        let r = Rc::new(self.db.query_row("SELECT title, artist, year, section, cover, n_tracks, multi_disc FROM albums WHERE id=?", [id], |r| Ok(AlbumRow {
            title: r.get(0)?, artist: r.get(1)?, year: r.get(2)?, section: r.get(3)?, cover: r.get::<_, i64>(4).ok().filter(|v| *v >= 0).map(|v| v as u64),
            n_tracks: r.get(5)?, multi_disc: r.get::<_, i64>(6)? != 0 })).unwrap_or(AlbumRow { title: String::new(), artist: String::new(), year: String::new(), section: 0, cover: None, n_tracks: 0, multi_disc: false }));
        let mut c = self.albums.borrow_mut();
        if c.len() > CACHE_MAX { c.clear(); }
        c.insert(id, r.clone());
        r
    }
    pub fn track(&self, id: u64) -> Rc<TrackRow> {
        if is_outside(id) { if let Some(t) = self.out.borrow().tracks.get((id & !OUTSIDE) as usize) { return t.1.clone(); } }
        let id = if self.fake.is_some() { id % self.n_tracks.max(1) } else { id };
        if let Some(r) = self.tracks.borrow().get(&id) { return r.clone(); }
        let r = Rc::new(self.db.query_row("SELECT album, no, title, artist, secs, format FROM tracks WHERE id=?", [id], |r| Ok(TrackRow {
            album: r.get(0)?, no: r.get(1)?, title: r.get(2)?, artist: r.get(3)?, secs: r.get::<_, f64>(4)? as f32, format: r.get(5)? }))
            .unwrap_or(TrackRow { album: 0, no: 0, title: String::new(), artist: String::new(), secs: 0.0, format: String::new() }));
        let mut c = self.tracks.borrow_mut();
        if c.len() > CACHE_MAX { c.clear(); }
        c.insert(id, r.clone());
        r
    }
    pub fn genre(&self, id: u64) -> Rc<GenreRow> {
        if let Some(r) = self.genres.borrow().get(&id) { return r.clone(); }
        let r = Rc::new(self.db.query_row("SELECT name, n_albums, n_tracks, cover FROM genres WHERE id=?", [id], |r| Ok(GenreRow {
            name: r.get(0)?, n_albums: r.get::<_, i64>(1)? as u64, n_tracks: r.get::<_, i64>(2)? as u64, cover: r.get::<_, i64>(3).ok().filter(|&c| c >= 0).map(|c| c as u64) }))
            .unwrap_or(GenreRow { name: String::new(), n_albums: 0, n_tracks: 0, cover: None }));
        let mut c = self.genres.borrow_mut();
        if c.len() > CACHE_MAX { c.clear(); }
        c.insert(id, r.clone());
        r
    }
    pub fn artist(&self, id: u64) -> Rc<ArtistRow> {
        if let Some(r) = self.artists.borrow().get(&id) { return r.clone(); }
        let r = Rc::new(self.db.query_row("SELECT name, n_albums, n_tracks, secs, cover, pic, backdrop, years, bio FROM artists WHERE id=?", [id], |r| Ok(ArtistRow {
            name: r.get(0)?, n_albums: r.get(1)?, n_tracks: r.get(2)?, secs: r.get(3)?, cover: r.get::<_, i64>(4).ok().filter(|v| *v >= 0).map(|v| v as u64),
            pic: r.get::<_, i64>(5)? != 0, backdrop: r.get::<_, i64>(6)? != 0, years: r.get(7)?, bio: r.get(8)? }))
            .unwrap_or(ArtistRow { name: String::new(), n_albums: 0, n_tracks: 0, secs: 0, cover: None, pic: false, backdrop: false, years: String::new(), bio: String::new() }));
        let mut c = self.artists.borrow_mut();
        if c.len() > CACHE_MAX { c.clear(); }
        c.insert(id, r.clone());
        r
    }
    pub fn folder(&self, id: u64) -> Rc<FolderRow> {
        if let Some(r) = self.folders.borrow().get(&id) { return r.clone(); }
        let r = Rc::new(self.db.query_row("SELECT parent, name, n_folders, n_tracks, n_all, cover_album FROM folders WHERE id=?", [id], |r| Ok(FolderRow {
            parent: r.get::<_, i64>(0).ok().filter(|v| *v >= 0).map(|v| v as u64), name: r.get(1)?, n_folders: r.get(2)?, n_tracks: r.get(3)?, n_all: r.get(4)?,
            cover_album: r.get::<_, i64>(5).ok().filter(|v| *v >= 0).map(|v| v as u64) }))
            .unwrap_or(FolderRow { parent: None, name: String::new(), n_folders: 0, n_tracks: 0, n_all: 0, cover_album: None }));
        let mut c = self.folders.borrow_mut();
        if c.len() > CACHE_MAX { c.clear(); }
        c.insert(id, r.clone());
        r
    }
    /// A folder's files at ranks [from, to): (track, file name).
    pub fn folder_files(&self, folder: u64, from: u64, to: u64) -> Vec<(u64, String)> {
        self.db.prepare_cached("SELECT track, name FROM folder_tracks WHERE folder = ?3 AND pos >= ?1 AND pos < ?2 ORDER BY pos")
            .and_then(|mut st| st.query_map(params![from, to, folder], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()).unwrap_or_default()
    }
    /// An album's tracks in order (an album is at most a few hundred tracks).
    /// An album's tracks at positions [a, b) — an index range, however big the album.
    /// An album's total length in seconds (read once per album).
    pub fn album_secs(&self, album: u64) -> f64 {
        if let Some(v) = self.secs.borrow().get(&album) { return *v; }
        let v: f64 = self.db.query_row("SELECT coalesce(sum(secs), 0) FROM tracks WHERE album=?", [album], |r| r.get(0)).unwrap_or(0.0);
        let mut c = self.secs.borrow_mut();
        if c.len() > CACHE_MAX { c.clear(); }
        c.insert(album, v);
        v
    }
    pub fn album_range(&self, album: u64, a: u64, b: u64) -> Vec<u64> {
        self.db.prepare_cached("SELECT id FROM tracks WHERE album=?1 AND pos>=?2 AND pos<?3 ORDER BY pos").and_then(|mut s| s.query_map(params![album, a as i64, b as i64], |r| r.get(0))?.collect()).unwrap_or_default()
    }
    /// A multi-disc album's discs in order, with their track counts (read once per album).
    pub fn album_discs(&self, album: u64) -> Rc<Vec<(u16, u64)>> {
        if let Some(d) = self.discs.borrow().get(&album) { return d.clone(); }
        let d: Vec<(u16, u64)> = self.db.prepare_cached("SELECT disc, count(*) FROM tracks WHERE album=? GROUP BY disc ORDER BY min(pos)").and_then(|mut s| s.query_map([album], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()).unwrap_or_default();
        let d = Rc::new(d);
        let mut c = self.discs.borrow_mut();
        if c.len() > 256 { c.clear(); }
        c.insert(album, d.clone());
        d
    }
    /// The album after `after` (by number, round to the start) that has no cover, skipping `skip`.
    pub fn next_without_cover(&self, after: u64, skip: &std::collections::HashSet<u64>) -> Option<u64> {
        let ids: Vec<u64> = self.db.prepare_cached("SELECT id FROM albums WHERE cover < 0 ORDER BY id").and_then(|mut s| s.query_map([], |r| r.get(0))?.collect()).unwrap_or_default();
        let k = ids.partition_point(|&a| a <= after);
        ids[k..].iter().chain(&ids[..k]).copied().find(|a| *a != after && !skip.contains(a))
    }
    pub fn album_tracks(&self, album: u64) -> Vec<u64> {
        if is_outside(album) { return self.out.borrow().tracks.iter().enumerate().filter(|(_, t)| t.1.album == album).map(|(i, _)| OUTSIDE | i as u64).collect(); }
        self.db.prepare_cached("SELECT id FROM tracks WHERE album=? ORDER BY pos").and_then(|mut s| s.query_map([album], |r| r.get(0))?.collect()).unwrap_or_default()
    }
    pub fn lyrics(&self, track: u64) -> Vec<(f32, String)> {
        if is_outside(track) { return crate::scan::lrc(&self.path(track)).into_iter().map(|(t, s)| (t as f32, s)).collect(); }
        self.db.prepare_cached("SELECT t, text FROM lyrics WHERE track=? ORDER BY rowid").and_then(|mut s| s.query_map([track], |r| Ok((r.get::<_, f64>(0)? as f32, r.get(1)?)))?.collect()).unwrap_or_default()
    }
    /// A track by its normalized title within an album whose title starts with `album` (the trigram index finds it).
    pub fn find_track(&self, nt: &str, album: &str) -> Option<u64> {
        let m = if self.v9 { format!("'\"{nt}\"'") } else { format!("'nt : \"{nt}\"'") };
        let q = format!("SELECT t.id FROM tracks t JOIN albums a ON a.id = t.album WHERE t.id IN (SELECT rowid FROM track_fts WHERE track_fts MATCH {m}) AND instr(t.nt, '{nt}') AND a.title LIKE ?1 ORDER BY t.id LIMIT 1");
        self.db.query_row(&q, [format!("{album}%")], |r| r.get(0)).ok()
    }
    /// The first artist (A-Z) credited on an album: the Artists tab opens there.
    pub fn artist_of_album(&self, album: u64) -> Option<u64> {
        self.db.query_row("SELECT min(artist) FROM artist_albums WHERE album=?", [album], |r| r.get::<_, Option<u64>>(0)).ok().flatten()
    }

    // ---------- lists by rank

    pub fn count(&self, l: List) -> u64 {
        if let Some(b) = &self.build {
            match l {
                List::Albums => return b.n[0], List::Artists => return b.n[1], List::Tracks => return b.n[2],
                List::Section(s) => return b.sec_n.get(s as usize).copied().unwrap_or(0),
                _ => {}
            }
        }
        if let List::Home(k, max) = l { return (self.shelf(k).len() as u64).min(max); }
        if let Some(&n) = self.counts.borrow().get(&l) { return n; }
        let n = match (l, self.filtered) {
            (List::Albums, false) => self.n_albums,
            (List::Artists, false) => self.n_artists,
            (List::Tracks, false) => self.fake.unwrap_or(self.n_tracks),
            (List::Section(s), false) => self.db.query_row("SELECT n_albums FROM sections WHERE id=?", [s], |r| r.get(0)).unwrap_or(0),
            (List::Albums, true) => self.q1("SELECT count(*) FROM v_albums", 0),
            (List::Artists, true) => self.q1("SELECT count(*) FROM v_artists", 0),
            (List::Tracks, true) => self.q1("SELECT count(*) FROM v_tracks", 0),
            (List::Section(s), true) => self.q1("SELECT count(*) FROM v_albums WHERE section=?", s),
            (List::ArtistAlbums(a), _) => self.q1("SELECT n_albums FROM artists WHERE id=?", a),
            (List::Genres, _) => self.n_genres,
            (List::GenreAlbums(g), _) => self.q1("SELECT n_albums FROM genres WHERE id=?", g),
            (List::ArtistTracks(a), _) => self.q1("SELECT n_tracks FROM artists WHERE id=?", a),
            (List::Folders(f), _) => self.folder(f).n_folders,
            (List::FolderFiles(f), _) => self.folder(f).n_tracks,
            (List::Home(..), _) => 0, // (answered above)
        };
        self.counts.borrow_mut().insert(l, n);
        n
    }
    fn q1(&self, q: &str, p: u64) -> u64 {
        let r = if q.contains('?') { self.db.query_row(q, [p], |r| r.get::<_, i64>(0)) } else { self.db.query_row(q, [], |r| r.get::<_, i64>(0)) };
        r.unwrap_or(0) as u64
    }

    /// Ids at ranks [from, to) of a list: one indexed range query, whatever the list's length.
    pub fn ids(&self, l: List, from: u64, to: u64) -> Vec<u64> {
        if to <= from { return Vec::new(); }
        if let (List::Tracks, false, Some(n)) = (l, self.filtered, self.fake) { return (from..to.min(n)).collect(); }
        if let List::Home(k, max) = l { let v = self.shelf(k); return v[(from.min(max) as usize).min(v.len())..(to.min(max) as usize).min(v.len())].to_vec(); }
        let (c, sc) = (SORT_COL[self.sort], SEC_COL[self.sort]);
        let (q, key): (String, Option<u64>) = match (l, self.filtered) {
            (List::Albums, false) => (format!("SELECT id FROM albums WHERE {c} >= ?1 AND {c} < ?2 ORDER BY {c}"), None),
            (List::Section(s), false) => (format!("SELECT id FROM albums WHERE section = ?3 AND {sc} >= ?1 AND {sc} < ?2 ORDER BY {sc}"), Some(s)),
            (List::Artists, false) => ("SELECT id FROM artists WHERE id >= ?1 AND id < ?2 ORDER BY id".into(), None),
            (List::Tracks, false) => ("SELECT id FROM tracks WHERE id >= ?1 AND id < ?2 ORDER BY id".into(), None),
            (List::Albums, true) => ("SELECT id FROM v_albums WHERE rank >= ?1 AND rank < ?2 ORDER BY rank".into(), None),
            (List::Section(s), true) => ("SELECT id FROM v_albums WHERE section = ?3 AND srank >= ?1 AND srank < ?2 ORDER BY srank".into(), Some(s)),
            (List::Artists, true) => ("SELECT id FROM v_artists WHERE rank >= ?1 AND rank < ?2 ORDER BY rank".into(), None),
            (List::Tracks, true) => ("SELECT id FROM v_tracks WHERE rank >= ?1 AND rank < ?2 ORDER BY rank".into(), None),
            (List::ArtistAlbums(a), _) => ("SELECT album FROM artist_albums WHERE artist = ?3 AND pos >= ?1 AND pos < ?2 ORDER BY pos".into(), Some(a)),
            (List::Genres, _) => ("SELECT id FROM genres WHERE id >= ?1 AND id < ?2 ORDER BY id".into(), None),
            (List::GenreAlbums(g), _) => ("SELECT album FROM genre_albums WHERE genre = ?3 AND pos >= ?1 AND pos < ?2 ORDER BY pos".into(), Some(g)),
            (List::ArtistTracks(a), _) => ("SELECT track FROM artist_tracks WHERE artist = ?3 AND pos >= ?1 AND pos < ?2 ORDER BY pos".into(), Some(a)),
            (List::Folders(f), _) => ("SELECT child FROM folder_children WHERE parent = ?3 AND pos >= ?1 AND pos < ?2 ORDER BY pos".into(), Some(f)),
            (List::FolderFiles(f), _) => ("SELECT track FROM folder_tracks WHERE folder = ?3 AND pos >= ?1 AND pos < ?2 ORDER BY pos".into(), Some(f)),
            (List::Home(..), _) => return Vec::new(), // (answered above)
        };
        let Ok(mut st) = self.db.prepare_cached(&q) else { return Vec::new() };
        let rows = match key { Some(k) => st.query_map(params![from, to, k], |r| r.get(0)).and_then(|m| m.collect()), None => st.query_map(params![from, to], |r| r.get(0)).and_then(|m| m.collect()) };
        rows.unwrap_or_default()
    }

    /// Where an item sits in a list (to scroll an open album into view, to find the selected artist's row).
    pub fn rank(&self, l: List, id: u64) -> Option<u64> {
        if let List::Home(k, max) = l { return self.shelf(k).iter().position(|&a| a == id).map(|p| p as u64).filter(|&p| p < max); }
        let (c, sc) = (SORT_COL[self.sort], SEC_COL[self.sort]);
        let q: String = match (l, self.filtered) {
            (List::Albums, false) => format!("SELECT {c} FROM albums WHERE id=?1"),
            (List::Section(x), false) => format!("SELECT {sc} FROM albums WHERE id=?1 AND section={x}"),
            (List::Artists, false) | (List::Tracks, false) => return Some(id),
            (List::Albums, true) => "SELECT rank FROM v_albums WHERE id=?1".into(),
            (List::Section(x), true) => format!("SELECT srank FROM v_albums WHERE id=?1 AND section={x}"),
            (List::Artists, true) => "SELECT rank FROM v_artists WHERE id=?1".into(),
            (List::Tracks, true) => "SELECT rank FROM v_tracks WHERE id=?1".into(),
            (List::ArtistAlbums(a), _) => format!("SELECT pos FROM artist_albums WHERE artist={a} AND album=?1"),
            (List::Genres, _) => return (id < self.n_genres).then_some(id),
            (List::GenreAlbums(g), _) => format!("SELECT pos FROM genre_albums WHERE genre={g} AND album=?1"),
            (List::ArtistTracks(a), _) => format!("SELECT pos FROM artist_tracks WHERE artist={a} AND track=?1"),
            (List::Folders(f), _) => format!("SELECT pos FROM folder_children WHERE parent={f} AND child=?1"),
            (List::FolderFiles(f), _) => format!("SELECT pos FROM folder_tracks WHERE folder={f} AND track=?1"),
            (List::Home(..), _) => return None, // (answered above)
        };
        self.db.query_row(&q, [id], |r| r.get::<_, u64>(0)).optional().ok().flatten()
    }

    /// Set the album order and the search. A search's matches go into temp tables in relevance order (exact, then
    /// starting with, then containing, then the rest, each in the page's order), so the views stay rank-addressable.
    /// Narrow searches (a word of 3+ characters, under 50k hits in the trigram indexes) are written at once; broad
    /// ones are written incrementally in the page's order (first the list the page shows, `first`: 0 albums,
    /// 1 artists, 2 tracks).
    pub fn set_view(&mut self, raw: &str, sort: usize, first: usize) {
        self.sort = sort;
        self.build = None;
        self.counts.borrow_mut().clear();
        let _ = self.db.execute_batch("DROP TABLE IF EXISTS temp.v_albums; DROP TABLE IF EXISTS temp.v_artists; DROP TABLE IF EXISTS temp.v_tracks; DROP TABLE IF EXISTS temp.m;");
        let q = Query::parse(raw);
        self.filtered = !q.is_empty();
        if !self.filtered { return; }
        let _ = self.db.execute_batch("
            CREATE TEMP TABLE v_albums(rank INTEGER PRIMARY KEY, id INTEGER, section INTEGER, srank INTEGER);
            CREATE INDEX temp.v_albums_id ON v_albums(id);
            CREATE INDEX temp.v_albums_sec ON v_albums(section, srank);
            CREATE TEMP TABLE v_artists(rank INTEGER PRIMARY KEY, id INTEGER);
            CREATE INDEX temp.v_artists_id ON v_artists(id);
            CREATE TEMP TABLE v_tracks(rank INTEGER PRIMARY KEY, id INTEGER);
            CREATE INDEX temp.v_tracks_id ON v_tracks(id);");
        let tc = self.track_cond(&q);
        // the trigram index narrows to rows holding every word of 3+ characters (words, and text filters' values:
        // all of them are in a track's search text)
        let terms: Vec<String> = q.words.iter().filter(|w| !is_format(w)).chain(q.filters.iter().filter_map(|f| match f { Filter::Text(k, v) if *k != Field::Lyrics => Some(v), _ => None }))
            .filter(|w| w.chars().count() >= 3).map(|w| format!("\"{w}\"")).collect();
        let m = terms.join(" AND ");
        if self.v9 && !m.is_empty() && self.fts_count("track_fts", &m) <= 50_000 {
            let c = SORT_COL[self.sort];
            let p = &q.phrase;
            let n = p.chars().count();
            let tier = |col: &str, more: &str| if p.is_empty() { "0".to_string() } else {
                format!("CASE WHEN {col} = '{p}' THEN 0 WHEN substr({col}, 1, {n}) = '{p}' THEN 1 WHEN instr({col}, '{p}') THEN 2 {more} ELSE 4 END") };
            let (tt, at, rt) = (tier("t.nt", &format!("WHEN instr(t.na, '{p}') OR instr(al.nt, '{p}') THEN 3")), tier("al.nt", &format!("WHEN instr(al.na, '{p}') THEN 3")), tier("ar.nn", ""));
            let arc = if q.filters.is_empty() {
                let words: Vec<String> = q.words.iter().filter(|w| w.chars().count() >= 3).map(|w| format!("\"{w}\"")).collect();
                let by_name = if words.is_empty() { format!("({})", Self::all_in("ar.nn", &q.words)) } else { format!("(ar.id IN (SELECT rowid FROM artist_fts WHERE artist_fts MATCH '{}') AND {})", words.join(" AND "), Self::all_in("ar.nn", &q.words)) };
                format!("{by_name} OR ar.id IN (SELECT aa.artist FROM artist_albums aa JOIN albums al ON al.id = aa.album WHERE al.id IN (SELECT album FROM m) AND {})", Self::all_in(ALBUM_TEXT, &q.words))
            } else { "ar.id IN (SELECT aa.artist FROM artist_albums aa WHERE aa.album IN (SELECT album FROM m))".into() };
            let sql = format!("
                CREATE TEMP TABLE m AS SELECT t.id AS id, t.album AS album, {tt} AS tier FROM tracks t JOIN albums al ON al.id = t.album
                  WHERE t.id IN (SELECT rowid FROM track_fts WHERE track_fts MATCH '{m}') AND {tc};
                INSERT INTO v_tracks(rank, id) SELECT row_number() OVER (ORDER BY tier, id) - 1, id FROM m;
                INSERT INTO v_albums(rank, id, section, srank)
                  SELECT row_number() OVER (ORDER BY {at}, al.{c}) - 1, al.id, al.section, row_number() OVER (PARTITION BY al.section ORDER BY {at}, al.{c}) - 1
                  FROM albums al WHERE al.id IN (SELECT album FROM m);
                INSERT INTO v_artists(rank, id) SELECT row_number() OVER (ORDER BY {rt}, ar.id) - 1, ar.id FROM artists ar WHERE {arc};
                DROP TABLE temp.m;");
            if self.db.execute_batch(&sql).is_err() { self.filtered = false; }
            return;
        }
        let arc = if q.filters.is_empty() {
            format!("({}) OR EXISTS (SELECT 1 FROM artist_albums aa JOIN albums al ON al.id = aa.album WHERE aa.artist = ar.id AND {})", Self::all_in("ar.nn", &q.words), Self::all_in(ALBUM_TEXT, &q.words))
        } else { format!("EXISTS (SELECT 1 FROM artist_albums aa JOIN albums al ON al.id = aa.album JOIN tracks t ON t.album = al.id WHERE aa.artist = ar.id AND {tc})") };
        self.build = Some(Build { tc, arc, cur: [0; 3], done: [false; 3], n: [0; 3], sec_n: vec![0; self.sections.len()] });
        // the first screenful now (a few hundred rows of the list on show), the rest while idle
        let t = std::time::Instant::now();
        while self.build.as_ref().is_some_and(|b| !b.done[first] && b.n[first] < 400) && t.elapsed().as_millis() < 150 { self.chunk(first); }
    }
    /// Every word inside a text column (SQL; the words are search keys: letters and digits only, safe to inline).
    fn all_in(col: &str, words: &[String]) -> String {
        if words.is_empty() { return "1".into(); }
        words.iter().map(|w| format!("instr({col}, '{w}')")).collect::<Vec<_>>().join(" AND ")
    }
    /// What a track must satisfy (SQL over `t` and its album `al`).
    fn track_cond(&self, q: &Query) -> String {
        let tx = if self.v9 { "t.sx" } else { "(t.nt || '|' || t.na || '|' || al.nt || '|' || al.na || '|' || al.year)" };
        let mut c: Vec<String> = q.words.iter().map(|w| if is_format(w) { format!("(instr({tx}, '{w}') OR lower(t.format) = '{w}')") } else { format!("instr({tx}, '{w}')") }).collect();
        for f in &q.filters {
            c.push(match f {
                Filter::Text(Field::Artist, v) => format!("(instr(t.na, '{v}') OR instr(al.na, '{v}'))"),
                Filter::Text(Field::Album, v) => format!("instr(al.nt, '{v}')"),
                Filter::Text(Field::Title, v) => format!("instr(t.nt, '{v}')"),
                Filter::Text(Field::Folder, v) => if self.v9 { format!("instr(t.fd, '{v}')") } else { format!("instr(lower(t.path), '{v}')") },
                Filter::Text(Field::Format, v) => format!("instr(lower(t.format), '{v}')"),
                Filter::Text(Field::Genre, v) => if self.v10 { format!("instr(t.gn, '{v}')") } else { "0".into() },
                Filter::Text(Field::Lyrics, v) => if self.v9 {
                    if v.chars().count() >= 3 { format!("t.id IN (SELECT rowid FROM lyric_fts WHERE lyric_fts MATCH '\"{v}\"')") } else { format!("t.id IN (SELECT track FROM lyric_s WHERE instr(s, '{v}'))") }
                } else { format!("t.id IN (SELECT track FROM lyrics WHERE instr(lower(text), '{v}'))") },
                Filter::Year(a, b) => format!("CAST(al.year AS INTEGER) BETWEEN {a} AND {b}"),
                Filter::Rating(a, b) => format!("coalesce((SELECT rating FROM user_tracks WHERE track = t.id), 0) BETWEEN {a} AND {b}"),
                Filter::Loved => "coalesce((SELECT loved FROM user_tracks WHERE track = t.id), 0) = 1".into(),
                Filter::Plays(a, b) => format!("coalesce((SELECT plays FROM user_tracks WHERE track = t.id), 0) BETWEEN {a} AND {b}"),
            });
        }
        if c.is_empty() { "1".into() } else { c.join(" AND ") }
    }
    /// How many rows a trigram query finds, counting no further than 50,001.
    fn fts_count(&self, t: &str, m: &str) -> i64 {
        self.db.query_row(&format!("SELECT count(*) FROM (SELECT rowid FROM {t} WHERE {t} MATCH '{m}' LIMIT 50001)"), [], |r| r.get::<_, i64>(0)).unwrap_or(i64::MAX)
    }
    /// Tracks whose lyrics hold a phrase, with the line that does (for the search's suggestions).
    pub fn lyric_hits(&self, phrase: &str, n: usize) -> Vec<(u64, String)> {
        if !self.v9 || phrase.chars().count() < 3 { return Vec::new(); }
        let ids: Vec<u64> = self.db.prepare_cached("SELECT rowid FROM lyric_fts WHERE lyric_fts MATCH ?1 LIMIT 40")
            .and_then(|mut st| st.query_map([format!("\"{phrase}\"")], |r| r.get(0))?.collect()).unwrap_or_default();
        let mut out = Vec::new();
        for id in ids {
            let lines: Vec<String> = self.db.prepare_cached("SELECT text FROM lyrics WHERE track = ?1 ORDER BY rowid").and_then(|mut st| st.query_map([id], |r| r.get(0))?.collect()).unwrap_or_default();
            if let Some(l) = lines.into_iter().find(|l| norm(l).contains(phrase)) { out.push((id, l)); if out.len() >= n { break; } }
        }
        out
    }
    /// A broad search still being written? (per list: the count shown is not final yet)
    pub fn building(&self, l: Option<List>) -> bool {
        match (&self.build, l) {
            (None, _) => false,
            (Some(b), None) => b.done.iter().any(|d| !d),
            (Some(b), Some(List::Albums | List::Section(_))) => !b.done[0],
            (Some(b), Some(List::Artists)) => !b.done[1],
            (Some(b), Some(List::Tracks)) => !b.done[2],
            _ => false,
        }
    }
    /// Write one more slice of a broad search, the list on show first. Returns true while there is more to write.
    pub fn build_step(&mut self, first: usize) -> bool {
        let Some(b) = &self.build else { return false };
        match [first, 0, 1, 2].into_iter().find(|&k| !b.done[k]) {
            Some(k) => { self.chunk(k); true }
            None => {
                // finished: the counts become ordinary cached counts
                let b = self.build.take().unwrap();
                let mut c = self.counts.borrow_mut();
                c.insert(List::Albums, b.n[0]); c.insert(List::Artists, b.n[1]); c.insert(List::Tracks, b.n[2]);
                for (s, n) in b.sec_n.iter().enumerate() { c.insert(List::Section(s as u64), *n); }
                false
            }
        }
    }
    fn chunk(&mut self, k: usize) {
        let Some(mut b) = self.build.take() else { return };
        let (a, z) = (b.cur[k], b.cur[k] + CHUNK[k]);
        let c = SORT_COL[self.sort];
        let _ = self.db.execute_batch("BEGIN");
        match k {
            0 => {
                // albums in the page's order with a track that matches (a track's search text holds its album's too)
                let q = format!("SELECT al.id, al.section FROM albums al WHERE al.{c} >= ?1 AND al.{c} < ?2
                        AND EXISTS (SELECT 1 FROM tracks t WHERE t.album = al.id AND {}) ORDER BY al.{c}", b.tc);
                let rows: Vec<(u64, u64)> = self.db.prepare_cached(&q)
                    .and_then(|mut st| st.query_map(params![a, z], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()).unwrap_or_default();
                if let Ok(mut ins) = self.db.prepare_cached("INSERT INTO v_albums(rank, id, section, srank) VALUES(?1, ?2, ?3, ?4)") {
                    for (id, sec) in rows {
                        let sr = b.sec_n.get(sec as usize).copied().unwrap_or(0);
                        let _ = ins.execute(params![b.n[0], id, sec, sr]);
                        b.n[0] += 1;
                        if let Some(x) = b.sec_n.get_mut(sec as usize) { *x += 1; }
                    }
                }
                b.done[0] = z >= self.n_albums;
            }
            1 => {
                let q = format!("SELECT ar.id FROM artists ar WHERE ar.id >= ?1 AND ar.id < ?2 AND ({}) ORDER BY ar.id", b.arc);
                let rows: Vec<u64> = self.db.prepare_cached(&q).and_then(|mut st| st.query_map(params![a, z], |r| r.get(0))?.collect()).unwrap_or_default();
                if let Ok(mut ins) = self.db.prepare_cached("INSERT INTO v_artists(rank, id) VALUES(?1, ?2)") {
                    for id in rows { let _ = ins.execute(params![b.n[1], id]); b.n[1] += 1; }
                }
                b.done[1] = z >= self.n_artists;
            }
            _ => {
                let q = format!("SELECT t.id FROM tracks t JOIN albums al ON al.id = t.album WHERE t.id >= ?1 AND t.id < ?2 AND {} ORDER BY t.id", b.tc);
                let rows: Vec<u64> = self.db.prepare_cached(&q).and_then(|mut st| st.query_map(params![a, z], |r| r.get(0))?.collect()).unwrap_or_default();
                if let Ok(mut ins) = self.db.prepare_cached("INSERT INTO v_tracks(rank, id) VALUES(?1, ?2)") {
                    for id in rows { let _ = ins.execute(params![b.n[2], id]); b.n[2] += 1; }
                }
                b.done[2] = z >= self.n_tracks;
            }
        }
        let _ = self.db.execute_batch("COMMIT");
        b.cur[k] = z;
        self.build = Some(b);
    }

    // ---------- songs from outside the music folders

    /// A song from outside the music folders (the same one again for the same file). `now`: its tags are read now
    /// (None when the file can't be read); else it starts as its file name and the tags come later (outside_unread,
    /// outside_fill: a folder of a thousand songs mustn't hold the window while every file is read).
    pub fn outside_track(&self, p: &std::path::Path, now: bool) -> Option<u64> {
        if let Some(&i) = self.out.borrow().by_path.get(p) { return Some(OUTSIDE | i as u64); }
        let tg = if now { crate::scan::tags(p)? } else { crate::scan::Tags { title: String::new(), artist: String::new(), album: String::new(), album_artist: String::new(), year: String::new(), no: 0, secs: 0.0 } };
        let folder = p.parent().map(std::path::Path::to_path_buf).unwrap_or_default();
        let mut o = self.out.borrow_mut();
        let album = OUTSIDE | match o.albums.iter().position(|a| a.0 == folder) {
            Some(i) => i,
            None => {
                let name = folder.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let artist = if tg.album_artist.is_empty() { tg.artist.clone() } else { tg.album_artist.clone() };
                o.albums.push((folder, Rc::new(AlbumRow { title: if tg.album.is_empty() { name } else { tg.album.clone() }, artist, year: tg.year.clone(), section: 0, cover: None, n_tracks: 0, multi_disc: false })));
                o.albums.len() - 1
            }
        } as u64;
        let title = if tg.title.is_empty() { p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default() } else { tg.title };
        let format = p.extension().map(|e| e.to_string_lossy().to_ascii_uppercase()).unwrap_or_default();
        o.tracks.push((p.to_path_buf(), Rc::new(TrackRow { album, no: tg.no as u16, title, artist: tg.artist, secs: tg.secs as f32, format })));
        let i = o.tracks.len() - 1;
        o.by_path.insert(p.to_path_buf(), i);
        let id = OUTSIDE | (o.tracks.len() - 1) as u64;
        if !now { o.unread.push(id); }
        Some(id)
    }
    /// The songs from outside whose tags are still to be read (taken: whoever takes them reads them).
    pub fn outside_unread(&self) -> Vec<(u64, PathBuf)> {
        let mut o = self.out.borrow_mut();
        let ids = std::mem::take(&mut o.unread);
        ids.into_iter().filter_map(|id| o.tracks.get((id & !OUTSIDE) as usize).map(|t| (id, t.0.clone()))).collect()
    }
    /// A song's tags, read off the window's thread.
    pub fn outside_fill(&self, id: u64, tg: crate::scan::Tags) {
        let mut o = self.out.borrow_mut();
        let Some(t) = o.tracks.get_mut((id & !OUTSIDE) as usize) else { return };
        let title = if tg.title.is_empty() { t.1.title.clone() } else { tg.title };
        let (album, format) = (t.1.album, t.1.format.clone());
        // its album was made from the file name alone: the first tags that name it name it
        let ai = (album & !OUTSIDE) as usize;
        let artist = if tg.album_artist.is_empty() { tg.artist.clone() } else { tg.album_artist.clone() };
        o.tracks[(id & !OUTSIDE) as usize].1 = Rc::new(TrackRow { album, no: tg.no as u16, title, artist: tg.artist, secs: tg.secs as f32, format });
        if let Some(al) = o.albums.get(ai).map(|a| a.1.clone()).filter(|a| a.artist.is_empty() && a.year.is_empty() && (!tg.album.is_empty() || !artist.is_empty())) {
            o.albums[ai].1 = Rc::new(AlbumRow { title: if tg.album.is_empty() { al.title.clone() } else { tg.album }, artist, year: tg.year, section: al.section, cover: al.cover, n_tracks: al.n_tracks, multi_disc: al.multi_disc });
        }
    }
    /// The songs from outside, to carry over into a new library (a rescan keeps playing them).
    pub fn take_outside(&self) -> Outside { std::mem::take(&mut *self.out.borrow_mut()) }
    pub fn put_outside(&self, o: Outside) { *self.out.borrow_mut() = o; }

    // ---------- your marks on tracks (kept in the database)

    pub fn user(&self, track: u64) -> (bool, u8) {
        if is_outside(track) { return self.out.borrow().marks.get(&track).copied().unwrap_or((false, 0)); }
        self.db.prepare_cached("SELECT loved, rating FROM user_tracks WHERE track=?").and_then(|mut st| st.query_row([track], |r| Ok((r.get::<_, i64>(0)? != 0, r.get::<_, i64>(1)? as u8)))).unwrap_or((false, 0))
    }
    /// The last session (settings, queue, position) as key/value text.
    pub fn load_state(&self) -> HashMap<String, String> {
        let _ = self.db.execute("CREATE TABLE IF NOT EXISTS state(key TEXT PRIMARY KEY, value TEXT)", []);
        self.db.prepare("SELECT key, value FROM state").and_then(|mut s| s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()).unwrap_or_default()
    }
    pub fn save_state(&self, kv: &[(&str, String)]) {
        self.flush_plays();
        let _ = self.db.execute("CREATE TABLE IF NOT EXISTS state(key TEXT PRIMARY KEY, value TEXT)", []);
        let _ = self.db.execute_batch("BEGIN");
        for (k, v) in kv { let _ = self.db.execute("INSERT INTO state(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value=?2", params![k, v]); }
        let _ = self.db.execute_batch("COMMIT");
    }
    /// What the tag editor starts from: title, artist, album, album artist, year, track, disc, genre (as the
    /// library has them).
    pub fn tag_values(&self, t: u64) -> [String; 8] {
        self.db.query_row("SELECT t.title, t.artist, al.title, al.artist, al.year, t.no, t.disc, coalesce(t.genre, '') FROM tracks t JOIN albums al ON al.id = t.album WHERE t.id = ?1", [t], |r| {
            let num = |v: i64| if v > 0 { v.to_string() } else { String::new() };
            Ok([r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, num(r.get(5)?), num(r.get(6)?), r.get(7)?])
        }).unwrap_or_default()
    }
    /// The first genre a track is tagged with (Auto DJ's "Genre" choice).
    pub fn genre_of_track(&self, t: u64) -> Option<String> {
        if !self.v10 { return None; }
        let g: String = self.db.query_row("SELECT genre FROM tracks WHERE id=?", [t], |r| r.get(0)).ok()?;
        g.split("; ").next().map(str::to_string).filter(|s| !s.is_empty())
    }
    /// Songs Auto DJ may pick next (about `n`, at random): their artist, when last heard, and how much they're wanted
    /// (loved and highly rated more, often skipped less).
    pub fn dj_candidates(&self, from: DjFrom, n: usize) -> Vec<Cand> {
        self.flush_plays(); // (when a song was last heard counts)
        let cond = match from {
            DjFrom::Library => {
                // ids are dense: a random sample of them, without reading the whole table
                if self.n_tracks == 0 { return Vec::new(); }
                let mut x = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1) | 1;
                let ids: Vec<String> = (0..n).map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; (x % self.n_tracks).to_string() }).collect();
                format!("t.id IN ({})", ids.join(","))
            }
            DjFrom::Similar(seed) => {
                // the same artist, or a genre in common
                let (na, gn): (String, String) = self.db.query_row("SELECT na, coalesce(gn, '') FROM tracks WHERE id=?", [seed], |r| Ok((r.get(0)?, r.get(1)?))).unwrap_or_default();
                let mut c: Vec<String> = Vec::new();
                if !na.is_empty() && na != "unknownartist" { c.push(format!("t.na = '{na}'")); }
                for g in gn.split('|').filter(|g| !g.is_empty()) { c.push(format!("instr('|' || t.gn || '|', '|{g}|')")); }
                if c.is_empty() { return self.dj_candidates(DjFrom::Library, n); }
                format!("({}) AND t.id != {seed}", c.join(" OR "))
            }
            DjFrom::Genre(g) => { let g = norm(g); if g.is_empty() || !self.v10 { return Vec::new(); } format!("instr('|' || t.gn || '|', '|{g}|')") }
            DjFrom::Search(q) => { let q = Query::parse(q); if q.is_empty() { return Vec::new(); } self.track_cond(&q) }
        };
        let order = if matches!(from, DjFrom::Library) { "" } else { "ORDER BY random()" };
        let sql = format!("SELECT t.id, t.na, coalesce(u.rating, 0), coalesce(u.loved, 0), coalesce(u.plays, 0), coalesce(u.skips, 0), coalesce(u.last_played, 0)
            FROM tracks t JOIN albums al ON al.id = t.album LEFT JOIN user_tracks u ON u.track = t.id WHERE {cond} {order} LIMIT {n}");
        self.db.prepare(&sql).and_then(|mut st| st.query_map([], |r| {
            let (rating, loved, plays, skips): (i64, i64, i64, i64) = (r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?);
            let weight = (1.0 + rating as f64 * 0.6 + loved as f64 * 1.5) / (1.0 + skips as f64 / (plays as f64 + 1.0));
            Ok(Cand { id: r.get::<_, i64>(0)? as u64, artist: r.get(1)?, weight, last: r.get(6)? })
        })?.collect()).unwrap_or_default()
    }
    /// A genre's tracks (only those tagged with it), album by album in the genre's order.
    pub fn genre_tracks(&self, g: u64) -> Vec<u64> {
        if !self.v10 { return Vec::new(); }
        self.db.prepare_cached("SELECT t.id FROM genre_albums ga JOIN tracks t ON t.album = ga.album JOIN genres g ON g.id = ga.genre
                WHERE ga.genre = ?1 AND instr('|' || t.gn || '|', '|' || g.nn || '|') ORDER BY ga.pos, t.pos")
            .and_then(|mut st| st.query_map([g], |r| r.get::<_, i64>(0).map(|v| v as u64))?.collect()).unwrap_or_default()
    }
    /// A track listened to: `whole` (past half of it, or four minutes) counts a play and when it was, else a skip.
    /// Noted now, written a moment later with any others (flush_plays): a write waits for the disk, and a track
    /// change mustn't.
    pub fn played(&self, track: u64, whole: bool) {
        if is_outside(track) { return; }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
        self.plays.borrow_mut().push((track, whole, now));
    }
    /// One of Home's rows, in its order (at most 120 albums):
    /// - Added: the newest albums; its first ones are the latest batch (those added within a day of the newest).
    /// - Played: the albums played most recently.
    /// - Most: the albums played most, by the plays of their songs.
    pub fn shelf(&self, k: Shelf) -> std::rc::Rc<Vec<u64>> {
        if let Some(v) = self.shelves.borrow().get(&k) { return v.clone(); }
        let q = match k {
            Shelf::Added => "SELECT id FROM albums ORDER BY added DESC, id DESC LIMIT 120",
            Shelf::Played => "SELECT t.album FROM user_tracks u JOIN tracks t ON t.id = u.track WHERE u.last_played > 0 GROUP BY t.album ORDER BY max(u.last_played) DESC LIMIT 120",
            Shelf::Most => "SELECT t.album FROM user_tracks u JOIN tracks t ON t.id = u.track WHERE u.plays > 0 GROUP BY t.album ORDER BY sum(u.plays) DESC, max(u.last_played) DESC LIMIT 120",
        };
        let v: Vec<u64> = self.db.prepare(q).and_then(|mut s| s.query_map([], |r| r.get(0))?.collect()).unwrap_or_default();
        let v = std::rc::Rc::new(v);
        self.shelves.borrow_mut().insert(k, v.clone());
        v
    }
    /// How many of the newest albums came in the latest batch: added within a day of the newest one.
    pub fn latest_batch(&self) -> u64 {
        self.db.query_row("SELECT count(*) FROM albums WHERE added >= (SELECT max(added) FROM albums) - 86400", [], |r| r.get(0)).unwrap_or(0)
    }
    /// Albums without a cover (Home's line of things to fix).
    pub fn n_no_cover(&self) -> u64 { self.q1("SELECT count(*) FROM albums WHERE cover < 0", 0) }
    /// Whether plays noted at least `secs` ago are waiting to be written.
    pub fn plays_waiting(&self, secs: i64) -> bool {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
        self.plays.borrow().first().is_some_and(|p| now - p.2 >= secs)
    }
    /// Writes the noted plays and skips, together (one wait for the disk).
    pub fn flush_plays(&self) {
        let v = std::mem::take(&mut *self.plays.borrow_mut());
        if v.is_empty() { return; }
        let _ = self.db.execute_batch("BEGIN");
        for (track, whole, at) in v {
            let _ = self.db.execute("INSERT OR IGNORE INTO user_tracks(track) VALUES(?1)", [track]);
            let _ = if whole { self.db.execute("UPDATE user_tracks SET plays = coalesce(plays, 0) + 1, last_played = ?2 WHERE track = ?1", params![track, at]) }
                else { self.db.execute("UPDATE user_tracks SET skips = coalesce(skips, 0) + 1 WHERE track = ?1", [track]) };
        }
        let _ = self.db.execute_batch("COMMIT");
        self.shelves.borrow_mut().clear(); // Home's played rows change with them
    }
    /// A smart list's tracks (at most `max`), in its order.
    pub fn smart(&self, k: Smart, max: u64) -> Vec<u64> {
        self.flush_plays(); // (the lists of plays count the ones just heard)
        let u = "LEFT JOIN user_tracks u ON u.track = t.id";
        let q = match k {
            // the 50 newest albums' tracks, album by album
            Smart::RecentlyAdded => format!("SELECT t.id FROM tracks t JOIN (SELECT id, added FROM albums ORDER BY added DESC, id LIMIT 50) al ON al.id = t.album ORDER BY al.added DESC, al.id, t.pos LIMIT {max}"),
            Smart::MostPlayed => format!("SELECT t.id FROM tracks t {u} WHERE u.plays > 0 ORDER BY u.plays DESC, u.last_played DESC LIMIT {max}"),
            Smart::RecentlyPlayed => format!("SELECT t.id FROM tracks t {u} WHERE u.last_played > 0 ORDER BY u.last_played DESC LIMIT {max}"),
            Smart::NeverPlayed => format!("SELECT t.id FROM tracks t {u} WHERE coalesce(u.plays, 0) = 0 ORDER BY t.id LIMIT {max}"),
            Smart::Loved => format!("SELECT t.id FROM tracks t {u} WHERE u.loved = 1 ORDER BY t.id LIMIT {max}"),
            Smart::TopRated => format!("SELECT t.id FROM tracks t {u} WHERE u.rating >= 4 ORDER BY u.rating DESC, t.id LIMIT {max}"),
            Smart::MissingTags => if self.v10 { format!("SELECT id FROM tracks WHERE tagless != 0 ORDER BY id LIMIT {max}") } else { return Vec::new() },
            Smart::NoCover => format!("SELECT t.id FROM tracks t JOIN albums al ON al.id = t.album WHERE al.cover < 0 ORDER BY t.id LIMIT {max}"),
            // the same title by the same artist, lengths within two seconds: every copy, side by side
            Smart::Duplicates => format!("SELECT t.id FROM tracks t JOIN (SELECT nt, na FROM tracks WHERE nt != '' GROUP BY nt, na HAVING count(*) > 1 AND max(secs) - min(secs) < 2) d
                ON d.nt = t.nt AND d.na = t.na ORDER BY t.na, t.nt, t.id LIMIT {max}"),
        };
        self.db.prepare(&q).and_then(|mut st| st.query_map([], |r| r.get::<_, i64>(0).map(|v| v as u64))?.collect()).unwrap_or_default()
    }
    /// Files the last scan couldn't read: (path, why).
    pub fn problems(&self) -> Vec<(String, String)> {
        self.db.prepare("SELECT path, why FROM problems ORDER BY path").and_then(|mut st| st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()).unwrap_or_default()
    }
    /// The tracks a typed search finds (for a saved search: a smart playlist), in the Tracks tab's order.
    pub fn query_tracks(&self, raw: &str, max: u64) -> Vec<u64> {
        let q = Query::parse(raw);
        if q.is_empty() { return Vec::new(); }
        let tc = self.track_cond(&q);
        self.db.prepare(&format!("SELECT t.id FROM tracks t JOIN albums al ON al.id = t.album WHERE {tc} ORDER BY t.id LIMIT {max}"))
            .and_then(|mut st| st.query_map([], |r| r.get::<_, i64>(0).map(|v| v as u64))?.collect()).unwrap_or_default()
    }
    pub fn set_user(&self, track: u64, loved: bool, rating: u8) {
        if is_outside(track) { self.out.borrow_mut().marks.insert(track, (loved, rating)); return; }
        let _ = self.db.execute("INSERT INTO user_tracks(track, loved, rating) VALUES(?1, ?2, ?3) ON CONFLICT(track) DO UPDATE SET loved=?2, rating=?3", params![track, loved as i64, rating as i64]);
    }
}
