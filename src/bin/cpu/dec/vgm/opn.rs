//! The OPN family's FM part: YM2612 / YM3438 (OPN2: 6 channels, DAC on channel 6, 9-bit output with the YM2612's
//! "ladder" distortion), YM2203 (OPN: 3 channels, mono, no LFO), YM2608 (OPNA: 6 channels, LFO, stereo, ADPCM-B)
//! and YM2610 / YM2610B (OPNB: 4 or 6 channels, ADPCM-A × 6 and ADPCM-B from ROM). The SSG of the OPN / OPNA / OPNB
//! is a separate AY (psg.rs) at its own clock; the YM2608's rhythm section needs the chip's internal sample ROM,
//! which isn't here, so it stays silent.
//!
//! One sample per FM cycle (clock / 144, the YM2203 clock / 72): envelope every third sample, the LFO counter, the
//! phase steps from F-number, block, detune and multiple, then the eight algorithms (fm.rs).
use super::fm::{self, eff_rate, Env};
use super::Chip;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind { Ym2612 { ladder: bool }, Ym2203, Ym2608, Ym2610 { six: bool } }

#[derive(Clone, Copy, Default)]
struct Op {
    dt: u8, mul: u8, tl: u8, ks: u8, ar: u8, dr: u8, sr: u8, rr: u8, sl: u8, am: bool,
    env: Env,
    phase: u32,
    step: u32,
    key: bool,
    kc: u32,
}

#[derive(Clone, Copy, Default)]
struct Ch {
    op: [Op; 4], // S1, S2, S3, S4
    fnum: u16,
    block: u8,
    alg: u8,
    fb: u8,
    l: bool,
    r: bool,
    ams: u8,
    pms: u8,
    fbm: [i32; 2],
    dirty: bool,
}

/// ADPCM-A: six 4-bit ADPCM voices from ROM at a third of the FM rate (YM2610).
#[derive(Default, Clone, Copy)]
struct VoiceA { start: u16, end: u16, l: bool, r: bool, lvl: u8, on: bool, addr: u32, nib: bool, byte: u8, acc: i32, idx: i32 }

/// ADPCM-B (DELTA-T): one voice, from ROM / RAM, at a rate set by delta-N.
#[derive(Default)]
struct VoiceB { ctrl1: u8, ctrl2: u8, start: u16, end: u16, delta: u16, lvl: u8, on: bool, addr: u32, nib: bool, byte: u8, pos: u32, acc: i32, prev: i32, step: i32 }

pub struct Opn {
    kind: Kind,
    nch: usize,
    ch: [Ch; 6],
    latch: u8,
    latch3: u8,
    ch3f: [u16; 3],
    ch3b: [u8; 3],
    mode: u8,
    lfo_on: bool,
    lfo_rate: u8,
    lfo_cnt: u32,
    eg: u32,
    dac_on: bool,
    dac: i32,
    a: [VoiceA; 6],
    a_tl: u8,
    a_rom: Vec<u8>,
    b: VoiceB,
    b_rom: Vec<u8>,
    /// running without output (a seek): only the state is kept up
    fast: bool,
}

const SLOT: [usize; 4] = [0, 2, 1, 3]; // register order S1, S3, S2, S4

impl Opn {
    pub fn new(kind: Kind) -> Opn {
        let nch = if kind == Kind::Ym2203 { 3 } else { 6 };
        let mut ch = [Ch::default(); 6];
        for c in &mut ch { c.l = true; c.r = true; c.dirty = true; }
        Opn { kind, nch, ch, latch: 0, latch3: 0, ch3f: [0; 3], ch3b: [0; 3], mode: 0, lfo_on: false, lfo_rate: 0, lfo_cnt: 0, eg: 0,
              dac_on: false, dac: 0, a: [VoiceA::default(); 6], a_tl: 0, a_rom: Vec::new(), b: VoiceB { step: 127, ..Default::default() }, b_rom: Vec::new(), fast: false }
    }
    fn opna(&self) -> bool { self.kind != Kind::Ym2203 }
    /// The block and F-number operator `s` of channel `c` plays.
    fn freq(&self, c: usize, s: usize) -> (u32, u32) {
        if c == 2 && self.mode != 0 && s != 3 {
            let i = [1, 2, 0][s];
            return (self.ch3b[i] as u32, self.ch3f[i] as u32);
        }
        (self.ch[c].block as u32, self.ch[c].fnum as u32)
    }
    fn prepare(&mut self, c: usize) {
        for s in 0..4 {
            let (block, fnum) = self.freq(c, s);
            let bf = block << 11 | fnum;
            let kc = ((bf >> 10) & 15) << 1 | ((0xfe80u32 >> ((bf >> 7) & 15)) & 1);
            let o = &mut self.ch[c].op[s];
            o.kc = kc;
            let ksr = kc >> (o.ks ^ 3);
            o.env.rate = [0, eff_rate(o.ar as u32 * 2, ksr), eff_rate(o.dr as u32 * 2, ksr), eff_rate(o.sr as u32 * 2, ksr), eff_rate(o.rr as u32 * 4 + 2, ksr)];
            let sl = o.sl as u32;
            o.env.sl = (sl | ((sl + 1) & 0x10)) << 5;
        }
        for s in 0..4 { self.ch[c].op[s].step = self.step(c, s, 0); }
        self.ch[c].dirty = false;
    }
    fn step(&self, c: usize, s: usize, pm: i32) -> u32 {
        let (block, fnum) = self.freq(c, s);
        let o = &self.ch[c].op[s];
        let mut f = (fnum << 1) as i32;
        let pms = self.ch[c].pms as u32;
        if pm != 0 && pms != 0 && self.lfo_on && self.opna() { f += pm_adjust((fnum >> 4) & 0x7f, pms, pm); }
        let f = (f & 0xfff) as u32;
        let st = ((((f << block) >> 2) as i32 + fm::detune(o.dt, o.kc)) & 0x1ffff) as u32;
        let mul = if o.mul == 0 { 1 } else { o.mul as u32 * 2 };
        (st * mul) >> 1
    }
    fn key(&mut self, c: usize, mask: u8) {
        if self.ch[c].dirty { self.prepare(c); }
        for s in 0..4 {
            let on = mask >> s & 1 != 0;
            let o = &mut self.ch[c].op[s];
            if on && !o.key { if o.env.attack(false) { o.phase = 0; } } else if !on && o.key { o.env.release(); }
            o.key = on;
        }
    }
    fn write_a(&mut self, r: u8, v: u8) {
        match r {
            0x00 => for i in 0..6 {
                if v >> i & 1 == 0 { continue; }
                let a = &mut self.a[i];
                if v & 0x80 != 0 { a.on = false; } else { *a = VoiceA { on: true, addr: (a.start as u32) << 8, nib: false, acc: 0, idx: 0, ..*a }; }
            },
            0x01 => self.a_tl = v & 0x3f,
            0x08..=0x0d => { let a = &mut self.a[(r - 8) as usize]; a.l = v & 0x80 != 0; a.r = v & 0x40 != 0; a.lvl = v & 0x1f; }
            0x10..=0x15 => { let a = &mut self.a[(r - 0x10) as usize]; a.start = (a.start & 0xff00) | v as u16; }
            0x18..=0x1d => { let a = &mut self.a[(r - 0x18) as usize]; a.start = (a.start & 0xff) | (v as u16) << 8; }
            0x20..=0x25 => { let a = &mut self.a[(r - 0x20) as usize]; a.end = (a.end & 0xff00) | v as u16; }
            0x28..=0x2d => { let a = &mut self.a[(r - 0x28) as usize]; a.end = (a.end & 0xff) | (v as u16) << 8; }
            _ => {}
        }
    }
    fn b_shift(&self) -> u32 {
        match self.kind { Kind::Ym2610 { .. } => 8, _ => if self.b.ctrl2 & 3 == 0 { 2 } else { 5 } }
    }
    fn write_b(&mut self, r: u8, v: u8) {
        let sh = self.b_shift();
        let b = &mut self.b;
        match r {
            0x00 => {
                b.ctrl1 = v;
                if v & 1 != 0 || v & 0x80 == 0 { b.on = false; }
                else { b.on = true; b.addr = (b.start as u32) << sh; b.nib = false; b.pos = 0; b.acc = 0; b.prev = 0; b.step = 127; }
            }
            0x01 => b.ctrl2 = v,
            0x02 => b.start = (b.start & 0xff00) | v as u16,
            0x03 => b.start = (b.start & 0xff) | (v as u16) << 8,
            0x04 => b.end = (b.end & 0xff00) | v as u16,
            0x05 => b.end = (b.end & 0xff) | (v as u16) << 8,
            0x09 => b.delta = (b.delta & 0xff00) | v as u16,
            0x0a => b.delta = (b.delta & 0xff) | (v as u16) << 8,
            0x0b => b.lvl = v,
            _ => {}
        }
    }
    fn clock_a(&mut self) {
        for a in &mut self.a {
            if !a.on { a.acc = 0; continue; }
            let data;
            if !a.nib {
                let end = ((a.end as u32) + 1) << 8;
                if (a.addr ^ end) & 0xfffff == 0 { a.on = false; a.acc = 0; continue; }
                a.byte = self.a_rom.get(a.addr as usize).copied().unwrap_or(0);
                a.addr += 1;
                data = a.byte >> 4;
                a.nib = true;
            } else { data = a.byte & 15; a.nib = false; }
            const STEPS: [i32; 49] = [16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66, 73, 80, 88, 97, 107, 118, 130, 143, 157,
                173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449, 494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552];
            const INC: [i32; 8] = [-1, -1, -1, -1, 2, 5, 7, 9];
            let mut d = (2 * (data as i32 & 7) + 1) * STEPS[a.idx as usize] / 8;
            if data & 8 != 0 { d = -d; }
            a.acc = (a.acc + d) & 0xfff;
            a.idx = (a.idx + INC[(data & 7) as usize]).clamp(0, 48);
        }
    }
    fn clock_b(&mut self) {
        let sh = self.b_shift();
        let b = &mut self.b;
        let external = matches!(self.kind, Kind::Ym2610 { .. }) || b.ctrl1 & 0x20 != 0;
        if !b.on || !external { return; }
        let p = b.pos + b.delta as u32;
        b.pos = p & 0xffff;
        if p < 0x10000 { return; }
        if !b.nib { b.byte = self.b_rom.get(b.addr as usize).copied().unwrap_or(0); }
        let data = if b.nib { b.byte & 15 } else { b.byte >> 4 };
        b.nib = !b.nib;
        if !b.nib {
            let end = (((b.end as u32) + 1) << sh).wrapping_sub(1);
            if b.addr == end {
                if b.ctrl1 & 0x10 != 0 { b.addr = (b.start as u32) << sh; b.acc = 0; b.prev = 0; b.step = 127; }
                else { b.on = false; b.acc = 0; b.prev = 0; return; }
            } else { b.addr = (b.addr + 1) & 0xffffff; }
        }
        b.prev = b.acc;
        let mut d = (2 * (data as i32 & 7) + 1) * b.step / 8;
        if data & 8 != 0 { d = -d; }
        b.acc = (b.acc + d).clamp(-32768, 32767);
        const SCALE: [i32; 8] = [57, 57, 57, 57, 77, 102, 128, 153];
        b.step = (b.step * SCALE[(data & 7) as usize] / 64).clamp(127, 24576);
    }
}

/// The LFO's phase-modulation offset to (F-number << 1), from its top 7 bits, the PM depth and the LFO value.
fn pm_adjust(fbits: u32, pms: u32, pm: i32) -> i32 {
    const SH: [[u8; 8]; 8] = [
        [0x77; 8],
        [0x77, 0x77, 0x77, 0x77, 0x72, 0x72, 0x72, 0x72],
        [0x77, 0x77, 0x77, 0x72, 0x72, 0x72, 0x17, 0x17],
        [0x77, 0x77, 0x72, 0x72, 0x17, 0x17, 0x12, 0x12],
        [0x77, 0x77, 0x72, 0x17, 0x17, 0x17, 0x12, 0x07],
        [0x77, 0x77, 0x17, 0x12, 0x07, 0x07, 0x02, 0x01],
        [0x77, 0x77, 0x17, 0x12, 0x07, 0x07, 0x02, 0x01],
        [0x77, 0x77, 0x17, 0x12, 0x07, 0x07, 0x02, 0x01],
    ];
    let sh = SH[pms as usize & 7][(pm.unsigned_abs() & 7) as usize];
    let mut a = ((fbits >> (sh & 15)) + (fbits >> (sh >> 4))) as i32;
    if pms > 5 { a <<= pms - 5; }
    a >>= 2;
    if pm < 0 { -a } else { a }
}

impl Chip for Opn {
    fn write(&mut self, port: u8, r: u8, v: u8) {
        let p = (port & 1) as usize;
        let six = self.nch == 6;
        if p == 1 && !six { return; }
        match self.kind {
            Kind::Ym2610 { .. } if p == 1 && r < 0x30 => return self.write_a(r, v),
            Kind::Ym2610 { .. } if p == 0 && (0x10..0x20).contains(&r) => return self.write_b(r - 0x10, v),
            Kind::Ym2608 if p == 1 && r < 0x10 => return self.write_b(r, v),
            _ => {}
        }
        if r < 0x30 {
            if p != 0 { return; }
            match r {
                0x22 => { self.lfo_on = v & 8 != 0; self.lfo_rate = v & 7; }
                0x27 => { let m = v >> 6; if m != self.mode { self.mode = m; self.ch[2].dirty = true; } }
                0x28 => {
                    let c = (v & 3) as usize;
                    if c == 3 { return; }
                    let c = c + if six && v & 4 != 0 { 3 } else { 0 };
                    if c < self.nch { self.key(c, v >> 4); }
                }
                0x2a => self.dac = (v as i32 - 128) * 2,
                0x2b => self.dac_on = v & 0x80 != 0,
                _ => {}
            }
            return;
        }
        let c = (r & 3) as usize;
        if c == 3 { return; }
        let c = c + 3 * p;
        if c >= self.nch { return; }
        if r < 0xa0 {
            let o = &mut self.ch[c].op[SLOT[((r >> 2) & 3) as usize]];
            match r & 0xf0 {
                0x30 => { o.dt = (v >> 4) & 7; o.mul = v & 15; }
                0x40 => o.tl = v & 0x7f,
                0x50 => { o.ks = v >> 6; o.ar = v & 31; }
                0x60 => { o.am = v & 0x80 != 0; o.dr = v & 31; }
                0x70 => o.sr = v & 31,
                0x80 => { o.sl = v >> 4; o.rr = v & 15; }
                _ => o.env.ssg = v & 15,
            }
            self.ch[c].dirty = true;
            return;
        }
        match r & 0xfc {
            0xa0 => { let ch = &mut self.ch[c]; ch.fnum = ((self.latch as u16 & 7) << 8) | v as u16; ch.block = (self.latch >> 3) & 7; ch.dirty = true; }
            0xa4 => self.latch = v & 0x3f,
            0xa8 if p == 0 => { self.ch3f[c] = ((self.latch3 as u16 & 7) << 8) | v as u16; self.ch3b[c] = (self.latch3 >> 3) & 7; self.ch[2].dirty = true; }
            0xac if p == 0 => self.latch3 = v & 0x3f,
            0xb0 => { self.ch[c].fb = (v >> 3) & 7; self.ch[c].alg = v & 7; }
            0xb4 if self.opna() => { let ch = &mut self.ch[c]; ch.l = v & 0x80 != 0; ch.r = v & 0x40 != 0; ch.ams = (v >> 4) & 3; ch.pms = v & 7; ch.dirty = true; }
            _ => {}
        }
    }
    fn render(&mut self, out: &mut [[f32; 2]]) {
        let t = fm::tabs();
        let opna = self.opna();
        let ladder = matches!(self.kind, Kind::Ym2612 { ladder: true });
        let is2612 = matches!(self.kind, Kind::Ym2612 { .. });
        let mask: u8 = match self.kind { Kind::Ym2610 { six: false } => 0b110110, _ => 0b111111 };
        for o in out.iter_mut() {
            // LFO
            let (mut am, mut pm) = (0u32, 0i32);
            if opna {
                if !self.lfo_on { self.lfo_cnt = 0; am = 0x3f; } else {
                    const MAXC: [u32; 8] = [109, 78, 72, 68, 63, 45, 9, 6];
                    let sub = self.lfo_cnt & 0xff;
                    self.lfo_cnt = self.lfo_cnt.wrapping_add(1);
                    if sub >= MAXC[self.lfo_rate as usize] { self.lfo_cnt = self.lfo_cnt.wrapping_add(0x101 - sub); }
                    am = (self.lfo_cnt >> 8) & 0x3f;
                    if (self.lfo_cnt >> 14) & 1 == 0 { am ^= 0x3f; }
                    let mut p = ((self.lfo_cnt >> 10) & 7) as i32;
                    if (self.lfo_cnt >> 13) & 1 != 0 { p ^= 7; }
                    pm = if (self.lfo_cnt >> 14) & 1 != 0 { -p } else { p };
                }
            }
            // envelope clock every third sample
            self.eg = self.eg.wrapping_add(1);
            if self.eg & 3 == 3 { self.eg = self.eg.wrapping_add(1); }
            let eg_tick = self.eg & 3 == 0;
            let egc = self.eg >> 2;
            if eg_tick && matches!(self.kind, Kind::Ym2610 { .. }) { self.clock_a(); }
            if matches!(self.kind, Kind::Ym2610 { .. } | Kind::Ym2608) { self.clock_b(); }
            let (mut l, mut r) = (0i32, 0i32);
            for c in 0..self.nch {
                if mask >> c & 1 == 0 { continue; }
                if self.ch[c].dirty { self.prepare(c); }
                let dac_here = is2612 && c == 5 && self.dac_on;
                let ch = &self.ch[c];
                if fm::idle(&[&ch.op[0].env, &ch.op[1].env, &ch.op[2].env, &ch.op[3].env], &ch.fbm) {
                    if !self.fast && is2612 {
                        let v = if dac_here { self.dac } else { 0 };
                        let (vl, vr) = (if ch.l { v } else { 0 }, if ch.r { v } else { 0 });
                        if ladder { l += if vl < 0 { vl - 3 } else { vl + 4 }; r += if vr < 0 { vr - 3 } else { vr + 4 }; } else { l += vl; r += vr; }
                    }
                    continue;
                }
                let dyn_pm = pm != 0 && self.ch[c].pms != 0 && self.lfo_on;
                let mut ph = [0u32; 4];
                let mut att = [0u32; 4];
                let amo = if self.ch[c].ams != 0 && opna { (am << 1) >> ((1u32 << (self.ch[c].ams ^ 3)) - 1) } else { 0 };
                for s in 0..4 {
                    let st = if dyn_pm { self.step(c, s, pm) } else { self.ch[c].op[s].step };
                    let op = &mut self.ch[c].op[s];
                    if op.env.ssg & 8 != 0 { if op.env.ssg_clock() { op.phase = 0; } } else { op.env.inv = false; }
                    if eg_tick { op.env.clock(egc); }
                    op.phase = op.phase.wrapping_add(st) & 0xfffff;
                    ph[s] = op.phase >> 10;
                    att[s] = op.env.out((op.tl as u32) << 3, if op.am { amo } else { 0 });
                }
                let ch = &mut self.ch[c];
                if self.fast || dac_here {
                    fm::feed(t, 0, ch.fb as u32, &mut ch.fbm, ph[0], att[0]);
                    if self.fast { continue; }
                }
                let quiet = dac_here || (att.iter().all(|&a| a >= 0x380) && ch.fbm == [0, 0]);
                let (rshift, clip) = if is2612 { (5, 256) } else if self.kind == Kind::Ym2203 { (0, 32767) } else { (1, 32767) };
                let mut v = if quiet { 0 } else { fm::alg4(t, ch.alg as usize, ch.fb as u32, &mut ch.fbm, ph, att, [0; 4], rshift, clip, None) };
                if is2612 {
                    if dac_here { v = self.dac; }
                    let (vl, vr) = (if ch.l { v } else { 0 }, if ch.r { v } else { 0 });
                    if ladder { l += if vl < 0 { vl - 3 } else { vl + 4 }; r += if vr < 0 { vr - 3 } else { vr + 4 }; } else { l += vl; r += vr; }
                } else {
                    if ch.l { l += v; }
                    if ch.r { r += v; }
                }
            }
            let (fl, fr) = if is2612 {
                const K: f32 = 128.0 * 64.0 / (6.0 * 65.0) / 32768.0;
                // the ladder lifts every idle channel 4 steps; take that constant off (stateless, so seeks stay exact)
                let off = if ladder { 24 } else { 0 };
                ((l - off) as f32 * K, (r - off) as f32 * K)
            } else {
                if matches!(self.kind, Kind::Ym2610 { .. }) {
                    let vol = |a: &VoiceA, tl: u8| -> i32 {
                        let v = (a.lvl as i32 ^ 0x1f) + (tl as i32 ^ 0x3f);
                        if v >= 63 { return 0; }
                        let mul = 15 - (v & 7);
                        let sh = 5 + (v >> 3);
                        ((((a.acc << 4) as i16 as i32) * mul) >> sh) & !3
                    };
                    for a in &self.a {
                        if !a.on { continue; }
                        let v = vol(a, self.a_tl);
                        if a.l { l += v; }
                        if a.r { r += v; }
                    }
                }
                if matches!(self.kind, Kind::Ym2610 { .. } | Kind::Ym2608) && self.b.on {
                    let b = &self.b;
                    let v = (b.prev * (((b.pos ^ 0xffff) + 1) as i32) + b.acc * b.pos as i32) >> 16;
                    let v = (v * b.lvl as i32) >> 9;
                    if b.ctrl2 & 0x80 != 0 { l += v; }
                    if b.ctrl2 & 0x40 != 0 { r += v; }
                }
                if self.kind != Kind::Ym2203 { l = l.clamp(-32768, 32767); r = r.clamp(-32768, 32767); }
                (l as f32 / 32768.0, r as f32 / 32768.0)
            };
            *o = [fl, fr];
        }
    }
    fn skip(&mut self, n: usize) { self.fast = true; super::skip_by_render(self, n); self.fast = false; }
    fn rom(&mut self, kind: u8, total: u32, start: u32, data: &[u8]) {
        let rom = match kind { 0x81 | 0x83 => &mut self.b_rom, 0x82 => &mut self.a_rom, _ => return };
        super::load_rom(rom, total, start, data);
    }
}
