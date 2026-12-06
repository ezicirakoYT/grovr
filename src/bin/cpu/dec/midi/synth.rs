//! The General MIDI synthesizer: 16 channels driving up to `MAX_VOICES` sample voices (stealing the quietest
//! when full), each a bank region's sample resampled by 4-point Hermite interpolation, looped as the region says,
//! shaped by the volume envelope (delay / attack / hold / decay / sustain / release, attack linear in amplitude and
//! the rest linear in dB), pitch-modulated by the modulation envelope and the LFOs (the mod wheel adding vibrato),
//! optionally low-pass filtered, panned, and sent to a reverb and a chorus.
//!
//! Rendering runs in blocks of `BLOCK` frames on a grid fixed to the song's frame 0, so the output never depends on
//! how it is read: control values (envelope levels, pitch, pan, volume) are computed once per block (gain is
//! ramped across it), while note-ons and note-offs take effect on their exact frame inside a block.
use super::bank::{secs, Bank, Env, LoopMode, Region};
use super::smf::Ev;
use super::RATE;
use std::f32::consts::PI;
use std::sync::Arc;

pub const BLOCK: usize = 64;

/// Polyphony: voices sounding at once (beyond this the quietest / released ones are cut, with a 5 ms fade).
pub const MAX_VOICES: usize = 128;
/// Voices fading out after being cut, on top of `MAX_VOICES`.
const MAX_DYING: usize = 64;
/// Overall output gain before the soft limiter (a full GM arrangement lands around −10 … −3 dBFS).
const MASTER_GAIN: f32 = 0.55;

fn n_samples(tc: f32) -> u32 { (secs(tc).min(100.0) * RATE as f32).round() as u32 }
fn db_amp(db: f32) -> f32 { (db * (std::f32::consts::LN_10 / 20.0)).exp() }
/// The GM volume curve (CC7, CC11, velocity): 40·log10(x/127) dB.
fn curve_db(x: u8) -> f32 {
    static T: std::sync::OnceLock<[f32; 128]> = std::sync::OnceLock::new();
    T.get_or_init(|| std::array::from_fn(|i| if i == 0 { -200.0 } else { 40.0 * (i as f32 / 127.0).log10() }))[x as usize & 127]
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Stage { Delay, Attack, Hold, Decay, Sustain, Release, Done }

/// An envelope in progress. The volume envelope keeps its level as attenuation in dB (`db`, attack aside, where
/// `lvl` is amplitude); the modulation envelope as a level 0…1 in `lvl` (`linear`).
#[derive(Clone, Copy, Debug)]
struct EnvRt {
    stage: Stage, left: u32, lvl: f32, db: f32,
    attack_rate: f32, hold: u32, decay_rate: f32, sus: f32, release_rate: f32, range: f32, linear: bool,
}
impl EnvRt {
    fn new(e: &Env, key: u8, vel: u8, range: f32, linear: bool) -> EnvRt {
        let k = key as f32 - e.key_center;
        let attack = n_samples(e.attack + e.vel_attack * vel as f32 / 128.0);
        let hold = n_samples(e.hold + e.key_hold * k);
        let decay = n_samples(e.decay + e.key_decay * k);
        let release = n_samples(e.release).max(44);
        let span = if linear { 1.0 } else { range };
        let mut s = EnvRt {
            stage: Stage::Delay, left: n_samples(e.delay), lvl: 0.0, db: 0.0,
            attack_rate: if attack == 0 { f32::INFINITY } else { 1.0 / attack as f32 },
            hold, decay_rate: if decay == 0 { f32::INFINITY } else { span / decay as f32 },
            sus: e.sustain, release_rate: span / release as f32, range, linear,
        };
        s.advance(0);
        s
    }
    /// The output: amplitude (volume envelope) or level (modulation envelope).
    fn out(&self) -> f32 {
        if self.linear { return self.lvl; }
        match self.stage { Stage::Delay | Stage::Done => 0.0, Stage::Attack => self.lvl, _ => db_amp(-self.db) }
    }
    fn release(&mut self) {
        if matches!(self.stage, Stage::Release | Stage::Done) { return; }
        if !self.linear {
            if matches!(self.stage, Stage::Delay | Stage::Attack) { self.db = -20.0 * self.lvl.max(1e-5).log10(); }
        } else if self.stage == Stage::Delay { self.lvl = 0.0; }
        self.stage = Stage::Release;
    }
    /// Release within ~5 ms (a stolen voice, an exclusive class cut, all sound off).
    fn kill(&mut self) {
        self.release();
        if !self.linear { self.release_rate = self.release_rate.max(self.range / 220.0); }
    }
    /// Moves the envelope on by n samples (n = 0 settles zero-length stages).
    fn advance(&mut self, mut n: u32) {
        loop {
            match self.stage {
                Stage::Delay => {
                    let k = n.min(self.left);
                    self.left -= k; n -= k;
                    if self.left > 0 { return; }
                    self.stage = Stage::Attack;
                    self.lvl = 0.0;
                }
                Stage::Attack => {
                    if self.attack_rate.is_infinite() { self.lvl = 1.0; } else {
                        let need = ((1.0 - self.lvl) / self.attack_rate).ceil().max(0.0) as u32;
                        let k = n.min(need);
                        self.lvl += k as f32 * self.attack_rate;
                        n -= k;
                        if k < need { return; }
                    }
                    self.lvl = 1.0;
                    self.db = 0.0;
                    self.stage = Stage::Hold;
                    self.left = self.hold;
                }
                Stage::Hold => {
                    let k = n.min(self.left);
                    self.left -= k; n -= k;
                    if self.left > 0 { return; }
                    self.stage = Stage::Decay;
                }
                Stage::Decay => {
                    if self.linear {
                        if self.lvl <= self.sus || self.decay_rate.is_infinite() { self.lvl = self.sus; self.stage = Stage::Sustain; continue; }
                        let need = ((self.lvl - self.sus) / self.decay_rate).ceil() as u32;
                        let k = n.min(need);
                        self.lvl -= k as f32 * self.decay_rate;
                        n -= k;
                        if k < need { return; }
                        self.lvl = self.sus;
                    } else {
                        let target = self.sus.min(self.range);
                        if self.db >= target || self.decay_rate.is_infinite() { self.db = target; } else {
                            let need = ((target - self.db) / self.decay_rate).ceil() as u32;
                            let k = n.min(need);
                            self.db += k as f32 * self.decay_rate;
                            n -= k;
                            if k < need { return; }
                            self.db = target;
                        }
                        if self.db >= self.range - 0.5 { self.stage = Stage::Done; return; }
                    }
                    self.stage = Stage::Sustain;
                }
                Stage::Sustain => return,
                Stage::Release => {
                    if self.linear {
                        self.lvl = (self.lvl - n as f32 * self.release_rate).max(0.0);
                        if self.lvl <= 0.0 { self.stage = Stage::Done; }
                    } else {
                        self.db += n as f32 * self.release_rate;
                        if self.db >= self.range { self.stage = Stage::Done; }
                    }
                    return;
                }
                Stage::Done => return,
            }
        }
    }
}

/// A low-frequency oscillator (sine), silent until its delay has passed; it moves once per block.
#[derive(Clone, Copy)]
struct LfoRt { phase: f32, inc: f32, delay: u32 }
impl LfoRt {
    fn new(freq: f32, delay: f32) -> LfoRt { LfoRt { phase: 0.0, inc: freq * BLOCK as f32 / RATE as f32, delay: (delay * RATE as f32) as u32 } }
    fn value(&self) -> f32 { if self.delay > 0 { 0.0 } else { (self.phase * 2.0 * PI).sin() } }
    fn step(&mut self, n: u32) {
        if self.delay > 0 { self.delay = self.delay.saturating_sub(n); return; }
        self.phase += self.inc * n as f32 / BLOCK as f32;
        if self.phase >= 1.0 { self.phase -= self.phase.floor(); }
    }
}

/// A biquad low-pass (RBJ), for banks that set a filter cutoff.
#[derive(Clone, Copy, Default)]
struct Lpf { b0: f32, b1: f32, b2: f32, a1: f32, a2: f32, x1: f32, x2: f32, y1: f32, y2: f32 }
impl Lpf {
    fn set(&mut self, hz: f32, q: f32) {
        let w = 2.0 * PI * hz / RATE as f32;
        let (s, c) = w.sin_cos();
        let alpha = s / (2.0 * q);
        let a0 = 1.0 + alpha;
        self.b1 = (1.0 - c) / a0;
        self.b0 = self.b1 * 0.5;
        self.b2 = self.b0;
        self.a1 = -2.0 * c / a0;
        self.a2 = (1.0 - alpha) / a0;
    }
    #[inline]
    fn run(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.b1 * self.x1 + self.b2 * self.x2 - self.a1 * self.y1 - self.a2 * self.y2;
        self.x2 = self.x1; self.x1 = x; self.y2 = self.y1; self.y1 = y;
        y
    }
}

struct Voice {
    ch: u8, key: u8, order: u64,
    /// The region (a copy: its parameters are read every block).
    r: Region,
    data: Arc<[i16]>,
    pos: f64, step: f64, ratio: f64,
    end: f64, ls: f64, le: f64, looping: bool,
    base_cents: f32, static_db: f32,
    /// The envelopes where this block's control values were computed (block start, or a later note-on / note-off
    /// point inside the block), the frame offset that was at, and their state at the block's end.
    vol0: EnvRt, mod0: EnvRt, at: usize, vol1: EnvRt, mod1: EnvRt,
    mlfo: LfoRt, vlfo: LfoRt,
    /// Current gain (linear, including the envelope) and its per-frame ramp; the mixes' pan / send weights.
    g: f32, dg: f32, wl: f32, wr: f32, wrev: f32, wcho: f32,
    released: bool, pedal: bool, dying: bool, drum_oneshot: bool,
    filt: Option<Lpf>,
    /// Caches: the pitch (cents) `step` was computed for, the gain (dB) `k` was, the pan `wl` / `wr` were.
    cents: f32, gain_db: f32, k: f32, pan: f32,
}
impl Voice {
}

#[derive(Clone)]
struct Channel {
    prog: u8, msb: u8, drum: bool,
    vol: u8, expr: u8, pan: u8, modw: u8, pedal: bool, rev: u8, cho: u8,
    bend: i32, bend_range: f32, fine: f32, coarse: f32,
    rpn: u16, nrpn: bool, data_msb: u8,
    preset: Option<Arc<Vec<Region>>>,
}
impl Channel {
    fn new(i: usize) -> Channel {
        Channel {
            prog: 0, msb: 0, drum: i == 9, vol: 100, expr: 127, pan: 64, modw: 0, pedal: false, rev: 40, cho: 0,
            bend: 0, bend_range: 2.0, fine: 0.0, coarse: 0.0, rpn: 0x3FFF, nrpn: false, data_msb: 0, preset: None,
        }
    }
}

/// What note events do: play, only track which notes are held (fast-forward), or load the samples they'd use.
#[derive(Clone, Copy, PartialEq)]
pub enum Mode { Play, Track, Preload }

pub struct Synth {
    bank: Arc<Bank>,
    ch: Vec<Channel>,
    voices: Vec<Voice>,
    order: u64,
    master: f32,
    pub mode: Mode,
    /// Fast-forward: per channel and key, the held note's velocity (and whether only the pedal holds it).
    held: Vec<[(u8, bool); 128]>,
    rev: Reverb,
    cho: Chorus,
    /// The next block's first frame (absolute, a multiple of BLOCK).
    pub frame: u64,
    mix: [[f32; BLOCK]; 4],
    /// Frames since a voice last sounded.
    quiet: u32,
}

impl Synth {
    pub fn new(bank: Arc<Bank>) -> Synth {
        let mut s = Synth {
            bank, ch: Vec::new(), voices: Vec::with_capacity(MAX_VOICES + MAX_DYING), order: 0, master: 1.0, mode: Mode::Play,
            held: vec![[(0, false); 128]; 16], rev: Reverb::new(), cho: Chorus::new(), frame: 0, mix: [[0.0; BLOCK]; 4], quiet: 0,
        };
        s.reset();
        s
    }

    fn reset(&mut self) {
        self.ch = (0..16).map(Channel::new).collect();
        for c in 0..16 { self.resolve(c); }
        for h in self.held.iter_mut() { *h = [(0, false); 128]; }
        self.master = 1.0;
    }

    fn resolve(&mut self, c: usize) {
        let ch = &self.ch[c];
        let p = if ch.drum { self.bank.find(true, 0, ch.prog) } else { self.bank.find(false, ch.msb, ch.prog) };
        self.ch[c].preset = p.cloned();
    }

    #[cfg(test)]
    pub fn voices(&self) -> usize { self.voices.len() }

    /// Handles one event at frame offset `at` inside the current block.
    pub fn event(&mut self, e: &Ev, sysex: &[Vec<u8>], at: usize) {
        let c = (e.st & 0x0F) as usize;
        match e.st & 0xF0 {
            0x90 if e.b > 0 => self.note_on(c, e.a, e.b, at),
            0x80 | 0x90 => self.note_off(c, e.a, at),
            0xB0 => self.cc(c, e.a, e.b, at),
            0xC0 => { self.ch[c].prog = e.a; self.resolve(c); }
            0xE0 => self.ch[c].bend = ((e.b as i32) << 7 | e.a as i32) - 8192,
            0xF0 => if let Some(s) = sysex.get(e.sx as usize) { self.sysex(s, at) },
            _ => {}
        }
    }

    fn sysex(&mut self, s: &[u8], at: usize) {
        // GM on (7E xx 09 01), GM2 on (… 09 03), GS reset, XG reset: everything back to defaults
        let gm = s.len() >= 4 && s[0] == 0x7E && s[2] == 0x09 && (s[3] == 0x01 || s[3] == 0x03);
        let gs = s.len() >= 8 && s[0] == 0x41 && s[2] == 0x42 && s[3] == 0x12 && s[4..7] == [0x40, 0x00, 0x7F];
        let xg = s.len() >= 7 && s[0] == 0x43 && s[1] & 0xF0 == 0x10 && s[2] == 0x4C && s[3..6] == [0x00, 0x00, 0x7E];
        if gm || gs || xg {
            self.all_off(at, false);
            self.reset();
            return;
        }
        // master volume: universal real-time (7F xx 04 01 ll mm), GS (40 00 04 vv)
        if s.len() >= 6 && s[0] == 0x7F && s[2] == 0x04 && s[3] == 0x01 {
            self.master = (((s[5] as u32) << 7 | s[4] as u32) as f32 / 16383.0).powi(2);
        }
        if s.len() >= 8 && s[0] == 0x41 && s[2] == 0x42 && s[3] == 0x12 {
            let (a1, a2, a3, v) = (s[4], s[5], s[6], s[7]);
            if (a1, a2, a3) == (0x40, 0x00, 0x04) { self.master = (v as f32 / 127.0).powi(2); }
            // "use for rhythm part": a part becomes a drum part (or back)
            if a1 == 0x40 && a2 & 0xF0 == 0x10 && a3 == 0x15 {
                let p = (a2 & 0x0F) as usize;
                let c = match p { 0 => 9, 1..=9 => p - 1, _ => p };
                self.ch[c].drum = v != 0;
                self.resolve(c);
            }
        }
    }

    fn cc(&mut self, c: usize, n: u8, v: u8, at: usize) {
        let ch = &mut self.ch[c];
        match n {
            0 => {
                ch.msb = v;
                // GM2 bank 120 / 121: rhythm / melody channel
                if v == 120 { ch.drum = true; } else if v == 121 { ch.drum = false; }
            }
            1 => ch.modw = v,
            6 => { ch.data_msb = v; self.data_entry(c, v, 0); }
            38 => { let m = ch.data_msb; self.data_entry(c, m, v); }
            7 => ch.vol = v,
            10 => ch.pan = v,
            11 => ch.expr = v,
            64 => {
                let on = v >= 64;
                ch.pedal = on;
                if !on { self.pedal_up(c, at); }
            }
            91 => ch.rev = v,
            93 => ch.cho = v,
            98 | 99 => { ch.nrpn = true; }
            100 => { ch.nrpn = false; ch.rpn = (ch.rpn & 0x3F80) | v as u16; }
            101 => { ch.nrpn = false; ch.rpn = (ch.rpn & 0x7F) | (v as u16) << 7; }
            120 => self.kill_channel(c, at),
            121 => {
                ch.modw = 0; ch.expr = 127; ch.bend = 0; ch.rpn = 0x3FFF; ch.nrpn = false;
                if ch.pedal { ch.pedal = false; self.pedal_up(c, at); }
            }
            123..=127 => self.release_channel(c, at),
            _ => {}
        }
    }

    fn data_entry(&mut self, c: usize, msb: u8, lsb: u8) {
        let ch = &mut self.ch[c];
        if ch.nrpn { return; }
        match ch.rpn {
            0 => ch.bend_range = (msb as f32 + lsb as f32 / 100.0).min(24.0),
            1 => ch.fine = (((msb as i32) << 7 | lsb as i32) - 8192) as f32 / 8192.0 * 100.0,
            2 => ch.coarse = msb as f32 - 64.0,
            _ => {}
        }
    }

    fn note_on(&mut self, c: usize, key: u8, vel: u8, at: usize) {
        match self.mode {
            Mode::Track => { self.held[c][key as usize] = (vel, false); return; }
            Mode::Preload => {
                if let Some(p) = self.ch[c].preset.clone() {
                    for r in p.iter().filter(|r| (r.key_lo..=r.key_hi).contains(&key) && (r.vel_lo..=r.vel_hi).contains(&vel)) { let _ = self.bank.sample(r.sample); }
                }
                return;
            }
            Mode::Play => {}
        }
        let Some(preset) = self.ch[c].preset.clone() else { return };
        let drum = self.ch[c].drum;
        // the same key again on this channel: the earlier note lets go (a drum hit is cut short)
        for i in 0..self.voices.len() {
            let v = &self.voices[i];
            if v.ch as usize == c && v.key == key && !v.dying {
                if drum { self.cut(i, at); } else if !v.released { self.release_voice(i, at); }
            }
        }
        let order = self.order;
        self.order += 1;
        for r in preset.iter() {
            if !(r.key_lo..=r.key_hi).contains(&key) || !(r.vel_lo..=r.vel_hi).contains(&vel) { continue; }
            if r.excl != 0 {
                for i in 0..self.voices.len() {
                    let v = &self.voices[i];
                    if v.ch as usize == c && v.order != order && !v.dying && v.r.excl == r.excl { self.cut(i, at); }
                }
            }
            let Some(data) = self.bank.sample(r.sample) else { continue };
            self.make_room(at);
            let v = self.start(c, key, vel, order, r, data, drum, at);
            self.voices.push(v);
        }
    }

    /// Keeps the voice count within the polyphony: the quietest voice (released ones first) is cut.
    fn make_room(&mut self, at: usize) {
        let live = self.voices.iter().filter(|v| !v.dying).count();
        if live >= MAX_VOICES {
            let victim = self.voices.iter().enumerate().filter(|(_, v)| !v.dying)
                .min_by(|a, b| {
                    let ka = (!a.1.released as u8, a.1.g);
                    let kb = (!b.1.released as u8, b.1.g);
                    ka.0.cmp(&kb.0).then(ka.1.partial_cmp(&kb.1).unwrap_or(std::cmp::Ordering::Equal))
                }).map(|(i, _)| i);
            if let Some(i) = victim { self.cut(i, at); }
        }
        let dying = self.voices.iter().filter(|v| v.dying).count();
        if dying >= MAX_DYING {
            if let Some(i) = self.voices.iter().enumerate().filter(|(_, v)| v.dying).min_by(|a, b| a.1.g.partial_cmp(&b.1.g).unwrap_or(std::cmp::Ordering::Equal)).map(|(i, _)| i) {
                self.voices.swap_remove(i);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn start(&self, c: usize, key: u8, vel: u8, order: u64, r: &Region, data: Arc<[i16]>, drum: bool, at: usize) -> Voice {
        let frames = data.len().saturating_sub(4) as f64;
        let end = (r.end as f64).min(frames);
        let looping = r.loop_mode != LoopMode::None && r.loop_end as f64 <= end && r.loop_end > r.loop_start + 1;
        let vol0 = EnvRt::new(&r.vol, key, vel, r.env_range, false);
        let mod0 = EnvRt::new(&r.modenv, key, vel, 1.0, true);
        let mut v = Voice {
            ch: c as u8, key, order, data,
            pos: r.start as f64, step: 1.0, ratio: r.rate as f64 / RATE as f64,
            end, ls: r.loop_start as f64, le: r.loop_end as f64, looping,
            base_cents: (key as f32 - r.root as f32) * r.scale_tune + r.tune,
            static_db: r.gain_db + curve_db(vel),
            vol0, mod0, at, vol1: vol0, mod1: mod0,
            mlfo: LfoRt::new(r.mod_lfo.freq, r.mod_lfo.delay), vlfo: LfoRt::new(r.vib_lfo.freq, r.vib_lfo.delay),
            g: 0.0, dg: 0.0, wl: 0.0, wr: 0.0, wrev: 0.0, wcho: 0.0,
            released: false, pedal: false, dying: false,
            drum_oneshot: drum && !looping,
            filt: None,
            r: *r, cents: f32::NAN, gain_db: f32::NAN, k: 0.0, pan: f32::NAN,
        };
        if r.fc < 13500.0 || r.modenv_fc != 0.0 || r.mod_lfo_fc != 0.0 { v.filt = Some(Lpf::default()); }
        control(&self.ch[c], self.master, &mut v, at, true);
        v
    }

    fn note_off(&mut self, c: usize, key: u8, at: usize) {
        if self.mode != Mode::Play {
            let h = &mut self.held[c][key as usize];
            if self.ch[c].pedal { h.1 = true; } else { *h = (0, false); }
            return;
        }
        let pedal = self.ch[c].pedal;
        for i in 0..self.voices.len() {
            let v = &mut self.voices[i];
            if v.ch as usize != c || v.key != key || v.released || v.drum_oneshot { continue; }
            if pedal { v.pedal = true; } else { self.release_voice(i, at); }
        }
    }

    fn pedal_up(&mut self, c: usize, at: usize) {
        if self.mode != Mode::Play {
            for h in self.held[c].iter_mut() { if h.1 { *h = (0, false); } }
            return;
        }
        for i in 0..self.voices.len() {
            if self.voices[i].ch as usize == c && self.voices[i].pedal { self.release_voice(i, at); }
        }
    }

    /// The envelopes as of offset `at` (from where the block's control values were computed).
    fn env_at(v: &mut Voice, at: usize) {
        let d = at.saturating_sub(v.at) as u32;
        v.vol0.advance(d);
        v.mod0.advance(d);
    }

    fn release_voice(&mut self, i: usize, at: usize) {
        let v = &mut self.voices[i];
        Self::env_at(v, at);
        v.released = true;
        v.pedal = false;
        v.vol0.release();
        v.mod0.release();
        if v.r.loop_mode == LoopMode::UntilRelease { v.looping = false; }
        control(&self.ch[v.ch as usize], self.master, v, at, false);
    }

    fn cut(&mut self, i: usize, at: usize) {
        let v = &mut self.voices[i];
        Self::env_at(v, at);
        v.released = true;
        v.dying = true;
        v.vol0.kill();
        v.mod0.release();
        control(&self.ch[v.ch as usize], self.master, v, at, false);
    }

    fn kill_channel(&mut self, c: usize, at: usize) {
        if self.mode != Mode::Play { self.held[c] = [(0, false); 128]; return; }
        for i in 0..self.voices.len() { if self.voices[i].ch as usize == c && !self.voices[i].dying { self.cut(i, at); } }
    }
    fn release_channel(&mut self, c: usize, at: usize) {
        if self.mode != Mode::Play { self.held[c] = [(0, false); 128]; return; }
        for i in 0..self.voices.len() {
            let v = &mut self.voices[i];
            if v.ch as usize == c && !v.released { self.release_voice(i, at); }
        }
    }
    fn all_off(&mut self, at: usize, kill: bool) {
        for c in 0..16 { if kill { self.kill_channel(c, at) } else { self.release_channel(c, at) } }
    }

    /// After a fast-forward: note-ons (at `frame`) re-striking the notes still held, each followed by a note-off
    /// when only the sustain pedal holds it (the pedal, still down, keeps it sounding); back to playing.
    pub fn take_held(&mut self, frame: u64) -> Vec<Ev> {
        self.mode = Mode::Play;
        let mut v = Vec::new();
        for c in 0..16 {
            for k in 0..128u8 {
                let (vel, by_pedal) = self.held[c][k as usize];
                if vel == 0 { continue; }
                v.push(Ev { frame, st: 0x90 | c as u8, a: k, b: vel, sx: 0 });
                if by_pedal { v.push(Ev { frame, st: 0x80 | c as u8, a: k, b: 0, sx: 0 }); }
            }
            self.held[c] = [(0, false); 128];
        }
        v
    }

    /// Renders one block (BLOCK frames from `self.frame`), applying `events` (all inside this block) at their
    /// frames, into `out` (interleaved stereo, appended).
    pub fn block(&mut self, events: &[Ev], sysex: &[Vec<u8>], out: &mut Vec<f32>) {
        // long silence: no voices, the effects' tails long gone; nothing to compute
        if self.voices.is_empty() { self.quiet = self.quiet.saturating_add(BLOCK as u32); } else { self.quiet = 0; }
        if events.is_empty() && self.quiet > 6 * RATE {
            out.extend([0.0f32; BLOCK * 2]);
            self.frame += BLOCK as u64;
            return;
        }
        for m in self.mix.iter_mut() { m.fill(0.0); }
        // this block's control values for the voices already sounding
        let mut vs = std::mem::take(&mut self.voices);
        for v in vs.iter_mut() {
            v.vol0 = v.vol1;
            v.mod0 = v.mod1;
            v.mlfo.step(BLOCK as u32);
            v.vlfo.step(BLOCK as u32);
            control(&self.ch[v.ch as usize], self.master, v, 0, false);
        }
        self.voices = vs;
        let mut s = 0usize;
        for e in events {
            let k = (e.frame.saturating_sub(self.frame) as usize).min(BLOCK - 1);
            if k > s { self.render(s, k); s = k; }
            self.event(e, sysex, k);
        }
        if s < BLOCK { self.render(s, BLOCK); }
        self.voices.retain(|v| v.vol1.stage != Stage::Done && (v.looping || v.pos < v.end));
        // effects and the output
        let [l, r, rv, ch] = &mut self.mix;
        self.cho.run(ch, l, r, self.frame);
        self.rev.run(rv, l, r);
        for i in 0..BLOCK {
            out.push(soft(l[i] * MASTER_GAIN));
            out.push(soft(r[i] * MASTER_GAIN));
        }
        self.frame += BLOCK as u64;
    }

    /// Mixes every voice's frames [a, b) of this block.
    fn render(&mut self, a: usize, b: usize) {
        let [ml, mr, mrev, mcho] = &mut self.mix;
        let mut buf = [0.0f32; BLOCK];
        for v in self.voices.iter_mut() {
            if v.at > a || v.pos >= v.end { continue; } // started later in the block (rendered from its own start)
            let n = interpolate(v, &mut buf[..b - a]);
            if let Some(f) = v.filt.as_mut() { for y in buf[..n].iter_mut() { *y = f.run(*y); } }
            // gain ramp, pan and sends
            let (g, dg) = (v.g, v.dg);
            for (k, y) in buf[..n].iter_mut().enumerate() { *y *= g + dg * k as f32; }
            v.g = g + dg * (b - a) as f32;
            let out = buf[..n].iter();
            for ((y, l), r) in out.clone().zip(ml[a..a + n].iter_mut()).zip(mr[a..a + n].iter_mut()) { *l += y * v.wl; *r += y * v.wr; }
            if v.wrev > 0.0 { for (y, o) in out.clone().zip(mrev[a..a + n].iter_mut()) { *o += y * v.wrev; } }
            if v.wcho > 0.0 { for (y, o) in out.zip(mcho[a..a + n].iter_mut()) { *o += y * v.wcho; } }
        }
    }
}

/// Resamples a voice's sample into `out` (4-point Hermite, following its loop) and moves it on; returns the
/// frames made (fewer than asked when the sample ends).
fn interpolate(v: &mut Voice, out: &mut [f32]) -> usize {
    let d = &v.data[..];
    let last = d.len().saturating_sub(1);
    let (mut pos, step) = (v.pos, v.step);
    let (ls, le, end, looping) = (v.ls, v.le, v.end, v.looping);
    let len = le - ls;
    if looping && pos >= le { pos = ls + (pos - ls) % len; }
    // the frames where no index can pass the loop end / the data: a branch-light fast path
    let safe_end = if looping { le - 3.0 } else { (last as f64 - 3.0).min(end) };
    let mut n = 0;
    while n < out.len() {
        // a run of frames that can't reach the loop end or the data's end: no checks but the slice bounds
        if pos >= 1.0 && pos < safe_end {
            let run = (((safe_end - pos) / step).ceil() as usize).clamp(1, out.len() - n);
            // in 32.32 fixed point: integer index and fraction without float ↔ unsigned conversions
            const ONE: f64 = 4294967296.0;
            let (mut fp, fstep) = ((pos * ONE) as i64, (step * ONE) as i64);
            for o in out[n..n + run].iter_mut() {
                let ix = (fp >> 32) as usize;
                let t = (fp & 0xFFFF_FFFF) as i32 as u32 as i64 as f32 * (1.0 / ONE as f32);
                let w = &d[ix - 1..ix + 3];
                let (xm1, x0, x1, x2) = (w[0] as f32, w[1] as f32, w[2] as f32, w[3] as f32);
                let c1 = 0.5 * (x1 - xm1);
                let c2 = xm1 - 2.5 * x0 + 2.0 * x1 - 0.5 * x2;
                let c3 = 0.5 * (x2 - xm1) + 1.5 * (x0 - x1);
                *o = ((c3 * t + c2) * t + c1) * t + x0;
                fp += fstep;
            }
            pos = fp as f64 / ONE;
            n += run;
            if looping {
                if pos >= le { pos = ls + (pos - ls) % len; }
            } else if pos >= end {
                break;
            }
            continue;
        }
        let ix = pos as usize;
        let t = (pos - ix as f64) as f32;
        let (xm1, x0, x1, x2) = if pos < safe_end && ix >= 1 {
            (d[ix - 1] as f32, d[ix] as f32, d[ix + 1] as f32, d[ix + 2] as f32)
        } else if looping {
            let w = |j: usize| -> f32 { let j = if j as f64 >= le { j - len as usize } else { j }; d[j.min(last)] as f32 };
            (d[ix.saturating_sub(1).min(last)] as f32, w(ix), w(ix + 1), w(ix + 2))
        } else {
            let w = |j: usize| -> f32 { d[j.min(last)] as f32 };
            (w(ix.saturating_sub(1)), w(ix), w(ix + 1), w(ix + 2))
        };
        let c1 = 0.5 * (x1 - xm1);
        let c2 = xm1 - 2.5 * x0 + 2.0 * x1 - 0.5 * x2;
        let c3 = 0.5 * (x2 - xm1) + 1.5 * (x0 - x1);
        out[n] = ((c3 * t + c2) * t + c1) * t + x0;
        n += 1;
        pos += step;
        if looping {
            if pos >= le { pos = ls + (pos - ls) % len; }
        } else if pos >= end {
            break;
        }
    }
    v.pos = pos;
    n
}

/// Computes a voice's control values for the rest of the block from offset `at`: pitch, pan / sends, and the
/// gain ramp to the block's end. `fresh`: the voice starts here (its gain starts at the envelope's level).
fn control(ch: &Channel, master: f32, v: &mut Voice, at: usize, fresh: bool) {
    let r = &v.r;
    let wheel = r.cc1_pitch * ch.modw as f32 / 127.0;
    let (mdepth, vdepth) = if r.cc1_vib { (r.mod_lfo_pitch, r.vib_lfo_pitch + wheel) } else { (r.mod_lfo_pitch + wheel, r.vib_lfo_pitch) };
    let filtered = v.filt.is_some();
    // the LFOs and the modulation envelope only where something listens to them
    let ml = if mdepth != 0.0 || r.mod_lfo_vol != 0.0 || filtered && r.mod_lfo_fc != 0.0 { v.mlfo.value() } else { 0.0 };
    let vl = if vdepth != 0.0 { v.vlfo.value() } else { 0.0 };
    let me = if r.modenv_pitch != 0.0 || filtered && r.modenv_fc != 0.0 { v.mod0.out() } else { 0.0 };
    let cents = v.base_cents + ch.bend as f32 / 8192.0 * ch.bend_range * 100.0 + ch.fine + ch.coarse * 100.0
        + ml * mdepth + vl * vdepth + me * r.modenv_pitch;
    if cents != v.cents {
        v.cents = cents;
        v.step = ((cents / 1200.0).exp2() as f64 * v.ratio).min(64.0);
    }
    if let Some(f) = v.filt.as_mut() {
        let fc = v.r.fc + me * v.r.modenv_fc + ml * v.r.mod_lfo_fc;
        let hz = (8.176 * (fc / 1200.0).exp2()).clamp(20.0, 0.45 * RATE as f32);
        f.set(hz, db_amp(v.r.q_db).max(0.7071));
    }
    let r = &v.r;
    let p = (r.pan + (ch.pan as f32 - 64.0) / 64.0).clamp(-1.0, 1.0);
    if p != v.pan {
        v.pan = p;
        let (sin, cos) = ((p + 1.0) * PI / 4.0).sin_cos();
        v.wl = cos; v.wr = sin;
    }
    let db = v.static_db + curve_db(ch.vol) + curve_db(ch.expr) + ml * r.mod_lfo_vol + if master != 1.0 { 20.0 * master.max(1e-10).log10() } else { 0.0 };
    if db != v.gain_db {
        v.gain_db = db;
        v.k = db_amp(db) * (1.0 / 32768.0);
    }
    let k = v.k;
    v.wrev = (r.reverb * ch.rev as f32 / 127.0).min(1.0);
    v.wcho = (r.chorus * ch.cho as f32 / 127.0).min(1.0);
    v.vol0.advance(0);
    if fresh { v.g = v.vol0.out() * k; }
    let n = (BLOCK - at) as u32;
    let mut e = v.vol0;
    e.advance(n);
    let mut m = v.mod0;
    m.advance(n);
    v.vol1 = e;
    v.mod1 = m;
    v.at = at;
    let target = e.out() * k;
    // a released voice far below hearing (−100 dBFS) is done
    if e.stage == Stage::Release && target * 32768.0 < 1e-5 && v.g * 32768.0 < 1e-5 { v.vol1.stage = Stage::Done; }
    v.dg = (target - v.g) / n as f32;
}

/// The soft limiter: linear to ±0.75, then a tanh knee approaching ±1.
#[inline]
fn soft(x: f32) -> f32 {
    const T: f32 = 0.75;
    let a = x.abs();
    if a <= T { x } else { (T + (1.0 - T) * ((a - T) / (1.0 - T)).tanh()).copysign(x) }
}

/// Freeverb (Jezar's): 8 damped combs + 4 allpasses per side, the right side's delays 23 samples longer.
struct Reverb { combs: Vec<(Vec<f32>, usize, f32)>, alls: Vec<(Vec<f32>, usize)> }
impl Reverb {
    const COMBS: [usize; 8] = [1116, 1188, 1277, 1356, 1422, 1491, 1557, 1617];
    const ALLS: [usize; 4] = [556, 441, 341, 225];
    const FEEDBACK: f32 = 0.82;
    const DAMP: f32 = 0.3;
    const IN: f32 = 0.03;
    fn new() -> Reverb {
        let mut combs = Vec::new();
        let mut alls = Vec::new();
        for side in 0..2 {
            for &n in &Self::COMBS { combs.push((vec![0.0; n + 23 * side], 0, 0.0)); }
            for &n in &Self::ALLS { alls.push((vec![0.0; n + 23 * side], 0)); }
        }
        Reverb { combs, alls }
    }
    fn run(&mut self, input: &[f32; BLOCK], l: &mut [f32; BLOCK], r: &mut [f32; BLOCK]) {
        for i in 0..BLOCK {
            // (a constant far below hearing keeps the feedback paths out of slow denormal numbers)
            let x = input[i] * Self::IN + 1e-18;
            let mut o = [0.0f32; 2];
            for side in 0..2 {
                let mut acc = 0.0;
                for (buf, p, store) in self.combs[side * 8..side * 8 + 8].iter_mut() {
                    let y = buf[*p];
                    *store = y * (1.0 - Self::DAMP) + *store * Self::DAMP;
                    buf[*p] = x + *store * Self::FEEDBACK;
                    *p += 1;
                    if *p == buf.len() { *p = 0; }
                    acc += y;
                }
                for (buf, p) in self.alls[side * 4..side * 4 + 4].iter_mut() {
                    let b = buf[*p];
                    buf[*p] = acc + b * 0.5;
                    acc = b - acc;
                    *p += 1;
                    if *p == buf.len() { *p = 0; }
                }
                o[side] = acc;
            }
            l[i] += o[0];
            r[i] += o[1];
        }
    }
}

/// A stereo chorus: one delay line read by two taps swept by sines 90° apart (0.5 Hz, 12 ± 4 ms), whose phase
/// follows the song's frame number (so it is the same wherever playback started).
struct Chorus { buf: Vec<f32>, p: usize }
impl Chorus {
    const LEN: usize = 2048; // a power of two
    fn new() -> Chorus { Chorus { buf: vec![0.0; Self::LEN], p: 0 } }
    fn run(&mut self, input: &[f32; BLOCK], l: &mut [f32; BLOCK], r: &mut [f32; BLOCK], frame: u64) {
        let ph = (frame as f64 * 0.5 / RATE as f64).fract() as f32 * 2.0 * PI;
        let base = 0.012 * RATE as f32;
        let depth = 0.004 * RATE as f32;
        let dl = base + depth * ph.sin();
        let dr = base + depth * ph.cos();
        let tap = |buf: &[f32], p: usize, d: f32| -> f32 {
            let x = p as f32 - d + Self::LEN as f32;
            let i = x as usize;
            let t = x - i as f32;
            let a = buf[i & (Self::LEN - 1)];
            let b = buf[(i + 1) & (Self::LEN - 1)];
            a + (b - a) * t
        };
        for i in 0..BLOCK {
            self.buf[self.p] = input[i];
            l[i] += tap(&self.buf, self.p, dl) * 0.7;
            r[i] += tap(&self.buf, self.p, dr) * 0.7;
            self.p = (self.p + 1) & (Self::LEN - 1);
        }
    }
}
