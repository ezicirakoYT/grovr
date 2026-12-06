//! HuC6280 PSG (PC Engine / TurboGrafx-16): six channels each playing a 32-step 5-bit wavetable (or a direct DDA
//! level), 12-bit period, 1.5 dB volume steps with per-channel and master left / right balance; channels 5 and 6
//! can play noise, and channel 2 can frequency-modulate channel 1 (the LFO). Rendered at clock / 16, the wave
//! position stepped by whole clocks.
use super::Chip;

pub const W: u32 = 16;

#[derive(Default, Clone, Copy)]
struct Ch { freq: u16, ctrl: u8, bal: u8, wave: [u8; 32], widx: usize, cnt: u32, idx: usize, dda: u8, noise: u8, ncnt: u32, lfsr: u32 }

pub struct Huc {
    ch: [Ch; 6],
    sel: usize,
    main: u8,
    lfo_freq: u8,
    lfo_ctrl: u8,
    vol: [f32; 32],
}

impl Huc {
    pub fn new() -> Huc {
        let mut ch = [Ch::default(); 6];
        for c in &mut ch { c.lfsr = 1; }
        let mut vol = [0f32; 32];
        for (i, v) in vol.iter_mut().enumerate().take(31) { *v = 10f32.powf(-1.5 * i as f32 / 20.0); }
        Huc { ch, sel: 0, main: 0, lfo_freq: 0, lfo_ctrl: 0, vol }
    }
}

impl Chip for Huc {
    fn write(&mut self, _port: u8, r: u8, v: u8) {
        let c = &mut self.ch[self.sel.min(5)];
        match r & 15 {
            0 => self.sel = (v & 7) as usize,
            1 => self.main = v,
            2 => c.freq = (c.freq & 0xf00) | v as u16,
            3 => c.freq = (c.freq & 0xff) | ((v as u16 & 15) << 8),
            4 => { if c.ctrl & 0x40 != 0 && v & 0x40 == 0 { c.widx = 0; } c.ctrl = v; }
            5 => c.bal = v,
            6 => {
                let d = v & 0x1f;
                if c.ctrl & 0x40 != 0 { c.dda = d; } else { c.wave[c.widx & 31] = d; c.widx = (c.widx + 1) & 31; }
            }
            7 => if self.sel >= 4 { c.noise = v },
            8 => self.lfo_freq = v,
            9 => self.lfo_ctrl = v,
            _ => {}
        }
    }
    fn render(&mut self, out: &mut [[f32; 2]]) {
        let (ml, mr) = (((self.main >> 3) & 0x1e) as i32, ((self.main << 1) & 0x1e) as i32);
        for o in out.iter_mut() {
            let (mut l, mut r) = (0f32, 0f32);
            let lfo = self.lfo_ctrl & 3 != 0 && self.lfo_ctrl & 0x80 == 0;
            for i in 0..6 {
                let c = self.ch[i];
                if c.ctrl & 0x80 == 0 { continue; }
                if lfo && i == 1 { // channel 2 only modulates
                    let per = (c.freq as u32).max(1) * (self.lfo_freq as u32).max(1);
                    let ch = &mut self.ch[1];
                    ch.cnt += W;
                    while ch.cnt >= per { ch.cnt -= per; ch.idx = (ch.idx + 1) & 31; }
                    continue;
                }
                let al = (c.ctrl & 0x1f) as i32;
                let (bl, br) = (((c.bal >> 3) & 0x1e) as i32, ((c.bal << 1) & 0x1e) as i32);
                let vl = self.vol[((0x1f - ml) + (0x1f - al) + (0x1f - bl)).min(31) as usize];
                let vr = self.vol[((0x1f - mr) + (0x1f - al) + (0x1f - br)).min(31) as usize];
                let s: f32 = if c.ctrl & 0x40 != 0 { c.dda as f32 - 16.0 }
                else if i >= 4 && c.noise & 0x80 != 0 {
                    let per = (((c.noise & 0x1f) ^ 0x1f) as u32 * 64).max(32);
                    let ch = &mut self.ch[i];
                    ch.ncnt += W;
                    while ch.ncnt >= per {
                        ch.ncnt -= per;
                        let b = (ch.lfsr ^ (ch.lfsr >> 1) ^ (ch.lfsr >> 11) ^ (ch.lfsr >> 12) ^ (ch.lfsr >> 17)) & 1;
                        ch.lfsr = (ch.lfsr >> 1) | (b << 17);
                    }
                    if ch.lfsr & 1 != 0 { 15.0 } else { -16.0 }
                } else {
                    let mut per = if c.freq == 0 { 4096 } else { c.freq as i32 };
                    if lfo && i == 0 {
                        let m = self.ch[1].wave[self.ch[1].idx] as i32 - 16;
                        per = (per + (m << [0, 0, 4, 8][(self.lfo_ctrl & 3) as usize])).clamp(1, 4096);
                    }
                    let ch = &mut self.ch[i];
                    ch.cnt += W;
                    while ch.cnt >= per as u32 { ch.cnt -= per as u32; ch.idx = (ch.idx + 1) & 31; }
                    ch.wave[ch.idx] as f32 - 16.0
                };
                l += s * vl;
                r += s * vr;
            }
            *o = [l / 16.0 * 0.2, r / 16.0 * 0.2];
        }
    }
}
