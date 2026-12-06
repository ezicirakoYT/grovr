//! Per tick, every voice: tremolo / tremor / envelopes / fade-out → volume, panning envelope / panbrello → pan,
//! vibrato / arpeggio / auto-vibrato / pitch envelope → the sample increment, and the IT filter coefficients.
use super::play::*;
use super::song::*;
use super::tables::*;

/// Envelope value at tick position `pos` (linear between points).
pub fn env_value(e: &Env, pos: i32) -> f32 {
    let pts = &e.pts;
    if pts.is_empty() { return 0.0; }
    let pos = pos.max(0) as i32;
    if pos <= pts[0].0 as i32 { return pts[0].1 as f32; }
    for w in pts.windows(2) {
        let (t0, v0) = (w[0].0 as i32, w[0].1 as f32);
        let (t1, v1) = (w[1].0 as i32, w[1].1 as f32);
        if pos < t1 {
            if t1 <= t0 { return v1; }
            return v0 + (v1 - v0) * (pos - t0) as f32 / (t1 - t0) as f32;
        }
    }
    pts[pts.len() - 1].1 as f32
}

/// Advances an envelope position by a tick (FT2 or IT loop rules); true when the end was reached.
pub fn env_step(e: &Env, pos: &mut i32, key_off: bool, it: bool) -> bool {
    let pts = &e.pts;
    if pts.is_empty() { return true; }
    let last = pts[pts.len() - 1].0 as i32;
    let tick = |i: usize| pts[i.min(pts.len() - 1)].0 as i32;
    let mut p = *pos + 1;
    let mut end = false;
    if !it {
        if e.loop_on {
            let le = tick(e.le);
            let escape = e.le == e.se && e.sus_on && key_off;
            if p == le && !escape { p = tick(e.lb); }
        }
        if e.sus_on && !key_off {
            if p == tick(e.se) + 1 { p = tick(e.sb); }
        } else if p > last { p = last; end = true; }
    } else {
        let (start, stop);
        if e.sus_on && !key_off { start = tick(e.sb); stop = tick(e.se) + 1; }
        else if e.loop_on { start = tick(e.lb); stop = tick(e.le) + 1; }
        else {
            start = last; stop = last;
            if p > last { p = last; end = true; }
        }
        if p >= stop && !end { p = start; }
    }
    *pos = p;
    end
}

impl Player {
    pub fn update_voices(&mut self) {
        let song = self.song.clone();
        let it = song.kind == Kind::It;
        let xm = song.kind == Kind::Xm;
        let first = self.first_tick;
        let nch = song.chans;
        let gvol = self.gvol as f32 / 256.0;
        for vi in 0..self.ch.len() {
            if !self.ch[vi].active {
                let c = &mut self.ch[vi];
                c.out_l = 0.0;
                c.out_r = 0.0;
                continue;
            }
            let pattern = vi < nch;
            let ins = if song.instruments.is_empty() { None } else { song.instruments.get(self.ch[vi].ins) };
            // ---- volume
            let mut vol = self.ch[vi].vol + self.ch[vi].vol_swing;
            if pattern {
                let c = &mut self.ch[vi];
                if c.tremolo_on && (song.kind != Kind::Mod || !first) {
                    let oldfx_first = it && song.old_fx && first;
                    if it && !(song.old_fx && first) { c.trem_pos += 4 * c.trem_speed; }
                    if !oldfx_first {
                        let d = if it { it_lfo(c.trem_type, c.trem_pos, &mut self.rnd) } else { lfo(c.trem_type, c.trem_pos as u8, song.kind == Kind::Mod) };
                        let att = if song.kind == Kind::S3m { 6 } else { 5 };
                        vol += (d * c.trem_depth) >> att;
                    }
                    if !it && !first { c.trem_pos += c.trem_speed; }
                }
                if c.cmd == Cmd::Tremor && c.tremor_mute { vol = 0; }
            }
            let mut vol = vol.clamp(0, 256) as f32 / 256.0;
            // envelopes
            let mut pan = self.ch[vi].pan;
            let mut pitch_env = 0.0f32;
            let mut filt_env: Option<f32> = None;
            if let Some(ins) = ins {
                let c = &mut self.ch[vi];
                let venv_active = if it { c.venv_on } else { ins.venv.on };
                if venv_active && !ins.venv.pts.is_empty() {
                    vol *= env_value(&ins.venv, c.venv_pos).clamp(0.0, 64.0) / 64.0;
                }
                let penv_active = if it { c.penv_on } else { ins.penv.on };
                if penv_active && !ins.penv.pts.is_empty() {
                    let e = env_value(&ins.penv, c.penv_pos).clamp(-32.0, 32.0);
                    let p = pan as f32;
                    let room = if p > 128.0 { 256.0 - p } else { p };
                    pan = (p + e * room / 32.0).round() as i32;
                }
                if it && c.fenv_on && !ins.fenv.filter && !ins.fenv.pts.is_empty() {
                    pitch_env = env_value(&ins.fenv, c.fenv_pos).clamp(-32.0, 32.0);
                }
                if it && ins.fenv.filter && c.fenv_on && !ins.fenv.pts.is_empty() {
                    filt_env = Some(env_value(&ins.fenv, c.fenv_pos).clamp(-32.0, 32.0));
                }
            }
            // fade-out
            {
                let c = &mut self.ch[vi];
                if c.fading {
                    if ins.is_some() && c.fadeout > 0 {
                        c.fade_vol = (c.fade_vol - c.fadeout).max(0);
                    }
                    vol *= c.fade_vol as f32 / 65536.0;
                }
            }
            // envelope positions move on (after reading)
            let mut stop = false;
            if let Some(ins) = ins {
                let c = &mut self.ch[vi];
                let venv_active = if it { c.venv_on } else { ins.venv.on };
                if venv_active && !ins.venv.pts.is_empty() {
                    let end = env_step(&ins.venv, &mut c.venv_pos, c.key_off, it);
                    if end {
                        if it || c.key_off { c.fading = true; }
                        if ins.venv.pts.last().map_or(false, |p| p.1 == 0) && (c.master > 0 || it) { c.fading = true; c.fade_vol = 0; }
                    }
                }
                let penv_active = if it { c.penv_on } else { ins.penv.on };
                if penv_active && !ins.penv.pts.is_empty() { env_step(&ins.penv, &mut c.penv_pos, c.key_off, it); }
                if it && c.fenv_on && !ins.fenv.pts.is_empty() { env_step(&ins.fenv, &mut c.fenv_pos, c.key_off, it); }
            }
            {
                let c = &self.ch[vi];
                if c.fading && c.fade_vol <= 0 && c.cur_l == 0.0 && c.cur_r == 0.0 && c.ramp_n == 0 { stop = true; }
            }
            if stop {
                let c = &mut self.ch[vi];
                c.active = false;
                c.out_l = 0.0;
                c.out_r = 0.0;
                continue;
            }
            let ins_vol = self.ch[vi].ins_vol as f32 / 64.0;
            let cvol = self.ch[vi].cvol as f32 / 64.0;
            let g = vol * ins_vol * cvol * gvol * self.master;
            self.ch[vi].real_vol = (vol * ins_vol * cvol * gvol * 16384.0) as i32;
            // ---- panning
            {
                let c = &mut self.ch[vi];
                if pattern && c.panbrello_on && it {
                    let d = it_lfo(c.pb_type, c.pb_pos, &mut self.rnd);
                    if !first || true { c.pb_pos += c.pb_speed; }
                    c.pb_offset = ((d * c.pb_depth) + 2) >> 3;
                }
                pan += c.pb_offset + c.pan_swing;
            }
            let pan = pan.clamp(0, 256) as f32;
            let surround = self.ch[vi].surround;
            let (l, r) = if surround { (g * 0.5, -g * 0.5) } else { (g * (256.0 - pan) / 256.0, g * pan / 256.0) };
            // ---- pitch
            let mut period = self.ch[vi].period;
            if pattern {
                // glissando: tone portamento in semitone steps
                let c = &self.ch[vi];
                // (only while the slide runs: the row's first tick shows the plain slide position)
                if c.glissando && c.porta_on && (!first || song.kind == Kind::S3m) && period != 0 && !(xm && song.linear) && !it {
                    let n = self.note_from_period(period, c.finetune, c.c5);
                    period = self.period_from_note(n, c.finetune, c.c5);
                }
                let c = &self.ch[vi];
                if c.arp_steps != 0 && period != 0 {
                    let st = c.arp_steps;
                    period = match song.kind {
                        Kind::It => {
                            let t = tabs();
                            ((period as i64 * t.lin_up[(st as usize * 16).min(255)] as i64 + 32768) >> 16) as i32
                        }
                        Kind::Xm if song.linear => period - st * 64,
                        _ => {
                            let n = self.note_from_period(period, c.finetune, c.c5);
                            self.period_from_note((n as i32 + st).clamp(1, 120) as u8, c.finetune, c.c5)
                        }
                    };
                }
                let c = &mut self.ch[vi];
                // ProTracker's vibrato leaves the first tick alone
                if c.vibrato_on && (song.kind != Kind::Mod || !first) {
                    let adv = !first || (it && !song.old_fx);
                    if adv && it { c.vib_pos += 4 * c.vib_speed; }
                    let mut d = if it { it_lfo(c.vib_type, c.vib_pos, &mut self.rnd) } else { lfo(c.vib_type, c.vib_pos as u8, false) };
                    // ProTracker's and FT2's vibrato ramp rises in period (ST3's falls)
                    if matches!(song.kind, Kind::Mod | Kind::Xm) && c.vib_type & 3 == 1 { d = -d; }
                    let shift;
                    if it {
                        if song.old_fx { shift = 5; if first { d = 0; } } else { shift = 6; d = -d; }
                    } else if song.kind == Kind::S3m && c.cmd == Cmd::FineVibrato {
                        shift = 6 + 2;
                    } else { shift = 6; }
                    let mut depth = c.vib_depth;
                    if song.kind == Kind::S3m && c.cmd == Cmd::FineVibrato { depth *= 1; }
                    let delta = (-d * depth) / (1 << shift);
                    if adv && !it { c.vib_pos += c.vib_speed; }
                    period = self.freq_slide(period, delta);
                }
            }
            // auto-vibrato (sample)
            if let Some(s) = song.samples.get(self.ch[vi].smp) {
                let (vt, sweep, depth, rate) = s.vib;
                if depth != 0 && rate != 0 && period != 0 {
                    let c = &mut self.ch[vi];
                    if xm {
                        if sweep > 0 {
                            if !c.key_off {
                                c.av_amp += ((depth as i32) << 8) / sweep as i32;
                                if (c.av_amp >> 8) > depth as i32 { c.av_amp = (depth as i32) << 8; }
                            }
                        } else { c.av_amp = (depth as i32) << 8; }
                        c.av_pos = (c.av_pos + rate as i32) & 255;
                        let p = c.av_pos;
                        // FT2's tables: its sine starts downwards
                        let v = match vt { 1 => if p > 127 { 64 } else { -64 }, 2 => (((p >> 1) + 64) & 127) - 64, 3 => (((-(p >> 1)) + 64) & 127) - 64, _ => -(IT_SINE[p as usize] as i32) };
                        let d = (v * c.av_amp) / 16384;
                        period += d;
                    } else if it {
                        let mut a = c.av_amp + sweep as i32;
                        if a > depth as i32 * 256 { a = depth as i32 * 256; }
                        c.av_amp = a;
                        let vp = (c.av_pos & 255) as usize;
                        c.av_pos = (c.av_pos + rate as i32) & 255;
                        let w = match vt { 1 => 64 - (vp as i32 + 1) / 2, 2 => if vp < 128 { 64 } else { 0 }, 3 => { self.rnd = self.rnd.wrapping_mul(1103515245).wrapping_add(12345); ((self.rnd >> 16) & 127) as i32 - 64 } _ => IT_SINE[vp] as i32 };
                        let d = w * (a / 256) / 64;
                        period = self.freq_slide(period, d);
                    }
                }
            }
            if pitch_env != 0.0 && period != 0 {
                // IT pitch envelope: ±32 = ±16 semitones, in 1/16-semitone steps through the linear slide tables
                let l = (pitch_env * 8.0).round() as i32;
                let t = tabs();
                let m = if l < 0 { t.lin_down[(-l).min(255) as usize] } else { t.lin_up[l.min(255) as usize] };
                period = ((period as i64 * m as i64) >> 16).clamp(1, i32::MAX as i64) as i32;
            }
            let freq = self.freq16(period);
            let inc = ((freq as u128) << 32) / (RATE as u128 * 16);
            let inc = inc.min(1u128 << 40) as i64;
            // ---- filter
            if it {
                let (fenv, swing_c, swing_r) = (filt_env, self.ch[vi].cut_swing, self.ch[vi].res_swing);
                self.setup_filter(vi, fenv, swing_c, swing_r);
            }
            let c = &mut self.ch[vi];
            c.inc = if c.inc < 0 { -inc } else { inc };
            if c.period == 0 || freq == 0 { c.inc = 0; }
            c.out_l = l;
            c.out_r = r;
            c.arp_steps = if pattern { c.arp_steps } else { 0 };
        }
    }

    fn setup_filter(&mut self, vi: usize, fenv: Option<f32>, _cs: i32, _rs: i32) {
        let c = &mut self.ch[vi];
        let cutoff = c.cutoff.min(127) as i32;
        let reso = c.reso.min(127) as i32;
        // the filter envelope scales the cutoff (−32 closed, +32 the full cutoff); without one: the full cutoff
        let env_mod = match fenv { Some(e) => (e * 8.0).round() as i32, None => 256 };
        if cutoff >= 127 && reso == 0 && env_mod == 256 {
            if c.filt_on { c.filt_on = false; }
            return;
        }
        if !(c.filt_on || cutoff < 127 || reso > 0 || fenv.is_some()) { return; }
        let computed = (cutoff * (env_mod + 256)) as f32;
        let mut fc = 110.0f32 * 2f32.powf(0.25 + computed / (24.0 * 512.0));
        fc = fc.clamp(120.0, 20000.0);
        if fc * 2.0 > RATE as f32 { fc = RATE as f32 / 2.0; }
        let dmp = 10f32.powf(-(reso as f32) * ((24.0 / 128.0) / 20.0));
        let r = RATE as f32 / (2.0 * std::f32::consts::PI * fc);
        let d = dmp * r + dmp - 1.0;
        let e = r * r;
        let fg = 1.0 / (1.0 + d + e);
        c.fa0 = fg;
        c.fb0 = (d + e + e) / (1.0 + d + e);
        c.fb1 = -e / (1.0 + d + e);
        c.fhp = c.filt_mode == 1;
        if c.fhp { c.fa0 = 1.0 - fg; }
        if !c.filt_on || c.filt_reset { c.fy = [0.0; 4]; }
        c.filt_reset = false;
        c.filt_on = true;
    }
}

/// IT's LFO waveforms on a 256-step position (±64).
pub fn it_lfo(w: u8, pos: i32, rnd: &mut u32) -> i32 {
    let p = (pos & 255) as usize;
    match w & 3 {
        0 => IT_SINE[p] as i32,
        1 => 64 - (p as i32 + 1) / 2,
        2 => if p < 128 { 64 } else { 0 },
        _ => { *rnd = rnd.wrapping_mul(1103515245).wrapping_add(12345); ((*rnd >> 16) & 127) as i32 - 64 }
    }
}
