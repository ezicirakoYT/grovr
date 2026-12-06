//! Notes, instruments and pitch: period / frequency per format, instrument and note changes, new-note actions
//! (IT's NNA / duplicate checks, and the quick fade-out of a cut note elsewhere), key off.
use super::play::*;
use super::song::*;
use super::tables::*;

impl Player {
    /// The period (or, for IT, the frequency in Hz) of a note 1..=120.
    pub fn period_from_note(&self, note: u8, finetune: i32, c5: u32) -> i32 {
        let n0 = (note.clamp(1, 120) - 1) as u32;
        match self.song.kind {
            Kind::Mod => {
                let ft = (finetune & 15) as usize;
                // OpenMPT's table covers 4 octaves (B-3 already comes from the finetune table: 453, not 452)
                if ft != 0 || n0 < 24 || n0 >= 71 {
                    ((PT_TUNED[ft * 12 + (n0 % 12) as usize] as u32) << 5 >> (n0 / 12 + 1)).max(1) as i32
                } else {
                    (PT_PERIODS[(n0 - 24) as usize] as i32) << 2
                }
            }
            Kind::S3m => {
                let c5 = if c5 == 0 { 8363 } else { c5 } as u64;
                ((8363u64 * ((S3M_FREQ[(n0 % 12) as usize] as u64) << 5)) / (c5 << (n0 / 12)).max(1)).max(1) as i32
            }
            Kind::Xm => {
                let x = n0.max(12) - 12;
                // FT2 resolves finetune to 16 steps per semitone
                let finetune = (finetune >> 3) << 3;
                if self.song.linear {
                    let l = ((120 - x as i32) << 6) - finetune / 2;
                    l.max(1)
                } else {
                    let mut ft = finetune;
                    let rnote = ((x % 12) << 3) as i32;
                    let roct = x / 12;
                    let mut rfine = ft / 16;
                    let i = (rnote + rfine + 8).clamp(0, 103) as usize;
                    let mut per1 = XM_PERIODS[i];
                    if ft < 0 { rfine -= 1; ft = -ft; } else { rfine += 1; }
                    let i = (rnote + rfine + 8).clamp(0, 103) as usize;
                    let mut per2 = XM_PERIODS[i];
                    let rf = (ft & 0x0F) as u32;
                    per1 *= 16 - rf;
                    per2 *= rf;
                    (((per1 + per2) << 1) >> roct).max(1) as i32
                }
            }
            Kind::It => {
                let t = tabs();
                let c5 = c5 as u64;
                ((c5 * ((t.lin_up[((n0 % 12) * 16) as usize] as u64) << (n0 / 12))) / (65536u64 << 5)).min(i32::MAX as u64) as i32
            }
        }
    }

    /// Frequency × 16 of a period (0 for no sound).
    pub fn freq16(&self, period: i32) -> u64 {
        if period <= 0 { return 0; }
        let p = period as u64;
        match self.song.kind {
            Kind::Mod => (3546895u64 * 4 * 16) / p,
            Kind::S3m => 8363u64 * 1712 * 16 / p,
            Kind::Xm => {
                if self.song.linear {
                    let p = period.clamp(0, 11520 - 1) as usize;
                    // periods above 9216 would shift by more than the table covers
                    ((tabs().xm_lin[p % 768] as u64) << 4) >> (p / 768)
                } else {
                    8363u64 * 1712 * 16 / p
                }
            }
            Kind::It => p << 4,
        }
    }

    /// The note (1..=120) whose period is the first at or below this one (period modes).
    pub fn note_from_period(&self, period: i32, finetune: i32, c5: u32) -> u8 {
        if self.song.kind == Kind::It || (self.song.kind == Kind::Xm && self.song.linear) {
            for n in 1..=120u8 {
                let p = self.period_from_note(n, finetune, c5);
                if (self.song.kind == Kind::It && p >= period) || (self.song.kind == Kind::Xm && p <= period) { return n; }
            }
            return 120;
        }
        for n in 1..120u8 {
            let p = self.period_from_note(n, finetune, c5);
            if p > 0 && p <= period { return n; }
        }
        120
    }

    /// Slides a period / frequency: `amount` > 0 raises the pitch (¼ period units, or 1/768 octave for linear modes).
    pub fn freq_slide(&self, period: i32, amount: i32) -> i32 {
        if period == 0 || amount == 0 { return period; }
        let song = &self.song;
        if song.kind == Kind::It {
            let t = tabs();
            if song.linear {
                let n = amount.unsigned_abs().min(255 * 4 + 3) as usize;
                let f = if amount > 0 {
                    if n < 16 { t.fine_up[n] } else { t.lin_up[n / 4] }
                } else if n < 16 { t.fine_down[n] } else { t.lin_down[n / 4] };
                let np = ((period as i64 * f as i64 + 32768) >> 16) as i32;
                if np == period { return if amount > 0 { period + 1 } else { (period - 1).max(1) }; }
                return np.max(1);
            }
            // Amiga slides on a frequency: through the period and back
            // (an Amiga period of 1712 is 8363 Hz)
            let k = 1712i64 * 8363;
            let per = (k / period.max(1) as i64).max(1);
            let np = (per - amount as i64).max(1);
            return (k / np).clamp(1, i32::MAX as i64) as i32;
        }
        (period - amount).max(1)
    }

    /// Sample for a note of an instrument (instrument modules), with the note it maps to.
    pub fn map_note(&self, ins: usize, note: u8) -> (u8, usize) {
        if self.song.instruments.is_empty() { return (note, ins); }
        match self.song.instruments.get(ins) {
            Some(i) if (1..=120).contains(&note) => { let (n, s) = i.keymap[(note - 1) as usize]; (if n == 0 { note } else { n }, s as usize) }
            _ => (note, 0),
        }
    }

    /// An instrument number in the pattern: picks the sample, resets volume / panning (and in XM the envelopes).
    pub fn instrument_change(&mut self, ci: usize, instr: usize, porta: bool, note: u8) {
        let song = self.song.clone();
        let uses_ins = !song.instruments.is_empty();
        if uses_ins && (instr >= song.instruments.len()) { return; }
        if !uses_ins && instr >= song.samples.len() {
            // a sample slot beyond the module: silence the note (MOD / S3M)
            let c = &mut self.ch[ci];
            c.ins = instr;
            c.smp = 0;
            c.vol = 0;
            return;
        }
        let note = if (1..=120).contains(&note) { note } else { self.ch[ci].new_note };
        let (_, smp) = if uses_ins { self.map_note(instr, note) } else { (note, instr) };
        let kind = song.kind;
        let c = &mut self.ch[ci];
        let ins_changed = c.ins != instr;
        c.ins = instr;
        let s = song.samples.get(smp);
        if uses_ins {
            let ins = &song.instruments[instr];
            c.fadeout = ins.fadeout as i32;
            c.nna = ins.nna;
            if kind == Kind::Xm {
                // FT2: an instrument number resets the envelopes, fade-out and key-off
                c.venv_pos = 0; c.penv_pos = 0; c.fenv_pos = 0;
                c.fade_vol = 65536; c.fading = false; c.key_off = false;
                c.av_pos = 0; c.av_amp = 0;
            }
            if kind != Kind::It { if let Some(p) = ins.pan { c.pan = p as i32; c.surround = false; } }
            if ins.cutoff & 0x80 != 0 { c.cutoff = ins.cutoff & 0x7F; }
            if ins.reso & 0x80 != 0 { c.reso = ins.reso & 0x7F; }
        }
        let Some(s) = s else { if kind == Kind::Xm { c.vol = 0; } return };
        if smp == 0 { return; }
        c.vol = s.vol as i32 * 4;
        let ig = if uses_ins { song.instruments[instr].gvol as i32 } else { 64 };
        c.ins_vol = (s.gvol as i32 * ig) >> 6;
        if kind != Kind::It { if let Some(p) = s.pan { c.pan = p as i32; c.surround = false; } }
        // sample switch: not under tone portamento of a playing note
        if kind == Kind::Mod && porta && c.active && c.smp != smp {
            // ProTracker: the new sample takes over when the current loop ends
            c.swap = smp;
            c.finetune = s.finetune;
        } else if !porta || !c.active {
            if c.smp != smp || ins_changed || !c.active {
                c.smp = smp;
                c.c5 = s.c5;
                c.finetune = s.finetune;
            }
        } else if kind == Kind::It && !song.compat_gxx && c.smp != smp {
            // IT: Gxx with another sample switches to it, continuing at the same position
            c.smp = smp;
            c.c5 = s.c5;
            c.finetune = s.finetune;
            let len = s.len as i64;
            if (c.pos >> 32) >= len { c.pos = 0; }
        } else if kind != Kind::It {
            c.c5 = s.c5;
            c.finetune = s.finetune;
        }
    }

    /// A note in the pattern: starts it (or sets the tone-portamento target).
    pub fn note_change(&mut self, ci: usize, note: u8, porta: bool, reset_env: bool) {
        let song = self.song.clone();
        let uses_ins = !song.instruments.is_empty();
        if !(1..=120).contains(&note) { return; }
        let kind = song.kind;
        let (mut rnote, smp) = if uses_ins { self.map_note(self.ch[ci].ins, note) } else { (note, self.ch[ci].smp) };
        {
            let c = &mut self.ch[ci];
            if uses_ins && kind == Kind::It && !porta {
                // IT: the note map can switch samples within the instrument
                if smp == 0 { c.active = false; return; }
                if let Some(s) = song.samples.get(smp) {
                    if c.smp != smp { c.smp = smp; c.c5 = s.c5; c.finetune = s.finetune; }
                }
            }
        }
        let c5;
        let ft;
        {
            let c = &self.ch[ci];
            let Some(s) = song.samples.get(c.smp) else { return };
            if c.smp == 0 { return; }
            if kind == Kind::Xm {
                let r = rnote as i32 + s.relnote;
                if !(1..=120).contains(&r) { return; }
                rnote = r as u8;
            }
            c5 = c.c5;
            ft = c.finetune;
        }
        let period = self.period_from_note(rnote, ft, c5);
        let c = &mut self.ch[ci];
        c.new_note = note;
        if porta && c.active && c.period != 0 {
            c.porta_dest = period;
            c.note = rnote;
            return;
        }
        if porta && matches!(kind, Kind::Xm | Kind::Mod) {
            // tone portamento without a note to slide from: nothing starts
            c.porta_dest = period;
            return;
        }
        c.note = rnote;
        c.period = period;
        // the portamento target stays (FT2 slides back to it with a later 3xx / 5xx); IT clears it
        if kind == Kind::It { c.porta_dest = 0; }
        let s = &song.samples[c.smp];
        c.active = s.len > 0;
        c.pos = 0;
        c.inc = 0;
        c.wrapped = false;
        c.swap = 0;
        c.new_voice = true;
        c.cur_l = 0.0;
        c.cur_r = 0.0;
        c.ramp_n = 0;
        if c.vib_type & 4 == 0 { c.vib_pos = 0; }
        if c.trem_type & 4 == 0 { c.trem_pos = 0; }
        c.retrig_count = 0;
        if kind != Kind::Xm { c.tremor_count = 0; }
        c.av_pos = 0;
        c.av_amp = 0;
        if reset_env || kind == Kind::It || !uses_ins {
            c.key_off = false;
            c.fading = false;
            c.fade_vol = 65536;
        }
        if uses_ins && (reset_env || kind == Kind::It) {
            let ins = &song.instruments[c.ins.min(song.instruments.len() - 1)];
            if !ins.venv.carry { c.venv_pos = 0; }
            if !ins.penv.carry { c.penv_pos = 0; }
            if !ins.fenv.carry { c.fenv_pos = 0; }
            c.venv_on = ins.venv.on;
            c.penv_on = ins.penv.on;
            c.fenv_on = ins.fenv.on;
        }
        if kind == Kind::It {
            // IT: the instrument's / sample's default panning holds for this note only; the channel's own comes
            // back with the next note that has none (pan commands make the current panning the channel's)
            if let Some(p) = c.restore_pan.take() { c.pan = p; }
            let ip = if uses_ins { song.instruments.get(c.ins).and_then(|i| i.pan) } else { None };
            for p in [ip, s.pan].into_iter().flatten() {
                if c.restore_pan.is_none() { c.restore_pan = Some(c.pan); }
                c.pan = p as i32;
                c.surround = false;
            }
        }
        if uses_ins && kind == Kind::It {
            let ins = &song.instruments[c.ins.min(song.instruments.len() - 1)];
            // random volume / panning swing, pitch-pan separation
            self.rnd = self.rnd.wrapping_mul(1103515245).wrapping_add(12345);
            let r1 = ((self.rnd >> 16) & 0x7FFF) as i32;
            self.rnd = self.rnd.wrapping_mul(1103515245).wrapping_add(12345);
            let r2 = ((self.rnd >> 16) & 0x7FFF) as i32;
            let c = &mut self.ch[ci];
            c.vol_swing = if ins.rv > 0 { ((r1 % 201) - 100) * ins.rv as i32 / 100 } else { 0 };
            c.pan_swing = if ins.rp > 0 { ((r2 % 129) - 64) * ins.rp as i32 / 64 * 4 } else { 0 };
            if ins.pps != 0 {
                // pitch-pan separation: pps / 8 of the 0..64 range per semitone from the centre note
                let d = (rnote as i32 - 1) - ins.ppc as i32;
                c.pan_swing += d * ins.pps as i32 / 2;
            }
            if ins.cutoff & 0x80 != 0 { c.cutoff = ins.cutoff & 0x7F; }
            if ins.reso & 0x80 != 0 { c.reso = ins.reso & 0x7F; }
            c.filt_reset = true;
        }
        let c = &mut self.ch[ci];
        c.filt_reset = true;
    }

    /// Key off (note off): releases the sustain loop and envelope sustain; starts the fade where the format does.
    pub fn key_off(&mut self, ci: usize) {
        let song = self.song.clone();
        let c = &mut self.ch[ci];
        let was_on = !c.key_off;
        c.key_off = true;
        let uses_ins = !song.instruments.is_empty();
        if uses_ins {
            if let Some(ins) = song.instruments.get(c.ins) {
                if !ins.venv.on { c.fading = true; }
                if (ins.venv.loop_on || song.kind == Kind::Xm) && ins.fadeout != 0 { c.fading = true; }
                if song.kind == Kind::Xm && !ins.venv.on {
                    // FT2: key off without a volume envelope silences at once
                    c.vol = 0;
                    c.fast_ramp = true;
                }
            }
        }
        // leaving a sustain loop: continue in the normal loop
        if was_on && c.active {
            if let Some(s) = song.samples.get(c.smp) {
                // the normal loop hasn't been passed yet (interpolation reads the plain data before it)
                if s.sus_on && !(s.loop_on && (c.pos >> 32) >= s.ls as i64) { c.wrapped = false; }
                if s.sus_on && s.loop_on && c.pos >= 0 {
                    let p = c.pos >> 32;
                    if p as usize >= s.le {
                        let len = (s.le - s.ls) as i64;
                        let np = s.ls as i64 + (p - s.ls as i64).rem_euclid(len.max(1));
                        c.pos = (np << 32) | (c.pos & 0xFFFF_FFFF);
                    }
                }
                // going backwards in a ping-pong sustain loop: turn forwards, unless already inside a ping-pong loop
                if s.sus_on && c.inc < 0 && !(s.loop_on && s.pingpong && (c.pos >> 32) >= s.ls as i64) { c.inc = -c.inc; }
            }
        }
    }

    /// A free background voice slot; when all are busy, the quietest one below full volume (OpenMPT's choice:
    /// a faded-out voice, else the lowest real volume, looped samples counting half); None: no slot (the old
    /// note is then just cut).
    fn free_voice(&mut self) -> Option<usize> {
        let n = self.song.chans;
        for i in n..self.ch.len() {
            if !self.ch[i].active { return Some(i); }
        }
        if self.ch.len() < MAX_VOICES {
            self.ch.push(Chan::default());
            return Some(self.ch.len() - 1);
        }
        let mut best = None;
        let mut bv = 0x80_0000u32;
        let mut bpos = 0;
        for i in n..self.ch.len() {
            let c = &self.ch[i];
            if c.fade_vol == 0 { return Some(i); }
            let mut v = ((c.real_vol.clamp(0, 16384) as u32) << 9) | c.vol.clamp(0, 256) as u32;
            if self.song.samples.get(c.smp).is_some_and(|s| s.loop_on) { v >>= 1; }
            if v < bv || (v == bv && c.venv_pos > bpos) { bv = v; bpos = c.venv_pos; best = Some(i); }
        }
        best
    }

    /// Moves the voice on pattern channel `ci` to a background voice, which then does `action`
    /// (0 cut with a quick fade, 1 continue, 2 note off, 3 note fade).
    pub fn push_background(&mut self, ci: usize, action: u8) {
        let c = &self.ch[ci];
        if !c.active || c.smp == 0 { return; }
        if action == 0 && c.cur_l == 0.0 && c.cur_r == 0.0 && c.out_l == 0.0 && c.out_r == 0.0 { self.ch[ci].active = false; return; }
        let Some(v) = self.free_voice() else { return };
        let mut b = self.ch[ci].clone();
        b.master = ci + 1;
        b.cell = Cell::default();
        b.cmd = Cmd::None;
        b.vibrato_on = false;
        b.tremolo_on = false;
        b.porta_on = false;
        b.panbrello_on = false;
        b.pb_offset = 0;
        b.cut_tick = -1;
        b.off_tick = -1;
        b.new_voice = false;
        self.ch[v] = b;
        match action {
            0 => { self.ch[v].fade_vol = 0; self.ch[v].fading = true; self.ch[v].fast_ramp = true; self.ch[v].nna = 0xFF; }
            2 => self.key_off(v),
            3 => self.ch[v].fading = true,
            _ => {}
        }
        let c = &mut self.ch[ci];
        c.active = false;
        c.cur_l = 0.0;
        c.cur_r = 0.0;
    }

    /// Before a new note on channel `ci`: duplicate checks and the new-note action of the old note.
    pub fn check_nna(&mut self, ci: usize, instr: usize, note: u8) {
        let song = self.song.clone();
        let it_ins = song.kind == Kind::It && !song.instruments.is_empty();
        if !it_ins || self.ch[ci].ins == 0 || self.ch[ci].ins >= song.instruments.len() {
            self.push_background(ci, 0);
            return;
        }
        // the instrument the new note will use
        let new_ins = if instr != 0 { instr } else { self.ch[ci].ins };
        let (_, new_smp) = self.map_note(new_ins, note);
        // duplicate check on the background voices of this channel (and the channel itself)
        if let Some(ins) = song.instruments.get(new_ins) {
            if ins.dct != 0 {
                for v in 0..self.ch.len() {
                    if !(v == ci || self.ch[v].master == ci + 1) || !self.ch[v].active { continue; }
                    if self.ch[v].ins != new_ins { continue; }
                    let dup = match ins.dct {
                        1 => self.ch[v].new_note == note,
                        2 => self.ch[v].smp == new_smp,
                        3 => true,
                        _ => false,
                    };
                    if !dup { continue; }
                    match ins.dca {
                        0 => { if v == ci { self.push_background(ci, 0); } else { self.ch[v].fade_vol = 0; self.ch[v].fading = true; self.ch[v].fast_ramp = true; } }
                        1 => self.key_off(v),
                        2 => self.ch[v].fading = true,
                        _ => {}
                    }
                }
            }
        }
        if !self.ch[ci].active { return; }
        let nna = self.ch[ci].nna;
        let action = match nna { 0 => 0, 1 => 1, 2 => 2, 3 => 3, _ => 0 };
        self.push_background(ci, action);
    }
}
