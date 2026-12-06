//! The loaded module, the same shape for every format: samples, instruments, patterns of cells and the order list.
//! Effects are translated by the loaders into one command set (`Cmd`), with the format kept in `Song::kind` so the
//! player can apply each tracker's quirks.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind { Mod, S3m, Xm, It }

/// Notes: 1..=120 (C-0 .. B-9; C-5 = 61 plays a sample at its C-5 speed), and these specials.
pub const NOTE_FADE: u8 = 253;
pub const NOTE_CUT: u8 = 254;
pub const NOTE_OFF: u8 = 255;

/// The effect column, one set for all formats.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[repr(u8)]
pub enum Cmd {
    #[default]
    None,
    Arpeggio, PortaUp, PortaDown, TonePorta, Vibrato, TonePortaVol, VibratoVol, Tremolo, Pan8, Offset, VolSlide,
    PosJump, Volume, PatBreak, Retrig, Speed, Tempo, Tremor, ModEx, S3mEx, ChanVol, ChanVolSlide, GlobalVol,
    GlobalVolSlide, KeyOff, FineVibrato, Panbrello, XFinePorta, PanSlide, EnvPos, Midi,
}

/// The volume column.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[repr(u8)]
pub enum VCmd {
    #[default]
    None,
    Volume, Pan, VolUp, VolDown, FineVolUp, FineVolDown, VibSpeed, VibDepth, PanLeft, PanRight, TonePorta, PortaUp,
    PortaDown, Offset,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Cell { pub note: u8, pub ins: u8, pub vcmd: VCmd, pub vol: u8, pub cmd: Cmd, pub param: u8 }

pub struct Pattern { pub rows: usize, pub cells: Vec<Cell> }

#[derive(Clone, Default)]
pub struct Sample {
    /// Normalized frames (mono, or interleaved L R), with `PAD` zero frames before and after.
    pub data: Vec<f32>,
    pub stereo: bool,
    pub len: usize,
    pub loop_on: bool, pub pingpong: bool, pub ls: usize, pub le: usize,
    pub sus_on: bool, pub sus_pingpong: bool, pub ss: usize, pub se: usize,
    /// Playback rate of C-5 (S3M / IT); for MOD / XM derived from finetune & relative note.
    pub c5: u32,
    /// MOD: −8..7; XM: −128..127.
    pub finetune: i32,
    /// XM relative note.
    pub relnote: i32,
    /// 0..=64
    pub vol: u16,
    /// IT sample global volume 0..=64
    pub gvol: u16,
    /// default panning 0..=256, if set
    pub pan: Option<u16>,
    /// auto-vibrato: type, sweep, depth, rate
    pub vib: (u8, u8, u8, u8),
}
/// zero frames kept around sample data so interpolation taps can read past either end
pub const PAD: usize = 8;
impl Sample {
    pub fn set_mono(&mut self, v: Vec<f32>) {
        self.len = v.len();
        self.stereo = false;
        let mut d = vec![0.0; v.len() + 2 * PAD];
        d[PAD..PAD + v.len()].copy_from_slice(&v);
        self.data = d;
    }
    pub fn set_stereo(&mut self, l: Vec<f32>, r: Vec<f32>) {
        let n = l.len().min(r.len());
        self.len = n;
        self.stereo = true;
        let mut d = vec![0.0; 2 * (n + 2 * PAD)];
        for i in 0..n { d[2 * (PAD + i)] = l[i]; d[2 * (PAD + i) + 1] = r[i]; }
        self.data = d;
    }
    /// Checks loop points against the length (dropping bad loops).
    pub fn sanitize(&mut self) {
        if self.le > self.len { self.le = self.len; }
        if self.loop_on && (self.ls >= self.le || self.le - self.ls < 1) { self.loop_on = false; }
        if self.se > self.len { self.se = self.len; }
        if self.sus_on && (self.ss >= self.se) { self.sus_on = false; }
        if self.vol > 64 { self.vol = 64; }
        if self.gvol > 64 { self.gvol = 64; }
    }
}

#[derive(Clone, Default)]
pub struct Env {
    pub on: bool, pub loop_on: bool, pub sus_on: bool, pub carry: bool,
    /// pitch envelope used as a filter envelope (IT)
    pub filter: bool,
    /// (tick, value): volume 0..64, panning / pitch −32..32
    pub pts: Vec<(u16, i16)>,
    pub lb: usize, pub le: usize, pub sb: usize, pub se: usize,
}

#[derive(Clone)]
pub struct Instrument {
    /// per note (0-based): (note to play 1..120, sample index; 0 = none)
    pub keymap: [(u8, u16); 120],
    pub venv: Env, pub penv: Env, pub fenv: Env,
    pub fadeout: u32,
    /// 0..=64 (IT instrument global volume)
    pub gvol: u16,
    pub pan: Option<u16>,
    pub nna: u8, pub dct: u8, pub dca: u8,
    pub pps: i8, pub ppc: u8,
    pub rv: u8, pub rp: u8,
    /// IT filter: cutoff / resonance, bit 7 = set
    pub cutoff: u8, pub reso: u8,
}
impl Default for Instrument {
    fn default() -> Self {
        Instrument { keymap: [(0, 0); 120], venv: Env::default(), penv: Env::default(), fenv: Env::default(), fadeout: 0, gvol: 64, pan: None, nna: 0, dct: 0, dca: 0, pps: 0, ppc: 60, rv: 0, rp: 0, cutoff: 0, reso: 0 }
    }
}

pub struct Song {
    pub kind: Kind,
    pub title: String,
    pub chans: usize,
    /// pattern numbers; 0xFFFF = end of song, 0xFFFE = skip marker
    pub orders: Vec<u16>,
    pub patterns: Vec<Pattern>,
    /// index 0 unused
    pub samples: Vec<Sample>,
    /// index 0 unused; empty when the module plays samples directly
    pub instruments: Vec<Instrument>,
    pub speed: u32, pub tempo: u32,
    /// initial global volume 0..=128 (IT scale; other formats are converted)
    pub gvol: u32,
    /// IT mixing volume / S3M master volume (sample pre-amp)
    pub mixvol: u32,
    pub chan_pan: Vec<u16>, pub chan_vol: Vec<u16>, pub chan_surround: Vec<bool>, pub chan_mute: Vec<bool>,
    pub linear: bool,
    /// IT: old effects, compatible Gxx; S3M: fast volume slides (ST3.00), Amiga limits
    pub old_fx: bool, pub compat_gxx: bool, pub fast_slides: bool, pub amiga_limits: bool,
    /// IT: tracker version (cwtv / cmwt)
    pub cwtv: u16, pub cmwt: u16,
    /// 4-channel ProTracker-style MOD (Amiga period limits, PT quirks)
    pub pt_mode: bool,
    /// MOD: the "restart" position (unused for song end)
    pub restart: usize,
    /// XM: made with FT2 (not another tracker)
    pub ft2: bool,
    /// MPTM file
    pub mptm: bool,
    /// S3M: made with Scream Tracker 3 (affects some quirks)
    pub st3: bool,
}
impl Song {
    pub fn new(kind: Kind) -> Song {
        Song {
            kind, title: String::new(), chans: 0, orders: Vec::new(), patterns: Vec::new(), samples: vec![Sample::default()],
            instruments: Vec::new(), speed: 6, tempo: 125, gvol: 128, mixvol: 48, chan_pan: Vec::new(), chan_vol: Vec::new(),
            chan_surround: Vec::new(), chan_mute: Vec::new(), linear: false, old_fx: false, compat_gxx: false, fast_slides: false,
            amiga_limits: false, cwtv: 0, cmwt: 0, pt_mode: false, restart: 0, ft2: false, mptm: false, st3: false,
        }
    }
    pub fn cell(&self, pat: usize, row: usize, ch: usize) -> Cell {
        match self.patterns.get(pat) {
            Some(p) if row < p.rows && ch < self.chans => p.cells[row * self.chans + ch],
            _ => Cell::default(),
        }
    }
    pub fn pat_rows(&self, pat: usize) -> usize { self.patterns.get(pat).map_or(64, |p| p.rows) }
}

/// Bounds-checked little/big-endian reads over the file bytes.
pub struct Rd<'a> { pub d: &'a [u8] }
impl<'a> Rd<'a> {
    pub fn u8(&self, o: usize) -> u8 { self.d.get(o).copied().unwrap_or(0) }
    pub fn u16le(&self, o: usize) -> u16 { u16::from_le_bytes([self.u8(o), self.u8(o + 1)]) }
    pub fn u32le(&self, o: usize) -> u32 { u32::from_le_bytes([self.u8(o), self.u8(o + 1), self.u8(o + 2), self.u8(o + 3)]) }
    pub fn u16be(&self, o: usize) -> u16 { u16::from_be_bytes([self.u8(o), self.u8(o + 1)]) }
    pub fn bytes(&self, o: usize, n: usize) -> &'a [u8] {
        let s = o.min(self.d.len());
        let e = o.saturating_add(n).min(self.d.len());
        &self.d[s..e]
    }
    pub fn text(&self, o: usize, n: usize) -> String {
        let b = self.bytes(o, n);
        let b = &b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())];
        b.iter().map(|&c| if c < 32 { ' ' } else if c < 128 { c as char } else { char::from_u32(c as u32).unwrap_or(' ') }).collect::<String>().trim().to_string()
    }
}
