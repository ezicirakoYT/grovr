//! The Famicom Disk System's sound: one 64-step 6-bit wavetable channel with a volume envelope, frequency
//! modulation from a 64-step table of 3-bit deltas (with its own envelope as the depth), four master volumes. The
//! unit's behaviour (including the modulator's odd rounding) follows hardware tests as documented on NESdev and in
//! NSFPlay. Event-driven: the clock jumps to the next wave step, modulator step or envelope tick. The output goes
//! through the cartridge's ~2 kHz RC low-pass (applied by the caller's output buffer).
use super::apu::PULSE15;
use super::blip::Blip;

pub struct Fds {
    wave: [u8; 64],
    modt: [u8; 64],
    env_off: [bool; 2],
    env_up: [bool; 2],
    env_speed: [u8; 2],
    env_gain: [u8; 2],
    env_timer: [u64; 2],
    master_speed: u8,
    wav_halt: bool,
    env_halt: bool,
    mod_halt: bool,
    wav_write: bool,
    master_vol: u8,
    wfreq: u32,
    mfreq: u32,
    wphase: u32,
    mphase: u32,
    mod_pos: u8,
    feff: u32,
    fout: i32,
    time: u64,
    level: f32,
    gain: f32,
}

const VOL: usize = 0;
const MOD: usize = 1;
const MASTER: [f32; 4] = [1.0, 2.0 / 3.0, 0.5, 0.4];
const BIAS: [i32; 8] = [0, 1, 2, 4, 0, -4, -2, -1];

impl Fds {
    pub fn new(gain: f32) -> Fds {
        let mut f = Fds {
            wave: [0; 64],
            modt: [0; 64],
            env_off: [true; 2],
            env_up: [false; 2],
            env_speed: [0; 2],
            env_gain: [0; 2],
            env_timer: [0; 2],
            master_speed: 0xFF,
            wav_halt: true,
            env_halt: true,
            mod_halt: true,
            wav_write: false,
            master_vol: 0,
            wfreq: 0,
            mfreq: 0,
            wphase: 0,
            mphase: 0,
            mod_pos: 0,
            feff: 0,
            fout: 0,
            time: 0,
            level: 0.0,
            // the loudest output (volume 32, sample 63, master 2/2) is ~2.4 APU pulses
            gain: gain * 2.4 * PULSE15 / (32.0 * 63.0),
        };
        // what the FDS BIOS leaves behind
        let mut sink = Blip::new(1789772.7272);
        for (a, v) in [(0x4080, 0x80), (0x408A, 0xE8), (0x4082, 0), (0x4083, 0x80), (0x4084, 0x80), (0x4085, 0), (0x4086, 0), (0x4087, 0x80), (0x4089, 0)] {
            f.write(0, a, v, &mut sink);
        }
        f.level = 0.0;
        f
    }

    fn env_running(&self, i: usize) -> bool { !self.env_halt && !self.wav_halt && self.master_speed != 0 && !self.env_off[i] }
    fn env_period(&self, i: usize) -> u64 { (self.env_speed[i] as u64 + 1) * self.master_speed as u64 * 8 }

    fn recalc(&mut self) {
        let mut m = 0i32;
        if self.env_gain[MOD] != 0 {
            let pos = if self.mod_pos < 64 { self.mod_pos as i32 } else { self.mod_pos as i32 - 128 };
            let mut temp = pos * self.env_gain[MOD] as i32;
            let rem = temp & 0x0F;
            temp >>= 4;
            if rem > 0 && temp & 0x80 == 0 { if pos < 0 { temp -= 1 } else { temp += 2 } }
            while temp >= 192 { temp -= 256; }
            while temp < -64 { temp += 256; }
            temp *= self.wfreq as i32;
            let rem = temp & 0x3F;
            temp >>= 6;
            if rem >= 32 { temp += 1; }
            m = temp;
        }
        self.feff = (self.wfreq as i32 + m).max(0) as u32;
        if !self.wav_write {
            self.fout = self.wave[((self.wphase >> 16) & 63) as usize] as i32 * self.env_gain[VOL].min(32) as i32;
        }
    }

    fn emit(&mut self, t: u64, blip: &mut Blip) {
        let m = self.fout as f32 * MASTER[self.master_vol as usize];
        if m != self.level { blip.add(t, (m - self.level) * self.gain); self.level = m; }
    }

    fn advance(&mut self, dt: u64) {
        if !self.mod_halt {
            let before = self.mphase >> 16;
            self.mphase = (self.mphase as u64 + dt * self.mfreq as u64) as u32 & 0x3FFFFF;
            let after = self.mphase >> 16;
            let steps = (after.wrapping_sub(before)) & 63;
            for p in before..before + steps {
                let w = self.modt[(p & 63) as usize];
                if w == 4 { self.mod_pos = 0 } else { self.mod_pos = (self.mod_pos as i32 + BIAS[w as usize]) as u8 & 0x7F }
            }
        }
        if !self.wav_halt { self.wphase = (self.wphase as u64 + dt * self.feff as u64) as u32 & 0x3FFFFF; }
        for i in 0..2 {
            if self.env_running(i) {
                self.env_timer[i] += dt;
                let p = self.env_period(i);
                while self.env_timer[i] >= p {
                    self.env_timer[i] -= p;
                    if self.env_up[i] { if self.env_gain[i] < 32 { self.env_gain[i] += 1 } } else if self.env_gain[i] > 0 { self.env_gain[i] -= 1 }
                }
            }
        }
    }

    pub fn run_until(&mut self, end: u64, blip: &mut Blip) {
        while self.time < end {
            let mut dt = end - self.time;
            let mut event = false;
            let mut take = |d: u64, dt: &mut u64| if d <= *dt { *dt = d; event = true; };
            if !self.wav_halt && self.feff > 0 { take((0x10000 - (self.wphase & 0xFFFF) as u64).div_ceil(self.feff as u64), &mut dt); }
            if !self.mod_halt && self.mfreq > 0 { take((0x10000 - (self.mphase & 0xFFFF) as u64).div_ceil(self.mfreq as u64), &mut dt); }
            for i in 0..2 {
                if self.env_running(i) { take(self.env_period(i).saturating_sub(self.env_timer[i]).max(1), &mut dt); }
            }
            self.advance(dt);
            self.time += dt;
            if event {
                self.recalc();
                let t = self.time;
                self.emit(t, blip);
            }
        }
    }

    pub fn read(&mut self, t: u64, addr: u16, blip: &mut Blip) -> Option<u8> {
        self.run_until(t, blip);
        match addr {
            0x4040..=0x407F => Some(self.wave[(addr - 0x4040) as usize]),
            0x4090 => Some(self.env_gain[VOL] | 0x40),
            0x4092 => Some(self.env_gain[MOD] | 0x40),
            _ => None,
        }
    }

    pub fn write(&mut self, t: u64, addr: u16, v: u8, blip: &mut Blip) {
        self.run_until(t, blip);
        match addr {
            0x4040..=0x407F => if self.wav_write { self.wave[(addr - 0x4040) as usize] = v & 0x3F },
            0x4080 | 0x4084 => {
                let i = if addr == 0x4080 { VOL } else { MOD };
                self.env_off[i] = v & 0x80 != 0;
                self.env_up[i] = v & 0x40 != 0;
                self.env_timer[i] = 0;
                self.env_speed[i] = v & 0x3F;
                if self.env_off[i] { self.env_gain[i] = v & 0x3F; }
            }
            0x4082 => self.wfreq = (self.wfreq & 0xF00) | v as u32,
            0x4083 => {
                self.wfreq = (self.wfreq & 0xFF) | (v as u32 & 15) << 8;
                self.wav_halt = v & 0x80 != 0;
                self.env_halt = v & 0x40 != 0;
                if self.wav_halt { self.wphase = 0; }
                if self.env_halt { self.env_timer = [0; 2]; }
            }
            0x4085 => self.mod_pos = v & 0x7F,
            0x4086 => self.mfreq = (self.mfreq & 0xF00) | v as u32,
            0x4087 => {
                self.mfreq = (self.mfreq & 0xFF) | (v as u32 & 15) << 8;
                self.mod_halt = v & 0x80 != 0;
                if self.mod_halt { self.mphase &= 0x3F0000; }
            }
            0x4088 => if self.mod_halt {
                for _ in 0..2 {
                    self.modt[((self.mphase >> 16) & 63) as usize] = v & 7;
                    self.mphase = (self.mphase + 0x10000) & 0x3FFFFF;
                }
            },
            0x4089 => { self.wav_write = v & 0x80 != 0; self.master_vol = v & 3; }
            0x408A => { self.master_speed = v; self.env_timer = [0; 2]; }
            _ => return,
        }
        self.recalc();
        let now = self.time.max(t);
        self.emit(now, blip);
    }
}
