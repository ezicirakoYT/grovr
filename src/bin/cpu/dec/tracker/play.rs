//! The sequencer: order list → patterns → rows → ticks, the per-channel state the effects work on, and song-end
//! detection (a row reached again in the same pattern-loop state means the song has looped: it ends there).
//! Effects are in fx.rs, note / instrument handling in note.rs, the per-tick voice update in voice.rs.
use super::song::*;
use std::collections::HashSet;

pub const RATE: u32 = 44100;
/// Pattern channels are 0..chans; NNA background voices follow, up to this many voices in all.
pub const MAX_VOICES: usize = 256;

#[derive(Clone, Default)]
pub struct Chan {
    // ---- what the voice plays
    pub smp: usize,
    /// ProTracker: the sample to switch to when the current loop ends (0 none)
    pub swap: usize,
    /// ProTracker: sample start moved by 9xx (frames), kept for notes without an instrument number; or past the end
    pub pt_off: usize,
    pub pt_past: bool,
    pub ins: usize,
    /// sample playing (has data and hasn't run off its end)
    pub active: bool,
    /// 32.32 frame position, and the increment per output frame (negative while going backwards)
    pub pos: i64,
    pub inc: i64,
    /// the loop was passed at least once (interpolation then reads loop-wrapped neighbours)
    pub wrapped: bool,
    pub key_off: bool,
    pub fading: bool,
    /// 0..=65536
    pub fade_vol: i32,
    /// note fade out speed per tick (65536 scale), from the instrument
    pub fadeout: i32,
    /// note as played (after the instrument's note map), 1..=120
    pub note: u8,
    /// the note last given in the pattern (for instrument maps, retrig)
    pub new_note: u8,
    pub period: i32,
    pub porta_dest: i32,
    pub c5: u32,
    pub finetune: i32,
    /// 0..=256
    pub vol: i32,
    /// the final volume of the last tick on a 14-bit scale (for choosing voices to replace)
    pub real_vol: i32,
    /// sample × instrument global volume, 0..=64
    pub ins_vol: i32,
    /// channel volume 0..=64
    pub cvol: i32,
    /// 0..=256
    pub pan: i32,
    pub surround: bool,
    /// IT: the channel panning to restore at the next note (an instrument / sample default replaced it)
    pub restore_pan: Option<i32>,
    /// random volume / panning swing applied at the note start (IT)
    pub vol_swing: i32,
    pub pan_swing: i32,
    pub cut_swing: i32,
    pub res_swing: i32,

    // ---- per-tick results for the mixer
    pub out_l: f32,
    pub out_r: f32,
    pub cur_l: f32,
    pub cur_r: f32,
    /// ramp start for the current tick, and samples left in the ramp
    pub ramp_n: u32,
    pub ramp_dl: f32,
    pub ramp_dr: f32,
    pub fast_ramp: bool,
    /// fresh note: start from silence
    pub new_voice: bool,

    // ---- row state
    pub cell: Cell,
    pub cmd: Cmd,
    pub param: u8,
    pub vibrato_on: bool,
    pub tremolo_on: bool,
    pub panbrello_on: bool,
    pub porta_on: bool,
    pub first_tick: bool,

    // ---- effect memories
    pub m_porta_up: u8,
    pub m_porta_down: u8,
    pub m_fine_porta: u8,
    pub m_xfine_porta: u8,
    pub porta_speed: i32,
    pub m_volslide: u8,
    pub m_fine_vol: u8,
    pub m_vcol: u8,
    pub m_offset: u8,
    pub m_hi_offset: u32,
    pub m_arp: u8,
    pub m_retrig: u8,
    pub m_tremor: u8,
    pub m_chvolslide: u8,
    pub m_gvolslide: u8,
    pub m_panslide: u8,
    pub m_midi: u8,
    pub retrig_count: i32,
    pub tremor_count: i32,
    pub tremor_mute: bool,
    pub vib_type: u8,
    pub vib_pos: i32,
    pub vib_speed: i32,
    pub vib_depth: i32,
    pub trem_type: u8,
    pub trem_pos: i32,
    pub trem_speed: i32,
    pub trem_depth: i32,
    pub pb_type: u8,
    pub pb_pos: i32,
    pub pb_speed: i32,
    pub pb_depth: i32,
    pub pb_offset: i32,
    pub glissando: bool,
    pub loop_row: usize,
    pub loop_count: i32,
    /// tick of a pending note cut (SCx / ECx) and key off (Kxx)
    pub cut_tick: i32,
    pub off_tick: i32,
    pub arp_steps: i32,

    // ---- envelopes and auto-vibrato
    pub venv_pos: i32,
    pub penv_pos: i32,
    pub fenv_pos: i32,
    pub venv_on: bool,
    pub penv_on: bool,
    pub fenv_on: bool,
    pub av_pos: i32,
    pub av_amp: i32,

    // ---- resonant filter
    pub cutoff: u8,
    pub reso: u8,
    pub filt_mode: u8,
    pub filt_on: bool,
    pub fa0: f32,
    pub fb0: f32,
    pub fb1: f32,
    pub fhp: bool,
    pub fy: [f32; 4],
    pub filt_reset: bool,

    // ---- NNA
    pub nna: u8,
    /// for background voices: 1 + the pattern channel they came from (0 = a pattern channel)
    pub master: usize,
    pub macro_sf: u8,
}

/// Where playback stands in the song (enough to resume).
#[derive(Clone)]
pub struct Player {
    pub song: std::sync::Arc<Song>,
    pub ch: Vec<Chan>,
    pub order: usize,
    pub row: usize,
    pub pat: usize,
    pub next_order: usize,
    pub next_row: usize,
    pub tick: u32,
    pub speed: u32,
    pub tempo: u32,
    /// 0..=256 (IT 0..128 × 2, others 0..64 × 4)
    pub gvol: i32,
    pub pattern_delay: u32,
    pub frame_delay: u32,
    pub row_ticks: u32,
    pub first_tick: bool,
    pub ended: bool,
    pub visited: HashSet<(u16, u16, u64)>,
    pub break_row: Option<usize>,
    pub pos_jump: Option<usize>,
    pub loop_jump: Option<usize>,
    pub rnd: u32,
    /// samples in the tick just processed
    pub tick_len: usize,
    /// total ticks processed (for the runaway cap)
    pub ticks: u64,
    pub samples: u64,
    pub midi: Midi,
    /// gain applied to every voice (format pre-amp)
    pub master: f32,
    /// sequencing only (length probes): no voice updates
    pub fast: bool,
}

#[derive(Clone)]
pub struct Midi {
    /// SF0..SFF parametered macros and Z80..ZFF fixed macros, as parsed "kind" (0 none, 1 cutoff, 2 resonance, 3 filter mode) + fixed value
    pub sfx: [(u8, i16); 16],
    pub zxx: [(u8, i16); 128],
}
impl Midi {
    pub fn default_it() -> Midi {
        let mut m = Midi { sfx: [(0, -1); 16], zxx: [(0, 0); 128] };
        m.sfx[0] = (1, -1);
        for i in 0..16 { m.zxx[i] = (2, (i * 8) as i16); }
        m
    }
    /// Reads one macro string ("F0F000z", "F0F001 40", …) into what it does.
    pub fn parse(s: &str) -> (u8, i16) {
        // ASCII only (byte-indexed below)
        let t: Vec<u8> = s.bytes().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_uppercase()).collect();
        if t.len() < 7 || &t[..4] != b"F0F0" { return (0, 0); }
        let kind = match &t[4..6] { b"00" => 1, b"01" => 2, b"02" => 3, _ => 0 };
        if kind == 0 { return (0, 0); }
        if t[6] == b'Z' { return (kind, -1); }
        let hex = |c: u8| (c as char).to_digit(16).unwrap_or(0) as i16;
        let v = if t.len() >= 8 { hex(t[6]) * 16 + hex(t[7]) } else { hex(t[6]) };
        (kind, v)
    }
}

impl Player {
    pub fn new(song: std::sync::Arc<Song>, midi: Midi) -> Player {
        let n = song.chans;
        let mut ch = vec![Chan::default(); n];
        for (i, c) in ch.iter_mut().enumerate() {
            c.pan = song.chan_pan.get(i).copied().unwrap_or(128) as i32;
            c.cvol = song.chan_vol.get(i).copied().unwrap_or(64) as i32;
            c.surround = song.chan_surround.get(i).copied().unwrap_or(false);
            c.cutoff = 0x7F;
            c.fade_vol = 65536;
            c.cut_tick = -1;
            c.off_tick = -1;
        }
        let master = master_gain(&song);
        let gvol = song.gvol.min(128) as i32 * 2;
        let mut p = Player {
            speed: song.speed.max(1), tempo: song.tempo.clamp(32, 999), gvol, song, ch, order: 0, row: 0, pat: 0, next_order: 0, next_row: 0,
            tick: 0, pattern_delay: 0, frame_delay: 0, row_ticks: 0, first_tick: true, ended: false, visited: HashSet::new(),
            break_row: None, pos_jump: None, loop_jump: None, rnd: 0x1234_5678, tick_len: 0, ticks: 0, samples: 0, midi, master, fast: false,
        };
        p.row_ticks = 0; // forces a new row on the first tick
        p
    }

    pub fn is_it(&self) -> bool { self.song.kind == Kind::It }
    pub fn is_xm(&self) -> bool { self.song.kind == Kind::Xm }
    pub fn is_mod(&self) -> bool { self.song.kind == Kind::Mod }
    pub fn is_s3m(&self) -> bool { self.song.kind == Kind::S3m }

    /// Samples per tick at the current tempo (classic tempo mode: rate × 2.5 / tempo, truncated).
    pub fn samples_per_tick(&self) -> usize {
        let t = self.tempo.max(1) as u64;
        (RATE as u64 * 5 / (2 * t)) as usize
    }

    /// The pattern-loop state of all channels (part of the key a visited row is remembered by).
    fn loop_state(&self) -> u64 {
        let mut h = 0u64;
        for c in &self.ch[..self.song.chans] {
            h = h.wrapping_mul(0x100_0000_01B3).wrapping_add(c.loop_count as u64 * 131 + c.loop_row as u64 + 1);
        }
        h
    }

    /// Moves to the next row; false when the song has ended.
    fn new_row(&mut self) -> bool {
        let song = self.song.clone();
        // where the previous row's effects send us
        let mut order = self.next_order;
        let mut row = self.next_row;
        let mut guard = 0;
        loop {
            guard += 1;
            if guard > 70000 { return false; }
            if order >= song.orders.len() { return false; }
            let p = song.orders[order];
            if p == 0xFFFF { return false; }
            if p == 0xFFFE || (p as usize >= song.patterns.len() && song.kind != Kind::Xm && song.kind != Kind::Mod) {
                // skip markers; missing patterns of S3M / IT are skipped too (a break's row is kept)
                order += 1;
                continue;
            }
            break;
        }
        let pat = song.orders[order] as usize;
        if row >= song.pat_rows(pat) { row = 0; }
        // a new order resets pattern loops (ProTracker keeps the loop start)
        if order != self.order || self.ticks == 0 {
            for c in self.ch[..song.chans].iter_mut() { if song.kind != Kind::Mod { c.loop_row = 0; } c.loop_count = 0; }
        }
        // song end: a row reached again in the same pattern-loop state
        let key = (order as u16, row as u16, self.loop_state());
        if !self.visited.insert(key) { return false; }
        if self.visited.len() > 2_000_000 { return false; }
        self.order = order;
        self.row = row;
        self.pat = pat;
        self.next_order = order;
        self.next_row = row + 1;
        if self.next_row >= song.pat_rows(pat) { self.next_order = order + 1; self.next_row = 0; }
        self.pattern_delay = 0;
        self.frame_delay = 0;
        for i in 0..song.chans {
            let cell = song.cell(pat, row, i);
            let c = &mut self.ch[i];
            c.cell = cell;
            c.vibrato_on = false;
            c.tremolo_on = false;
            c.panbrello_on = false;
            c.porta_on = false;
            c.cmd = cell.cmd;
            c.param = cell.param;
            c.cut_tick = -1;
            c.off_tick = -1;
            if c.cmd != Cmd::Arpeggio { c.arp_steps = 0; }
        }
        true
    }

    /// Processes one tick: false once the song is over. `tick_len` then says how many frames the tick lasts.
    pub fn tick(&mut self) -> bool {
        if self.ended { return false; }
        self.ticks += 1;
        // cap runaway songs (libopenmpt-like: they end after a long time)
        if self.samples > RATE as u64 * 60 * 90 { self.ended = true; return false; }
        self.tick += 1;
        if self.tick >= self.row_ticks || self.ticks == 1 {
            if !self.new_row() { self.ended = true; return false; }
            self.tick = 0;
            self.row_ticks = self.speed.max(1);
        }
        let speed = self.speed.max(1);
        let rep = speed + self.frame_delay;
        self.first_tick = self.tick == 0;
        // the tick lasts as the tempo stood before its effects (a tempo change counts from the next tick)
        self.tick_len = self.samples_per_tick();
        if self.tick != 0 && !(self.is_mod() || self.is_xm()) && self.row_ticks > rep && self.tick % rep == 0 {
            // IT / S3M: each repetition of a pattern-delayed row starts with a "first tick"
            self.first_tick = true;
        }
        self.process_effects();
        // 4-channel MODs (ProTracker's CIA timing) take a new tempo from the next tick; the rest at once
        if !(self.is_mod() && self.song.chans == 4) { self.tick_len = self.samples_per_tick(); }
        // pattern delay / fine pattern delay set on this row's first tick lengthen it
        if self.tick == 0 { self.row_ticks = (self.speed.max(1) + self.frame_delay) * (self.pattern_delay + 1); }
        if self.tick == 0 || self.first_tick { self.navigate(); }
        if !self.fast { self.update_voices(); }
        self.samples += self.tick_len as u64;
        true
    }

    /// Applies this row's jumps (pattern loop, position jump, pattern break) to where the next row comes from.
    fn navigate(&mut self) {
        let song = self.song.clone();
        if let Some(r) = self.loop_jump.take() {
            // a pattern loop wins over breaks and jumps on the same row
            self.next_order = self.order;
            self.next_row = r;
            self.break_row = None;
            self.pos_jump = None;
            return;
        }
        if self.pos_jump.is_none() && self.break_row.is_none() { return; }
        let o = self.pos_jump.take();
        let b = self.break_row.take();
        let mut order = o.unwrap_or(self.order + 1);
        let mut row = b.unwrap_or(0);
        // a jump past the end of the order list: the song restarts (and so ends: its first row was played)
        if order >= song.orders.len() { order = 0; row = 0; }
        self.next_order = order;
        self.next_row = row;
    }
}

/// The gain applied to all voices: the format's sample pre-amp (libopenmpt's "compatible" mix levels:
/// 64 = 0.5 at full channel and global volume).
fn master_gain(song: &Song) -> f32 {
    let preamp = match song.kind {
        Kind::Mod => (256 / song.chans.max(1) as u32).clamp(32, 128),
        Kind::Xm => 48,
        // (a mono S3M plays at about 0.73 of its master volume in libopenmpt, measured)
        Kind::S3m => { let mv = (song.mixvol & 0x7F).max(16); if song.mixvol & 0x80 != 0 { mv } else { (mv * 73 + 50) / 100 } }
        Kind::It => song.mixvol.min(128),
    };
    0.5 * preamp as f32 / 64.0
}
