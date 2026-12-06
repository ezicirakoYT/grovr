//! Row and tick effects (OpenMPT's ProcessEffects semantics, with the ProTracker / ST3 / FT2 / IT differences).
use super::play::*;
use super::song::*;

const RETRIG_MUL: [i32; 16] = [0, 0, 0, 0, 0, 0, 10, 8, 0, 0, 0, 0, 0, 0, 24, 32];
const RETRIG_ADD: [i32; 16] = [0, -1, -2, -4, -8, -16, 0, 0, 0, 1, 2, 4, 8, 16, 0, 0];
const IT_VCOL_PORTA: [u8; 10] = [0x00, 0x01, 0x04, 0x08, 0x10, 0x20, 0x40, 0x60, 0x80, 0xFF];

impl Player {
    pub fn process_effects(&mut self) {
        let song = self.song.clone();
        let mut set_delay = false;
        for ci in 0..song.chans {
            let cell = self.ch[ci].cell;
            let first = self.first_tick;
            self.ch[ci].first_tick = first;
            let tick = self.tick;
            let speed = self.speed.max(1);
            let (cmd, mut param) = (cell.cmd, cell.param);
            // ST3: most effects share one memory
            if self.is_s3m() && param != 0 && matches!(cmd, Cmd::VolSlide | Cmd::PortaDown | Cmd::PortaUp | Cmd::Tremor | Cmd::Arpeggio | Cmd::VibratoVol | Cmd::TonePortaVol | Cmd::Retrig | Cmd::Tremolo | Cmd::S3mEx) && tick == 0 {
                let c = &mut self.ch[ci];
                c.m_volslide = param; c.m_porta_up = param; c.m_porta_down = param; c.m_tremor = param; c.m_arp = param; c.m_retrig = param;
                c.trem_depth = ((param & 15) as i32) << 2; c.trem_speed = (param >> 4) as i32;
            }
            // note delay
            let mut start = 0u32;
            if matches!(cmd, Cmd::ModEx | Cmd::S3mEx) && param >> 4 == 0xD {
                start = (param & 15) as u32;
                if start == 0 {
                    if self.is_it() { start = 1; } else if self.is_s3m() { continue; }
                } else if start >= speed + self.frame_delay && self.is_it() {
                    if cell.ins != 0 { self.ch[ci].ins = cell.ins as usize; }
                    continue;
                }
            }
            let porta = matches!(cmd, Cmd::TonePorta | Cmd::TonePortaVol) || cell.vcmd == VCmd::TonePorta;
            if tick == start {
                self.trigger(ci, cell, porta);
            }
            // volume column
            self.vol_column(ci, cell, first, porta);
            // effect column
            match cmd {
                Cmd::None => {}
                Cmd::Arpeggio => {
                    if param == 0 && (self.is_it() || self.is_s3m()) { param = self.ch[ci].m_arp; }
                    self.ch[ci].m_arp = param;
                    if param != 0 {
                        let pos = if self.is_xm() {
                            let a = speed - (tick % speed);
                            if a > 16 { 2 } else if a == 16 { 0 } else { a % 3 }
                        } else { tick % 3 };
                        self.ch[ci].arp_steps = match pos { 1 => (param >> 4) as i32, 2 => (param & 15) as i32, _ => 0 };
                    }
                }
                Cmd::PortaUp => self.porta_updown(ci, param, true, false),
                Cmd::PortaDown => self.porta_updown(ci, param, false, false),
                Cmd::TonePorta => self.tone_porta(ci, param),
                Cmd::TonePortaVol => {
                    self.tone_porta(ci, 0);
                    if param != 0 || !self.is_mod() { self.vol_slide(ci, param); }
                }
                Cmd::Vibrato => self.vibrato(ci, param, false),
                Cmd::VibratoVol => {
                    self.vibrato(ci, 0, false);
                    if param != 0 || !self.is_mod() { self.vol_slide(ci, param); }
                }
                Cmd::FineVibrato => self.vibrato(ci, param, true),
                Cmd::Tremolo => {
                    let c = &mut self.ch[ci];
                    if param & 15 != 0 { c.trem_depth = ((param & 15) as i32) << 2; }
                    if param >> 4 != 0 { c.trem_speed = (param >> 4) as i32; }
                    c.tremolo_on = true;
                }
                Cmd::Panbrello => {
                    let c = &mut self.ch[ci];
                    if param & 15 != 0 { c.pb_depth = (param & 15) as i32; }
                    if param >> 4 != 0 { c.pb_speed = (param >> 4) as i32; }
                    c.panbrello_on = true;
                }
                Cmd::Pan8 => if first {
                    let c = &mut self.ch[ci];
                    c.pan = if param == 0xFF { 256 } else { param as i32 };
                    c.surround = false;
                    c.restore_pan = None;
                    c.pb_offset = 0;
                },
                Cmd::Offset => {} // with the note
                Cmd::VolSlide => if param != 0 || !self.is_mod() { self.vol_slide(ci, param) },
                Cmd::PosJump => if first { self.pos_jump = Some(param as usize); },
                Cmd::PatBreak => if first { self.break_row = Some(param as usize); },
                Cmd::Volume => if first {
                    let c = &mut self.ch[ci];
                    c.vol = (param.min(64) as i32) * 4;
                    c.fast_ramp = true;
                },
                Cmd::Retrig => {
                    let p = if self.is_xm() {
                        let c = &mut self.ch[ci];
                        let mut p = param;
                        if p & 0x0F == 0 { p |= c.m_retrig & 0x0F; }
                        if p & 0xF0 == 0 { p |= c.m_retrig & 0xF0; }
                        c.m_retrig = p;
                        p as u32 | 0x100
                    } else {
                        let c = &mut self.ch[ci];
                        let p = if param == 0 { c.m_retrig } else { param };
                        c.m_retrig = p;
                        p as u32
                    };
                    self.retrig(ci, p);
                }
                Cmd::Speed => if first && param != 0 { self.speed = param as u32; },
                Cmd::Tempo => self.tempo_fx(ci, param, first),
                Cmd::Tremor => {
                    let c = &mut self.ch[ci];
                    if param != 0 { c.m_tremor = param; }
                    self.tremor(ci);
                }
                Cmd::ModEx => { if self.mod_ex(ci, param, first, tick) { set_delay = true; } }
                Cmd::S3mEx => { if self.s3m_ex(ci, param, first, tick, &mut set_delay) { set_delay = true; } }
                Cmd::ChanVol => if first && param <= 64 { self.ch[ci].cvol = param as i32; },
                Cmd::ChanVolSlide => {
                    let c = &mut self.ch[ci];
                    let p = if param == 0 { c.m_chvolslide } else { param };
                    c.m_chvolslide = p;
                    let v = Self::slide4(c.cvol, p, first, 1, true);
                    c.cvol = v.clamp(0, 64);
                }
                Cmd::GlobalVol => if first {
                    let g = if self.is_it() { (param.min(128) as i32) * 2 } else if self.is_s3m() { if param > 64 { self.gvol / 4 * 4 } else { param as i32 * 4 } } else { (param.min(64) as i32) * 4 };
                    if !(self.is_s3m() && param > 64) { self.gvol = g; }
                },
                Cmd::GlobalVolSlide => {
                    let p = { let c = &mut self.ch[ci]; let p = if param == 0 { c.m_gvolslide } else { param }; c.m_gvolslide = p; p };
                    if self.is_xm() {
                        let p = if p & 0xF0 != 0 { p & 0xF0 } else { p & 0x0F };
                        if !first {
                            if p >> 4 != 0 { self.gvol += (p >> 4) as i32 * 4; } else { self.gvol -= (p & 15) as i32 * 4; }
                        }
                        self.gvol = self.gvol.clamp(0, 256);
                    } else {
                        // on IT's 0..128 scale; ST3's steps are on 0..64
                        let step = if self.is_s3m() { 2 } else { 1 };
                        let v = Self::slide4(self.gvol / 2, p, first, step, true);
                        self.gvol = v.clamp(0, 128) * 2;
                    }
                }
                Cmd::KeyOff => {
                    if tick == param as u32 { self.key_off(ci); }
                }
                Cmd::XFinePorta => {
                    let c = &mut self.ch[ci];
                    let hi = param >> 4;
                    let mut x = param & 15;
                    if x == 0 { x = if hi == 1 { c.m_xfine_porta >> 4 } else { c.m_xfine_porta & 15 }; }
                    else if hi == 1 { c.m_xfine_porta = (c.m_xfine_porta & 0x0F) | (x << 4); } else if hi == 2 { c.m_xfine_porta = (c.m_xfine_porta & 0xF0) | x; }
                    if first && x != 0 {
                        let amt = if hi == 1 { x as i32 } else if hi == 2 { -(x as i32) } else { 0 };
                        let p = self.freq_slide(self.ch[ci].period, amt);
                        self.ch[ci].period = p;
                    }
                }
                Cmd::PanSlide => self.pan_slide(ci, param, first),
                Cmd::EnvPos => if first {
                    let c = &mut self.ch[ci];
                    c.venv_pos = param as i32;
                    if let Some(ins) = song.instruments.get(c.ins) { if ins.venv.sus_on { c.penv_pos = param as i32; } }
                },
                Cmd::Midi => if first { self.midi_macro(ci, param); },
            }
            // note cut / key off scheduled this row
            let c = &mut self.ch[ci];
            if c.cut_tick >= 0 && tick == c.cut_tick as u32 {
                c.vol = 0;
                c.fast_ramp = true;
                if self.song.kind == Kind::It { c.fade_vol = 0; c.fading = true; }
            }
        }
        let _ = set_delay;
    }

    /// Note / instrument / volume-column values on the note's tick.
    fn trigger(&mut self, ci: usize, cell: Cell, porta: bool) {
        let song = self.song.clone();
        let instr = cell.ins as usize;
        let note = cell.note;
        let mut porta = porta;
        if porta && (!self.ch[ci].active || self.ch[ci].period == 0) && (self.is_it() || self.is_s3m()) { porta = false; }
        if instr != 0 && (note == 0 || note > 120) {
            if note == NOTE_OFF && self.is_xm() {
                // FT2: instrument with note off: restores the volume (and panning) but stays off
                if let Some(s) = song.instruments.get(instr).and_then(|i| i.keymap.get(self.ch[ci].new_note.max(1) as usize - 1)).and_then(|m| song.samples.get(m.1 as usize)) {
                    let c = &mut self.ch[ci];
                    c.vol = s.vol as i32 * 4;
                    if let Some(p) = s.pan { c.pan = p as i32; }
                }
            } else if !(note == NOTE_CUT || note == NOTE_FADE) || self.is_it() {
                self.instrument_change(ci, instr, true, self.ch[ci].new_note);
                if self.is_mod() { self.ch[ci].pt_off = 0; self.ch[ci].pt_past = false; }
                if self.is_xm() {
                    let c = &mut self.ch[ci];
                    c.key_off = false; c.fading = false; c.fade_vol = 65536;
                }
            }
        }
        if (1..=120).contains(&note) {
            // the old note goes to the background first (it keeps its own sample)
            if !porta { self.check_nna(ci, instr, note); }
            if instr != 0 { self.instrument_change(ci, instr, porta, note); }
            let reset_env = instr != 0 || !self.is_xm();
            self.note_change(ci, note, porta, reset_env);
            if self.is_mod() {
                self.pt_offset(ci, cell, instr != 0);
            } else if !porta || self.is_xm() || self.is_mod() {
                if cell.cmd == Cmd::Offset {
                    let c = &mut self.ch[ci];
                    let p = if cell.param == 0 { c.m_offset } else { cell.param };
                    c.m_offset = p;
                    let off = c.m_hi_offset as i64 * 65536 + p as i64 * 256;
                    self.sample_offset(ci, off);
                } else if cell.vcmd == VCmd::Offset {
                    let off = cell.vol as i64 * 256;
                    self.sample_offset(ci, off);
                }
            }
        } else if cell.cmd == Cmd::Offset && cell.param != 0 {
            self.ch[ci].m_offset = cell.param;
        }
        match note {
            NOTE_OFF => self.key_off(ci),
            NOTE_CUT => {
                let xm = self.is_xm();
                let c = &mut self.ch[ci];
                c.vol = 0;
                c.fast_ramp = true;
                if !xm { c.fade_vol = 0; c.fading = true; }
            }
            NOTE_FADE => { self.ch[ci].fading = true; }
            _ => {}
        }
        let c = &mut self.ch[ci];
        match cell.vcmd {
            VCmd::Volume => { c.vol = (cell.vol.min(64) as i32) * 4; c.fast_ramp = true; }
            VCmd::Pan => { c.pan = (cell.vol.min(64) as i32 * 4).min(256); c.surround = false; c.pb_offset = 0; c.restore_pan = None; }
            _ => {}
        }
    }

    /// ProTracker's 9xx: moves the sample start (cumulatively, until an instrument number reloads it); notes
    /// without an instrument number start there too. Past the end, only the loop plays.
    fn pt_offset(&mut self, ci: usize, cell: Cell, new_ins: bool) {
        let song = self.song.clone();
        let c = &mut self.ch[ci];
        if new_ins { c.pt_off = 0; c.pt_past = false; }
        let len = song.samples.get(c.smp).map_or(0, |s| s.len);
        if cell.cmd == Cmd::Offset {
            let p = if cell.param == 0 { c.m_offset } else { cell.param };
            c.m_offset = p;
            let off = p as usize * 256;
            if c.pt_past || c.pt_off + off >= len { c.pt_past = true; } else { c.pt_off += off; }
        }
        if c.pt_past { self.sample_offset(ci, len as i64); } else if c.pt_off > 0 { let o = c.pt_off as i64; self.sample_offset(ci, o); }
    }

    fn sample_offset(&mut self, ci: usize, off: i64) {
        let song = self.song.clone();
        let c = &mut self.ch[ci];
        let Some(s) = song.samples.get(c.smp) else { return };
        let len = s.len as i64;
        let mut p = off;
        let end = if s.loop_on { s.le as i64 } else { len };
        if p >= len || (s.loop_on && p >= end) {
            match song.kind {
                Kind::It => p = if song.old_fx { len } else { 0 },
                Kind::Xm => { c.active = false; p = 0; }
                // ST3: a looped sample wraps the offset into its loop; a one-shot one doesn't play
                Kind::S3m => { if s.loop_on { p = s.ls as i64 + (p - s.ls as i64) % (s.le - s.ls).max(1) as i64; } else { c.active = false; p = 0; } }
                Kind::Mod => { if s.loop_on { p = s.ls as i64; } else { c.active = false; p = 0; } }
            }
        }
        c.pos = p << 32;
    }

    fn vol_column(&mut self, ci: usize, cell: Cell, first: bool, _porta: bool) {
        let v = cell.vol;
        match cell.vcmd {
            VCmd::None | VCmd::Volume | VCmd::Pan | VCmd::Offset => {}
            VCmd::VolUp | VCmd::VolDown => {
                let c = &mut self.ch[ci];
                let mut v = v;
                if self.song.kind == Kind::It { if v == 0 { v = c.m_vcol; } else { c.m_vcol = v; } }
                if !first {
                    c.vol += if cell.vcmd == VCmd::VolUp { v as i32 * 4 } else { -(v as i32) * 4 };
                    c.vol = c.vol.clamp(0, 256);
                }
            }
            VCmd::FineVolUp | VCmd::FineVolDown => {
                let c = &mut self.ch[ci];
                let mut v = v;
                if self.song.kind == Kind::It { if v == 0 { v = c.m_vcol; } else { c.m_vcol = v; } }
                if first {
                    c.vol += if cell.vcmd == VCmd::FineVolUp { v as i32 * 4 } else { -(v as i32) * 4 };
                    c.vol = c.vol.clamp(0, 256);
                }
            }
            VCmd::VibSpeed => { if v != 0 { self.ch[ci].vib_speed = v as i32; } }
            VCmd::VibDepth => {
                let c = &mut self.ch[ci];
                if v != 0 { c.vib_depth = v as i32 * 4; }
                c.vibrato_on = true;
            }
            VCmd::PanLeft | VCmd::PanRight => {
                if !first {
                    let c = &mut self.ch[ci];
                    let d = if self.song.kind == Kind::Xm { v as i32 } else { v as i32 * 4 };
                    c.pan = (c.pan + if cell.vcmd == VCmd::PanRight { d } else { -d }).clamp(0, 256);
                }
            }
            VCmd::TonePorta => {
                let p = if self.song.kind == Kind::It { IT_VCOL_PORTA[(v as usize).min(9)] } else { (v & 15) << 4 };
                self.tone_porta(ci, p);
            }
            VCmd::PortaUp | VCmd::PortaDown => {
                // IT volume column E/F: coarse slides of 4 × x, sharing Exx / Fxx memory
                let c = &mut self.ch[ci];
                let p = if v == 0 { c.m_porta_up } else { v.saturating_mul(4) };
                if v != 0 { c.m_porta_up = p; c.m_porta_down = p; }
                if !first {
                    let amt = p as i32 * 4 * if cell.vcmd == VCmd::PortaUp { 1 } else { -1 };
                    let per = self.freq_slide(self.ch[ci].period, amt);
                    self.ch[ci].period = per;
                }
            }
        }
    }

    /// Volume-slide-like nibble logic (IT / S3M style, with fine slides): returns the new value.
    fn slide4(v: i32, p: u8, first: bool, scale: i32, it: bool) -> i32 {
        let (hi, lo) = ((p >> 4) as i32, (p & 15) as i32);
        if lo == 0x0F && hi != 0 { return if first { v + hi * scale } else { v }; }
        if hi == 0x0F && lo != 0 { return if first { v - lo * scale } else { v }; }
        if first { return v; }
        if lo != 0 { if !it || hi == 0 { v - lo * scale } else { v } } else { v + hi * scale }
    }

    pub fn vol_slide(&mut self, ci: usize, param: u8) {
        let kind = self.song.kind;
        let fast = self.song.fast_slides;
        let c = &mut self.ch[ci];
        let mut p = if param != 0 { c.m_volslide = param; param } else { c.m_volslide };
        let first = c.first_tick;
        if matches!(kind, Kind::Mod | Kind::Xm) { p = if p & 0xF0 != 0 { p & 0xF0 } else { p & 0x0F }; }
        let mut v = c.vol;
        if !matches!(kind, Kind::Mod | Kind::Xm) {
            if p & 0x0F == 0x0F {
                if p & 0xF0 != 0 { if first { c.vol = (v + ((p >> 4) as i32) * 4).min(256); } return; }
                if first && !fast { v -= 0x0F * 4; }
            } else if p & 0xF0 == 0xF0 {
                if p & 0x0F != 0 { if first { c.vol = (v - ((p & 15) as i32) * 4).max(0); } return; }
                if first && !fast { v += 0x0F * 4; }
            }
        }
        if !first || fast {
            if p & 0x0F != 0 {
                if kind != Kind::It || p & 0xF0 == 0 { v -= (p & 15) as i32 * 4; }
            } else {
                v += ((p & 0xF0) >> 2) as i32;
            }
            if kind == Kind::Mod { c.fast_ramp = true; }
        }
        c.vol = v.clamp(0, 256);
    }

    fn porta_updown(&mut self, ci: usize, param: u8, up: bool, _vcol: bool) {
        let kind = self.song.kind;
        let c = &mut self.ch[ci];
        let p = if param != 0 {
            if kind == Kind::Xm { if up { c.m_porta_up = param; } else { c.m_porta_down = param; } }
            else { c.m_porta_up = param; c.m_porta_down = param; }
            param
        } else if kind == Kind::Mod {
            return;
        } else if up { c.m_porta_up } else { c.m_porta_down };
        let first = c.first_tick;
        let sign = if up { 1 } else { -1 };
        if matches!(kind, Kind::S3m | Kind::It) && p >= 0xE0 {
            if p & 0x0F != 0 && first {
                let amt = if p & 0xF0 == 0xF0 { (p & 15) as i32 * 4 } else { (p & 15) as i32 };
                let per = self.freq_slide(self.ch[ci].period, amt * sign);
                self.ch[ci].period = per;
            }
            return;
        }
        if !first {
            let np = self.freq_slide(self.ch[ci].period, p as i32 * 4 * sign);
            self.ch[ci].period = self.limit_period(np);
        }
    }

    /// ProTracker / ST3 Amiga period limits.
    pub fn limit_period(&self, p: i32) -> i32 {
        // 4-channel MODs: ProTracker's B-3 .. C-1 (in OpenMPT's periods: 453 .. 3424); others: from period 14
        if self.song.kind == Kind::Mod { return if self.song.chans == 4 { p.clamp(453, 3424) } else { p.clamp(56, 0xFFFF) }; }
        if self.song.kind == Kind::S3m && self.song.amiga_limits { return p.clamp(0x1C5 * 4 / 4, 0x1AC0); }
        p
    }

    fn tone_porta(&mut self, ci: usize, param: u8) {
        let kind = self.song.kind;
        let gxx = self.song.compat_gxx;
        let c = &mut self.ch[ci];
        let mut param = param;
        if kind == Kind::It && !gxx {
            if param == 0 { param = c.m_porta_up; }
            c.m_porta_up = param;
            c.m_porta_down = param;
        }
        if param != 0 { c.porta_speed = param as i32; }
        c.porta_on = true;
        if c.period == 0 || c.porta_dest == 0 || c.first_tick { return; }
        let delta = c.porta_speed * 4;
        let (p, d) = (c.period, c.porta_dest);
        let np = if kind == Kind::It {
            if p < d { self.freq_slide(p, delta).min(d) } else if p > d { self.freq_slide(p, -delta).max(d) } else { p }
        } else if p < d { (p + delta).min(d) } else if p > d { (p - delta).max(d) } else { p };
        let c = &mut self.ch[ci];
        c.period = np;
        if kind == Kind::It && np == d { c.porta_dest = 0; }
    }

    fn vibrato(&mut self, ci: usize, param: u8, fine: bool) {
        let s3m = self.is_s3m();
        let c = &mut self.ch[ci];
        if param & 15 != 0 { c.vib_depth = (param & 15) as i32 * if fine && !s3m { 1 } else { 4 }; }
        if param >> 4 != 0 { c.vib_speed = (param >> 4) as i32; }
        c.vibrato_on = true;
    }

    fn pan_slide(&mut self, ci: usize, param: u8, first: bool) {
        let xm = self.is_xm();
        let it = self.is_it();
        let c = &mut self.ch[ci];
        let mut p = if param != 0 { c.m_panslide = param; param } else { c.m_panslide };
        let mut d = 0;
        if xm {
            p = if p & 0xF0 != 0 { p & 0xF0 } else { p & 0x0F };
            if !first { d = if p & 0xF0 != 0 { (p >> 4) as i32 } else { -((p & 15) as i32) }; }
        } else if p & 0x0F == 0x0F && p & 0xF0 != 0 {
            if first { d = -(((p & 0xF0) >> 2) as i32); }
        } else if p & 0xF0 == 0xF0 && p & 0x0F != 0 {
            if first { d = ((p & 15) as i32) << 2; }
        } else if !first {
            if p & 0x0F != 0 { if !it || p & 0xF0 == 0 { d = ((p & 15) as i32) << 2; } } else { d = -(((p & 0xF0) >> 2) as i32); }
        }
        if d != 0 { c.pan = (c.pan + d).clamp(0, 256); c.restore_pan = None; }
    }

    fn tempo_fx(&mut self, ci: usize, param: u8, first: bool) {
        let c = &mut self.ch[ci];
        let mut p = param;
        if self.song.kind == Kind::It {
            if p == 0 { p = c.m_midi; } else { c.m_midi = p; }
        }
        if p >= 0x20 {
            if first { self.tempo = p as u32; }
        } else if !first && matches!(self.song.kind, Kind::It) {
            let x = (p & 15) as i32;
            let t = self.tempo as i32 + if p >> 4 == 1 { x } else { -x };
            self.tempo = t.clamp(32, 255) as u32;
        }
    }

    fn tremor(&mut self, ci: usize) {
        let it = self.is_it();
        let oldfx = self.song.old_fx;
        if self.is_xm() {
            // FT2: a count-down on the ticks after the first: x + 1 ticks on, y + 1 ticks off
            if self.first_tick { return; }
            let c = &mut self.ch[ci];
            let p = c.m_tremor;
            let mut sign = c.tremor_count & 0x80;
            let mut data = (c.tremor_count & 0x7F) - 1;
            if data < 0 {
                if sign != 0 { sign = 0; data = (p & 15) as i32; } else { sign = 0x80; data = (p >> 4) as i32; }
            }
            c.tremor_count = sign | data;
            c.tremor_mute = sign == 0;
            c.fast_ramp = true;
            return;
        }
        let c = &mut self.ch[ci];
        let p = c.m_tremor;
        let mut on = (p >> 4) as i32;
        let mut off = (p & 15) as i32;
        if !it || oldfx { on += 1; off += 1; } else { on = on.max(1); off = off.max(1); }
        let n = on + off;
        if c.tremor_count >= n { c.tremor_count = 0; }
        c.tremor_mute = c.tremor_count >= on;
        c.tremor_count += 1;
        c.fast_ramp = true;
    }

    fn retrig(&mut self, ci: usize, param: u32) {
        let kind = self.song.kind;
        let tick = self.tick;
        let speed = self.speed.max(1);
        let first = self.first_tick;
        let cell = self.ch[ci].cell;
        let x = (param & 15) as i32;
        let mut doit = false;
        {
            let c = &mut self.ch[ci];
            match kind {
                Kind::It => {
                    if tick == 0 && cell.note != 0 { c.retrig_count = x; }
                    else if c.retrig_count == 0 || { c.retrig_count -= 1; c.retrig_count == 0 } { c.retrig_count = x; doit = true; }
                }
                Kind::S3m => {
                    let sp = x.max(1);
                    if c.retrig_count != 0 && c.retrig_count % sp == 0 { doit = true; }
                    c.retrig_count += 1;
                }
                Kind::Mod => {
                    let t = (tick % speed) as i32;
                    if !(t == 0 && cell.note != 0) && x != 0 && t % x == 0 { doit = true; }
                }
                Kind::Xm => {
                    if param & 0x100 != 0 {
                        // FT2's Rxy (as OpenMPT emulates it): counts every tick; on the first tick an instrument
                        // number restarts the count at 1, and a volume-column volume skips the tick
                        let is_note = (1..=120).contains(&cell.note);
                        if first {
                            if cell.ins > 0 && (is_note || cell.note == 0) { c.retrig_count = 1; }
                            if cell.vcmd == VCmd::Volume && cell.vol != 0 { return; }
                        }
                        if c.retrig_count >= x && (!first || !is_note) { doit = true; c.retrig_count = 0; }
                        c.retrig_count += 1;
                    } else if x == 0 {
                        doit = tick == 0;
                    } else if tick != 0 && tick as i32 % x == 0 {
                        doit = true;
                    } else if tick == 0 && (cell.note == 0 || cell.note > 120) && false {
                        doit = true;
                    }
                }
            }
        }
        if !doit { return; }
        let song = self.song.clone();
        if kind == Kind::It && !self.ch[ci].active { return; }
        let dv = ((param >> 4) & 15) as usize;
        let mut vol = self.ch[ci].vol;
        if dv != 0 && !(kind == Kind::Xm && cell.vcmd == VCmd::Volume) {
            if RETRIG_MUL[dv] != 0 { vol = (vol * RETRIG_MUL[dv]) >> 4; } else { vol += RETRIG_ADD[dv] << 2; }
            vol = vol.clamp(0, 256);
        }
        let note = self.ch[ci].new_note;
        if !(1..=120).contains(&note) { return; }
        let it_s3m = matches!(kind, Kind::It | Kind::S3m);
        // the old note is cut with a quick fade, whatever the instrument's new-note action (ST3 just restarts)
        if kind != Kind::S3m && self.ch[ci].active { self.push_background(ci, 0); }
        let reset_env = kind == Kind::Xm && param < 0x100;
        if kind == Kind::Xm && cell.ins != 0 && param < 0x100 { self.instrument_change(ci, cell.ins as usize, false, note); }
        let old_period = self.ch[ci].period;
        let fading = self.ch[ci].fading;
        // restart the note (IT / S3M keep envelopes and pitch: a "porta" restart)
        let c = &mut self.ch[ci];
        let s = song.samples.get(c.smp);
        if it_s3m {
            let was_active = c.active;
            c.pos = 0;
            c.wrapped = false;
            c.active = s.is_some_and(|s| s.len > 0);
            // a voice handed to the background: the channel starts afresh (from silence)
            if !was_active { c.new_voice = true; c.cur_l = 0.0; c.cur_r = 0.0; c.ramp_n = 0; }
            if kind == Kind::It && (cell.note == 0 || cell.note > 120) && old_period != 0 { c.period = old_period; }
        } else {
            self.note_change(ci, note, false, reset_env);
            if kind == Kind::Xm && fading { self.ch[ci].fading = true; }
        }
        let c = &mut self.ch[ci];
        c.vol = vol;
        c.fast_ramp = true;
        // (FT2's Rxy count already moved on past this retrig)
        if !it_s3m { c.retrig_count = if kind == Kind::Xm && param & 0x100 != 0 { 1 } else { 0 }; }
    }

    /// E-commands (MOD / XM). True when it set a pattern delay.
    fn mod_ex(&mut self, ci: usize, param: u8, first: bool, tick: u32) -> bool {
        let x = param & 15;
        let xm = self.is_xm();
        match param >> 4 {
            0x1 | 0x2 => {
                let c = &mut self.ch[ci];
                let mut x = x;
                if xm {
                    if x == 0 { x = if param >> 4 == 1 { c.m_fine_porta >> 4 } else { c.m_fine_porta & 15 }; }
                    else if param >> 4 == 1 { c.m_fine_porta = (c.m_fine_porta & 0x0F) | (x << 4); } else { c.m_fine_porta = (c.m_fine_porta & 0xF0) | x; }
                }
                if first && x != 0 {
                    let amt = x as i32 * 4 * if param >> 4 == 1 { 1 } else { -1 };
                    let p = self.freq_slide(self.ch[ci].period, amt);
                    self.ch[ci].period = self.limit_period(p);
                }
            }
            0x3 => if first { self.ch[ci].glissando = x != 0; },
            0x4 => if first { self.ch[ci].vib_type = x & 7; },
            0x5 => if first {
                let c = &mut self.ch[ci];
                c.finetune = if xm { (x as i32 - 8) * 16 } else { ((x as i32) << 28) >> 28 };
                if c.cell.note >= 1 && c.cell.note <= 120 && !c.porta_on {
                    let n = c.note;
                    let (ft, c5) = (c.finetune, c.c5);
                    let p = self.period_from_note(n, ft, c5);
                    self.ch[ci].period = p;
                    self.ch[ci].porta_dest = p;
                }
            },
            0x6 => if first { self.pattern_loop(ci, x); },
            0x7 => if first { self.ch[ci].trem_type = x & 7; },
            0x8 => if first && !xm { let c = &mut self.ch[ci]; c.pan = (x as i32 * 256 + 8) / 15; c.surround = false; },
            0x9 => self.retrig(ci, x as u32),
            0xA | 0xB => {
                let c = &mut self.ch[ci];
                let mut x = x;
                if xm {
                    if x == 0 { x = if param >> 4 == 0xA { c.m_fine_vol >> 4 } else { c.m_fine_vol & 15 }; }
                    else if param >> 4 == 0xA { c.m_fine_vol = (c.m_fine_vol & 0x0F) | (x << 4); } else { c.m_fine_vol = (c.m_fine_vol & 0xF0) | x; }
                }
                if first {
                    c.vol = (c.vol + x as i32 * 4 * if param >> 4 == 0xA { 1 } else { -1 }).clamp(0, 256);
                    if !xm { c.fast_ramp = true; }
                }
            }
            0xC => {
                if tick == x as u32 { let c = &mut self.ch[ci]; c.vol = 0; c.fast_ramp = true; }
            }
            0xE => if first && tick == 0 && self.pattern_delay == 0 { self.pattern_delay = x as u32; return true; },
            _ => {}
        }
        false
    }

    /// S-commands (S3M / IT).
    fn s3m_ex(&mut self, ci: usize, param: u8, first: bool, tick: u32, _set: &mut bool) -> bool {
        let x = param & 15;
        let it = self.is_it();
        let song = self.song.clone();
        match param >> 4 {
            0x1 => if first { self.ch[ci].glissando = x != 0; },
            0x2 => if first && !it {
                // ST3 finetune: C-4 speed from the finetune table
                const FT: [u32; 16] = [7895, 7941, 7985, 8046, 8107, 8169, 8232, 8280, 8363, 8413, 8463, 8529, 8581, 8651, 8723, 8757];
                self.ch[ci].c5 = FT[x as usize];
            },
            0x3 => if first && x <= 7 { self.ch[ci].vib_type = x & 3 | (x & 4); },
            0x4 => if first && x <= 7 { self.ch[ci].trem_type = x & 3 | (x & 4); },
            0x5 => if first && x <= 7 { self.ch[ci].pb_type = x & 3 | (x & 4); self.ch[ci].pb_pos = 0; },
            0x6 => if first && tick == 0 { self.frame_delay += x as u32; },
            0x7 => if first && it {
                match x {
                    0..=2 => {
                        // past note actions on this channel's background voices
                        for v in song.chans..self.ch.len() {
                            if self.ch[v].master != ci + 1 || !self.ch[v].active { continue; }
                            match x { 0 => { self.ch[v].fade_vol = 0; self.ch[v].fading = true; self.ch[v].fast_ramp = true; } 1 => self.key_off(v), _ => self.ch[v].fading = true }
                        }
                    }
                    3..=6 => self.ch[ci].nna = x - 3,
                    7 => self.ch[ci].venv_on = false,
                    8 => self.ch[ci].venv_on = true,
                    9 => self.ch[ci].penv_on = false,
                    10 => self.ch[ci].penv_on = true,
                    11 => self.ch[ci].fenv_on = false,
                    12 => self.ch[ci].fenv_on = true,
                    _ => {}
                }
            },
            0x8 => if first { let c = &mut self.ch[ci]; c.pan = (x as i32 * 256 + 8) / 15; c.surround = false; c.pb_offset = 0; c.restore_pan = None; },
            // surround on puts the panning in the centre (and off leaves it there)
            0x9 => if first { match x { 0 => self.ch[ci].surround = false, 1 => { self.ch[ci].surround = true; self.ch[ci].pan = 128; } _ => {} } },
            0xA => if first && it { self.ch[ci].m_hi_offset = x as u32; },
            0xB => if first { self.pattern_loop(ci, x); },
            0xC => {
                let t = if x == 0 { if it { 1 } else { 255 } } else { x as u32 };
                if first && tick == 0 { self.ch[ci].cut_tick = t as i32; }
                let _ = t;
            }
            0xE => if first && tick == 0 && self.pattern_delay == 0 { self.pattern_delay = x as u32; return true; },
            0xF => if first && it { self.ch[ci].macro_sf = x; },
            _ => {}
        }
        false
    }

    fn pattern_loop(&mut self, ci: usize, x: u8) {
        let row = self.row;
        let kind = self.song.kind;
        let c = &mut self.ch[ci];
        if x == 0 {
            c.loop_row = row;
            return;
        }
        if c.loop_count == 0 {
            c.loop_count = x as i32;
        } else {
            c.loop_count -= 1;
            if c.loop_count == 0 {
                // IT / ST3: the loop start moves past the finished loop
                if matches!(kind, Kind::It | Kind::S3m) { c.loop_row = row + 1; }
                return;
            }
        }
        self.loop_jump = Some(c.loop_row);
    }

    /// IT MIDI macros (Zxx): only the filter ones do anything here.
    fn midi_macro(&mut self, ci: usize, param: u8) {
        let (kind, val) = if param < 0x80 {
            let (k, v) = self.midi.sfx[self.ch[ci].macro_sf as usize & 15];
            (k, if v < 0 { param as i16 } else { v })
        } else {
            self.midi.zxx[(param - 0x80) as usize]
        };
        let c = &mut self.ch[ci];
        let v = val.clamp(0, 127) as u8;
        match kind {
            1 => { c.cutoff = v; c.filt_on = true; }
            2 => { c.reso = v; c.filt_on = true; }
            3 => { c.filt_mode = (v >> 4) & 1; }
            _ => {}
        }
    }
}
