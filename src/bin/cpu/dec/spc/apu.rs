//! The SPC700 side of the sound module: the CPU (every opcode, with its cycle count), the three timers, the $F0–$FF
//! registers, 64 KB of RAM with the 64-byte boot ROM area at $FFC0, and the link to the DSP.
//!
//! Timing follows Game_Music_Emu's SPC core: the CPU runs ahead in blocks, memory accesses happen at fixed points
//! inside each instruction, and the DSP is caught up (in whole samples) when the CPU reads or writes a DSP register,
//! at the moment that register's per-register offset says the DSP would have looked at it.
use super::dsp::{self, Dsp};

/// Cycles per opcode (branches: taken; a branch not taken is 2 fewer).
const CYCLES: [u8; 256] = {
    const PACKED: [u8; 128] = [
        0x28, 0x47, 0x34, 0x36, 0x26, 0x54, 0x54, 0x68, 0x48, 0x47, 0x45, 0x56, 0x55, 0x65, 0x22, 0x46, //
        0x28, 0x47, 0x34, 0x36, 0x26, 0x54, 0x54, 0x74, 0x48, 0x47, 0x45, 0x56, 0x55, 0x65, 0x22, 0x38, //
        0x28, 0x47, 0x34, 0x36, 0x26, 0x44, 0x54, 0x66, 0x48, 0x47, 0x45, 0x56, 0x55, 0x45, 0x22, 0x43, //
        0x28, 0x47, 0x34, 0x36, 0x26, 0x44, 0x54, 0x75, 0x48, 0x47, 0x45, 0x56, 0x55, 0x55, 0x22, 0x36, //
        0x28, 0x47, 0x34, 0x36, 0x26, 0x54, 0x52, 0x45, 0x48, 0x47, 0x45, 0x56, 0x55, 0x55, 0x22, 0xC5, //
        0x38, 0x47, 0x34, 0x36, 0x26, 0x44, 0x52, 0x44, 0x48, 0x47, 0x45, 0x56, 0x55, 0x55, 0x22, 0x34, //
        0x38, 0x47, 0x45, 0x47, 0x25, 0x64, 0x52, 0x49, 0x48, 0x47, 0x56, 0x67, 0x45, 0x55, 0x22, 0x83, //
        0x28, 0x47, 0x34, 0x36, 0x24, 0x53, 0x43, 0x40, 0x48, 0x47, 0x45, 0x56, 0x34, 0x54, 0x22, 0x60, //
    ];
    let mut t = [0u8; 256];
    let mut i = 0;
    while i < 128 {
        t[i * 2] = PACKED[i] >> 4;
        t[i * 2 + 1] = PACKED[i] & 0x0F;
        i += 1;
    }
    t
};

/// When, relative to a sample's start, the DSP reads each register: a register access first brings the DSP up to
/// the sample that would see it.
#[rustfmt::skip]
const REG_TIMES: [i8; 128] = [
    -1,  0,-11,-10,-15,-11, -2, -2,  4,  3, 14, 14, 26, 26, 14, 22,
     2,  3,  0,  1,-12,  0,  1,  1,  7,  6, 14, 14, 27, 14, 14, 23,
     5,  6,  3,  4, -1,  3,  4,  4, 10,  9, 14, 14, 26, -5, 14, 23,
     8,  9,  6,  7,  2,  6,  7,  7, 13, 12, 14, 14, 27, -4, 14, 24,
    11, 12,  9, 10,  5,  9, 10, 10, 16, 15, 14, 14, -2, -4, 14, 24,
    14, 15, 12, 13,  8, 12, 13, 13, 19, 18, 14, 14, -2,-36, 14, 24,
    17, 18, 15, 16, 11, 15, 16, 16, 22, 21, 14, 14, 28, -3, 14, 25,
    20, 21, 18, 19, 14, 18, 19, 19, 25, 24, 14, 14, 14, 29, 14, 25,
];
/// The offset for registers $80–$FF (the DSP ignores those writes) and for the end-of-block catch-up.
const MAX_REG_TIME: i64 = 29;
const CLOCKS_PER_SAMPLE: i64 = 32;
const ROM_ADDR: usize = 0xFFC0;
/// A write that wasn't preceded by a read of the same address (such writes don't clear a timer's counter).
const NO_READ: i32 = 0x2000;

#[derive(Clone, Copy, Default)]
struct Timer {
    next_time: i64,
    prescaler: i64,
    period: i32,
    divider: i32,
    enabled: bool,
    counter: i32,
}

/// n, or 256 for 0 (and the 8-bit wrap the hardware does for other values)
#[inline(always)]
fn if0_256(n: i32) -> i32 { ((n - 1) as u8) as i32 + 1 }

#[derive(Clone)]
pub struct Apu {
    /// RAM as the CPU and DSP see it (the boot ROM area overlaid when the ROM is on)
    ram: Box<[u8; 0x10000]>,
    /// the RAM under the ROM
    hi_ram: [u8; 64],
    rom: [u8; 64],
    rom_enabled: bool,
    /// $F0–$FF as last written, and as read back
    regs: [u8; 16],
    regs_in: [u8; 16],
    timers: [Timer; 3],
    pc: u16,
    a: u8,
    x: u8,
    y: u8,
    sp: u8,
    psw: u8,
    /// CPU time (clocks at 1.024 MHz), the end of the current block, and the time of the DSP's next sample
    time: i64,
    frame_end: i64,
    dsp_time: i64,
    /// the CPU hit STOP / SLEEP
    error: bool,
    dsp: Dsp,
    /// samples the DSP computed and the output hasn't taken yet
    out: Vec<i16>,
}

impl Apu {
    /// The sound module as an SPC file (at least 0x10180 bytes) leaves it.
    pub fn load(file: &[u8]) -> Apu {
        let mut ram: Box<[u8; 0x10000]> = vec![0u8; 0x10000].into_boxed_slice().try_into().unwrap();
        ram.copy_from_slice(&file[0x100..0x10100]);
        // gme leaves the boot ROM out except its reset vector
        let mut rom = [0u8; 64];
        rom[0x3E] = 0xFF;
        rom[0x3F] = 0xC0;
        let mut regs = [0u8; 16];
        regs.copy_from_slice(&ram[0xF0..0x100]);
        let mut regs_in = regs;
        // these read back as 0
        for r in [0x0, 0x1, 0xA, 0xB, 0xC] { regs_in[r] = 0; }
        let mut a = Apu {
            ram,
            hi_ram: [0; 64],
            rom,
            rom_enabled: false,
            regs,
            regs_in,
            timers: [Timer::default(); 3],
            pc: u16::from_le_bytes([file[0x25], file[0x26]]),
            a: file[0x27],
            x: file[0x28],
            y: file[0x29],
            psw: file[0x2A],
            sp: file[0x2B],
            time: 0,
            frame_end: 0,
            dsp_time: CLOCKS_PER_SAMPLE + 1,
            error: false,
            dsp: Dsp::load(&file[0x10100..0x10180]),
            // the output starts with half the extra buffer of silence (4 frames)
            out: vec![0; 8],
        };
        a.enable_rom(a.regs[1] & 0x80 != 0);
        for i in 0..3 {
            let t = &mut a.timers[i];
            t.next_time = 1;
            t.period = if0_256(a.regs[0xA + i] as i32);
            t.enabled = a.regs[1] >> i & 1 != 0;
            t.counter = (a.regs_in[0xD + i] & 0x0F) as i32;
            // 64 kHz for timer 2, 8 kHz for 0 and 1
            t.prescaler = if i == 2 { 16 } else { 128 };
        }
        a
    }

    /// Fills the echo buffer with 0xFF, as gme does on load (unless echo writes are off).
    pub fn clear_echo(&mut self) {
        if self.dsp.read(dsp::R_FLG) & 0x20 == 0 {
            let start = 0x100 * self.dsp.read(dsp::R_ESA) as usize;
            let end = (start + 0x800 * (self.dsp.read(dsp::R_EDL) as usize & 0x0F)).min(0x10000);
            self.ram[start..end].fill(0xFF);
        }
    }

    fn enable_rom(&mut self, enable: bool) {
        if self.rom_enabled != enable {
            self.rom_enabled = enable;
            if enable { self.hi_ram.copy_from_slice(&self.ram[ROM_ADDR..]); }
            let src = if enable { self.rom } else { self.hi_ram };
            self.ram[ROM_ADDR..].copy_from_slice(&src);
        }
    }

    /// Runs `count` samples (an even number: stereo) of emulation into `out`; true when the CPU stopped (gme's
    /// "emulation error").
    pub fn play(&mut self, out: &mut [i16]) -> bool {
        self.frame_end += out.len() as i64 * (CLOCKS_PER_SAMPLE / 2);
        if self.frame_end > self.time { self.run_cpu(self.frame_end); }
        let now = self.time;
        for i in 0..3 { self.run_timer(i, now); }
        if self.dsp_time < now { self.run_dsp(now, MAX_REG_TIME); }
        let n = out.len().min(self.out.len());
        out[..n].copy_from_slice(&self.out[..n]);
        out[n..].fill(0);
        self.out.drain(..n);
        std::mem::take(&mut self.error)
    }

    // ---- timers ----

    fn run_timer_(&mut self, i: usize, time: i64) {
        let t = &mut self.timers[i];
        let elapsed = (time - t.next_time) / t.prescaler + 1;
        t.next_time += elapsed * t.prescaler;
        if t.enabled {
            let remain = if0_256(t.period - t.divider) as i64;
            let mut divider = t.divider as i64 + elapsed;
            let over = elapsed - remain;
            if over >= 0 {
                let n = over / t.period as i64;
                t.counter = ((t.counter as i64 + 1 + n) & 0x0F) as i32;
                divider = over - n * t.period as i64;
            }
            t.divider = divider as u8 as i32;
        }
    }

    #[inline(always)]
    fn run_timer(&mut self, i: usize, time: i64) {
        if time >= self.timers[i].next_time { self.run_timer_(i, time); }
    }

    // ---- DSP ----

    /// Brings the DSP up to the sample a register access at `time` belongs to.
    #[inline(always)]
    fn run_dsp(&mut self, time: i64, offset: i64) {
        let count = time - offset - self.dsp_time;
        if count >= 0 {
            let clocks = (count & !(CLOCKS_PER_SAMPLE - 1)) + CLOCKS_PER_SAMPLE;
            self.dsp_time += clocks;
            self.dsp.run(&mut self.ram, (clocks / CLOCKS_PER_SAMPLE) as usize, &mut self.out);
        }
    }

    fn dsp_read(&mut self, time: i64) -> i32 {
        let addr = (self.regs[2] & 0x7F) as usize;
        self.run_dsp(time, REG_TIMES[addr] as i64);
        self.dsp.read(addr)
    }

    fn dsp_write(&mut self, data: i32, time: i64) {
        let addr = self.regs[2] as usize;
        self.run_dsp(time, if addr < 0x80 { REG_TIMES[addr] as i64 } else { MAX_REG_TIME });
        if addr < 0x80 { self.dsp.write(addr, data); }
    }

    // ---- memory ----

    fn write_reg(&mut self, reg: usize, data: i32, time: i64) {
        match reg {
            3 => self.dsp_write(data, time),
            0xA..=0xC => {
                let i = reg - 0xA;
                let period = if0_256(data);
                if self.timers[i].period != period {
                    self.run_timer(i, time);
                    self.timers[i].period = period;
                }
            }
            0xD..=0xF => {
                if data < NO_READ / 2 {
                    let i = reg - 0xD;
                    self.run_timer(i, time - 1);
                    self.timers[i].counter = 0;
                }
            }
            8 | 9 => self.regs_in[reg] = data as u8,
            1 => {
                if data & 0x10 != 0 {
                    self.regs_in[4] = 0;
                    self.regs_in[5] = 0;
                }
                if data & 0x20 != 0 {
                    self.regs_in[6] = 0;
                    self.regs_in[7] = 0;
                }
                for i in 0..3 {
                    let enabled = data >> i & 1 != 0;
                    if self.timers[i].enabled != enabled {
                        self.run_timer(i, time);
                        let t = &mut self.timers[i];
                        t.enabled = enabled;
                        if enabled {
                            t.divider = 0;
                            t.counter = 0;
                        }
                    }
                }
                self.enable_rom(data & 0x80 != 0);
            }
            _ => {} // test register, ports
        }
    }

    #[inline(always)]
    fn wr(&mut self, addr: i32, data: i32, time: i64) {
        let addr = addr as u16 as usize;
        self.ram[addr] = data as u8;
        if addr >= 0xF0 {
            if addr < 0x100 {
                let reg = addr - 0xF0;
                self.regs[reg] = data as u8;
                // $F2 and the ports only hold the value
                if reg != 2 && !(4..=7).contains(&reg) { self.write_reg(reg, data, time); }
            } else if addr >= ROM_ADDR {
                let i = addr - ROM_ADDR;
                self.hi_ram[i] = data as u8;
                if self.rom_enabled { self.ram[addr] = self.rom[i]; }
            }
        }
    }

    fn read_reg(&mut self, addr: usize, time: i64) -> i32 {
        match addr {
            0xFD..=0xFF => {
                let i = addr - 0xFD;
                if time >= self.timers[i].next_time { self.run_timer_(i, time); }
                std::mem::take(&mut self.timers[i].counter)
            }
            0xF2 => self.regs[2] as i32,
            0xF3 => self.dsp_read(time),
            _ => self.regs_in[addr - 0xF0] as i32,
        }
    }

    #[inline(always)]
    fn rd(&mut self, addr: i32, time: i64) -> i32 {
        let addr = addr as u16 as usize;
        if addr.wrapping_sub(0xF0) < 0x10 { self.read_reg(addr, time) } else { self.ram[addr] as i32 }
    }

    /// A 16-bit word straight from RAM (no register side effects).
    #[inline(always)]
    fn read16(&self, addr: i32) -> i32 {
        self.ram[addr as u16 as usize] as i32 | (self.ram[(addr + 1) as u16 as usize] as i32) << 8
    }

    // ---- CPU ----

    /// Runs instructions until the next one would end after `end`.
    fn run_cpu(&mut self, end: i64) {
        let mut t = self.time;
        let mut pc = self.pc;
        let (mut a, mut x, mut y, mut sp) = (self.a, self.x, self.y, self.sp);
        // the flags as gme keeps them: carry in bit 8 of c, N / Z from nz, the direct page in dp
        let p = self.psw as i32;
        let mut psw = p;
        let mut c = p << 8;
        let mut dp = p << 3 & 0x100;
        let mut nz = (p << 4 & 0x800) | (!p & 2);

        macro_rules! inc_pc { () => { pc = pc.wrapping_add(1) } }
        macro_rules! push { ($v:expr) => {{ self.ram[0x100 + sp as usize] = $v as u8; sp = sp.wrapping_sub(1); }} }
        macro_rules! pop { () => {{ sp = sp.wrapping_add(1); self.ram[0x100 + sp as usize] as i32 }} }
        macro_rules! push16 { ($v:expr) => {{ let v = $v as i32; push!(v >> 8 & 0xFF); push!(v & 0xFF); }} }
        macro_rules! get_psw { () => {{
            let mut o = psw & !(0x80 | 0x20 | 0x02 | 0x01);
            o |= c >> 8 & 1;
            o |= dp >> 3 & 0x20;
            o |= ((nz >> 4) | nz) & 0x80;
            if nz as u8 == 0 { o |= 2; }
            o
        }} }
        macro_rules! set_psw { ($v:expr) => {{
            let v: i32 = $v;
            psw = v;
            c = v << 8;
            dp = v << 3 & 0x100;
            nz = (v << 4 & 0x800) | (!v & 2);
        }} }

        loop {
            let op = self.ram[pc as usize];
            let cyc = CYCLES[op as usize] as i64;
            if t + cyc > end { break; }
            t += cyc;
            inc_pc!();
            let mut data = self.ram[pc as usize] as i32;

            macro_rules! branch { ($cond:expr) => {{
                inc_pc!();
                if $cond { pc = pc.wrapping_add(data as i8 as u16); } else { t -= 2; }
            }} }
            macro_rules! cbranch { ($cond:expr) => {{
                inc_pc!();
                if $cond { pc = pc.wrapping_add(self.ram[pc as usize] as i8 as u16); } else { t -= 2; }
                inc_pc!();
            }} }
            // the operand address of the common addressing modes, by the opcode's low 5 bits
            macro_rules! ea { ($mode:expr) => {
                match $mode {
                    0x04 => data + dp,
                    0x05 => { inc_pc!(); data + 0x100 * self.ram[pc as usize] as i32 }
                    0x06 => { pc = pc.wrapping_sub(1); x as i32 + dp }
                    0x07 => self.read16(((data + x as i32) & 0xFF) + dp),
                    0x14 => ((data + x as i32) & 0xFF) + dp,
                    0x15 => { inc_pc!(); data + x as i32 + 0x100 * self.ram[pc as usize] as i32 }
                    0x16 => { inc_pc!(); data + y as i32 + 0x100 * self.ram[pc as usize] as i32 }
                    _ => self.read16(data + dp) + y as i32, // 0x17
                }
            } }

            match op {
                // ---- branches and jumps ----
                0xF0 => branch!(nz as u8 == 0),
                0xD0 => branch!(nz as u8 != 0),
                0x30 => branch!(nz & 0x880 != 0),
                0x10 => branch!(nz & 0x880 == 0),
                0xB0 => branch!(c & 0x100 != 0),
                0x90 => branch!(c & 0x100 == 0),
                0x70 => branch!(psw & 0x40 != 0),
                0x50 => branch!(psw & 0x40 == 0),
                0x2F => {
                    pc = pc.wrapping_add(data as i8 as u16);
                    inc_pc!();
                }
                0x03 | 0x23 | 0x43 | 0x63 | 0x83 | 0xA3 | 0xC3 | 0xE3 => {
                    let v = self.rd(dp + data, t - 4);
                    cbranch!(v >> (op >> 5) & 1 != 0)
                }
                0x13 | 0x33 | 0x53 | 0x73 | 0x93 | 0xB3 | 0xD3 | 0xF3 => {
                    let v = self.rd(dp + data, t - 4);
                    cbranch!(v >> (op >> 5) & 1 == 0)
                }
                0xDE | 0x2E => {
                    if op == 0xDE { data = (data + x as i32) & 0xFF; }
                    let v = self.rd(dp + data, t - 4);
                    cbranch!(v != a as i32)
                }
                0x6E => {
                    let v = self.rd(dp + data, t - 4) - 1;
                    self.wr(dp + (data & 0xFF), v + NO_READ, t - 3);
                    cbranch!(v != 0)
                }
                0xFE => {
                    y = y.wrapping_sub(1);
                    branch!(y != 0)
                }
                0x1F | 0x5F => {
                    if op == 0x1F { pc = (self.read16(pc as i32) + x as i32) as u16; }
                    pc = self.read16(pc as i32) as u16;
                }
                0x3F => {
                    let old = pc.wrapping_add(2);
                    pc = self.read16(pc as i32) as u16;
                    push16!(old);
                }
                0x4F => {
                    let ret = pc.wrapping_add(1);
                    pc = 0xFF00 | data as u16;
                    push16!(ret);
                }
                0x01 | 0x11 | 0x21 | 0x31 | 0x41 | 0x51 | 0x61 | 0x71 | 0x81 | 0x91 | 0xA1 | 0xB1 | 0xC1 | 0xD1 | 0xE1 | 0xF1 => {
                    let ret = pc;
                    pc = self.read16(0xFFDE - (op as i32 >> 3)) as u16;
                    push16!(ret);
                }
                0x0F => {
                    let ret = pc;
                    pc = self.read16(0xFFDE) as u16;
                    push16!(ret);
                    let p = get_psw!();
                    psw = (psw | 0x10) & !0x04;
                    push!(p);
                }
                0x6F => {
                    let l = pop!();
                    let h = pop!();
                    pc = (l | h << 8) as u16;
                }
                0x7F => {
                    let p = pop!();
                    let l = pop!();
                    let h = pop!();
                    pc = (l | h << 8) as u16;
                    set_psw!(p);
                }

                // ---- moves ----
                0xE4 => {
                    inc_pc!();
                    let v = self.rd(dp + data, t);
                    a = v as u8;
                    nz = v;
                }
                0xE5 | 0xF5 | 0xF6 | 0xE6 | 0xF7 | 0xE7 | 0xF4 => {
                    let ad = ea!(op & 0x1F);
                    let v = self.rd(ad, t);
                    a = v as u8;
                    nz = v;
                    inc_pc!();
                }
                0xBF => {
                    let ad = x as i32 + dp;
                    x = x.wrapping_add(1);
                    let v = self.rd(ad, t - 1);
                    a = v as u8;
                    nz = v;
                }
                0xE8 => {
                    a = data as u8;
                    nz = data;
                    inc_pc!();
                }
                0xF9 | 0xF8 => {
                    if op == 0xF9 { data = (data + y as i32) & 0xFF; }
                    let v = self.rd(dp + data, t);
                    x = v as u8;
                    nz = v;
                    inc_pc!();
                }
                0xE9 | 0xCD => {
                    if op == 0xE9 {
                        let ad = self.read16(pc as i32);
                        inc_pc!();
                        data = self.rd(ad, t);
                    }
                    x = data as u8;
                    nz = data;
                    inc_pc!();
                }
                0xFB | 0xEB => {
                    if op == 0xFB { data = (data + x as i32) & 0xFF; }
                    inc_pc!();
                    let v = self.rd(dp + data, t);
                    y = v as u8;
                    nz = v;
                }
                0xEC => {
                    let ad = self.read16(pc as i32);
                    pc = pc.wrapping_add(2);
                    let v = self.rd(ad, t);
                    y = v as u8;
                    nz = v;
                }
                0x8D => {
                    y = data as u8;
                    nz = data;
                    inc_pc!();
                }
                0xFA | 0x8F => {
                    if op == 0xFA { data = self.rd(dp + data, t - 2) + NO_READ; }
                    let dst = self.ram[pc.wrapping_add(1) as usize] as i32;
                    pc = pc.wrapping_add(2);
                    self.wr(dp + dst, data, t);
                }
                0xC4 => {
                    inc_pc!();
                    self.wr(dp + data, a as i32, t);
                }
                0xC5 | 0xD5 | 0xD6 | 0xC6 | 0xD7 | 0xC7 | 0xD4 => {
                    let ad = ea!(op & 0x1F);
                    self.wr(ad, a as i32, t);
                    inc_pc!();
                }
                0xCC | 0xC9 => {
                    let v = if op == 0xCC { y } else { x };
                    let ad = self.read16(pc as i32);
                    self.wr(ad, v as i32, t);
                    pc = pc.wrapping_add(2);
                }
                0xD9 | 0xD8 => {
                    if op == 0xD9 { data = (data + y as i32) & 0xFF; }
                    self.wr(data + dp, x as i32, t);
                    inc_pc!();
                }
                0xDB | 0xCB => {
                    if op == 0xDB { data = (data + x as i32) & 0xFF; }
                    self.wr(data + dp, y as i32, t);
                    inc_pc!();
                }
                0x7D => { a = x; nz = x as i32; }
                0xDD => { a = y; nz = y as i32; }
                0x5D => { x = a; nz = a as i32; }
                0xFD => { y = a; nz = a as i32; }
                0x9D => { x = sp; nz = sp as i32; }
                0xBD => sp = x,
                0xAF => {
                    self.wr(dp + x as i32, a as i32 + NO_READ, t);
                    x = x.wrapping_add(1);
                }

                // ---- AND / OR / EOR ----
                0x08 | 0x04 | 0x05 | 0x06 | 0x07 | 0x14 | 0x15 | 0x16 | 0x17 | //
                0x28 | 0x24 | 0x25 | 0x26 | 0x27 | 0x34 | 0x35 | 0x36 | 0x37 | //
                0x48 | 0x44 | 0x45 | 0x46 | 0x47 | 0x54 | 0x55 | 0x56 | 0x57 => {
                    if op & 0x1F != 0x08 {
                        let ad = ea!(op & 0x1F);
                        data = self.rd(ad, t);
                    }
                    a = logic(op, a as i32, data) as u8;
                    nz = a as i32;
                    inc_pc!();
                }
                0x19 | 0x39 | 0x59 | 0x09 | 0x29 | 0x49 | 0x18 | 0x38 | 0x58 => {
                    let ad;
                    if op & 0x1F == 0x19 {
                        data = self.rd(dp + y as i32, t - 2);
                        ad = x as i32 + dp;
                    } else {
                        if op & 0x1F == 0x09 { data = self.rd(dp + data, t - 3); }
                        let at = pc.wrapping_add(1);
                        pc = pc.wrapping_add(2);
                        ad = self.ram[at as usize] as i32 + dp;
                    }
                    let v = self.rd(ad, t - 1);
                    nz = logic(op, data, v);
                    self.wr(ad, nz, t);
                }

                // ---- compares ----
                0x68 | 0x64 | 0x65 | 0x66 | 0x67 | 0x74 | 0x75 | 0x76 | 0x77 => {
                    if op != 0x68 {
                        let ad = ea!(op & 0x1F);
                        data = self.rd(ad, t);
                    }
                    nz = a as i32 - data;
                    c = !nz;
                    nz &= 0xFF;
                    inc_pc!();
                }
                0x79 => {
                    data = self.rd(dp + y as i32, t - 2);
                    nz = self.rd(dp + x as i32, t - 1) - data;
                    c = !nz;
                    nz &= 0xFF;
                }
                0x69 | 0x78 => {
                    if op == 0x69 { data = self.rd(dp + data, t - 3); }
                    inc_pc!();
                    let ad = dp + self.ram[pc as usize] as i32;
                    nz = self.rd(ad, t - 1) - data;
                    c = !nz;
                    nz &= 0xFF;
                    inc_pc!();
                }
                0x3E | 0x1E | 0xC8 | 0x7E | 0x5E | 0xAD => {
                    if op & 0x0F == 0x0E {
                        let ad = if op & 0x20 != 0 {
                            data + dp
                        } else {
                            let v = self.read16(pc as i32);
                            inc_pc!();
                            v
                        };
                        data = self.rd(ad, t);
                    }
                    let r = if op == 0x3E || op == 0x1E || op == 0xC8 { x } else { y };
                    nz = r as i32 - data;
                    c = !nz;
                    nz &= 0xFF;
                    inc_pc!();
                }

                // ---- ADC / SBC ----
                0x88 | 0x84 | 0x85 | 0x86 | 0x87 | 0x94 | 0x95 | 0x96 | 0x97 | 0x89 | 0x98 | 0x99 | //
                0xA8 | 0xA4 | 0xA5 | 0xA6 | 0xA7 | 0xB4 | 0xB5 | 0xB6 | 0xB7 | 0xA9 | 0xB8 | 0xB9 => {
                    let ad: i32;
                    match op & 0x1F {
                        0x19 => {
                            pc = pc.wrapping_sub(1);
                            data = self.rd(dp + y as i32, t - 2);
                            ad = x as i32 + dp;
                            nz = self.rd(ad, t - 1);
                        }
                        0x09 | 0x18 => {
                            if op & 0x1F == 0x09 { data = self.rd(dp + data, t - 3); }
                            inc_pc!();
                            ad = self.ram[pc as usize] as i32 + dp;
                            nz = self.rd(ad, t - 1);
                        }
                        0x08 => {
                            ad = -1;
                            nz = a as i32;
                        }
                        mode => {
                            let m = ea!(mode);
                            data = self.rd(m, t);
                            ad = -1;
                            nz = a as i32;
                        }
                    }
                    if op >= 0xA0 { data ^= 0xFF; }
                    let mut flags = data ^ nz;
                    nz += data + (c >> 8 & 1);
                    flags ^= nz;
                    psw = (psw & !(0x40 | 0x08)) | (flags >> 1 & 0x08) | ((flags + 0x80) >> 2 & 0x40);
                    c = nz;
                    if ad < 0 { a = nz as u8; } else { self.wr(ad, nz, t); }
                    inc_pc!();
                }

                // ---- INC / DEC ----
                0xBC => { nz = a as i32 + 1; a = nz as u8; }
                0x3D => { nz = x as i32 + 1; x = nz as u8; }
                0xFC => { nz = y as i32 + 1; y = nz as u8; }
                0x9C => { nz = a as i32 - 1; a = nz as u8; }
                0x1D => { nz = x as i32 - 1; x = nz as u8; }
                0xDC => { nz = y as i32 - 1; y = nz as u8; }
                0x9B | 0xBB | 0x8B | 0xAB | 0x8C | 0xAC => {
                    let ad = match op {
                        0x9B | 0xBB => ((data + x as i32) & 0xFF) + dp,
                        0x8B | 0xAB => data + dp,
                        _ => {
                            let v = self.read16(pc as i32);
                            inc_pc!();
                            v
                        }
                    };
                    nz = (op as i32 >> 4 & 2) - 1 + self.rd(ad, t - 1);
                    self.wr(ad, nz, t);
                    inc_pc!();
                }

                // ---- shifts and rotates ----
                0x5C | 0x7C => {
                    if op == 0x5C { c = 0; }
                    nz = (c >> 1 & 0x80) | (a as i32 >> 1);
                    c = (a as i32) << 8;
                    a = nz as u8;
                }
                0x1C | 0x3C => {
                    if op == 0x1C { c = 0; }
                    let cin = c >> 8 & 1;
                    c = (a as i32) << 1;
                    nz = c | cin;
                    a = nz as u8;
                }
                0x0B | 0x1B | 0x2B | 0x3B | 0x0C | 0x2C => {
                    if op & 0x20 == 0 { c = 0; }
                    let ad = match op {
                        0x0B | 0x2B => data + dp,
                        0x1B | 0x3B => ((data + x as i32) & 0xFF) + dp,
                        _ => {
                            let v = self.read16(pc as i32);
                            inc_pc!();
                            v
                        }
                    };
                    nz = c >> 8 & 1;
                    c = self.rd(ad, t - 1) << 1;
                    nz |= c;
                    self.wr(ad, nz, t);
                    inc_pc!();
                }
                0x4B | 0x5B | 0x6B | 0x7B | 0x4C | 0x6C => {
                    if op & 0x20 == 0 { c = 0; }
                    let ad = match op {
                        0x4B | 0x6B => data + dp,
                        0x5B | 0x7B => ((data + x as i32) & 0xFF) + dp,
                        _ => {
                            let v = self.read16(pc as i32);
                            inc_pc!();
                            v
                        }
                    };
                    let v = self.rd(ad, t - 1);
                    nz = (c >> 1 & 0x80) | (v >> 1);
                    c = v << 8;
                    self.wr(ad, nz, t);
                    inc_pc!();
                }
                0x9F => {
                    a = a.rotate_left(4);
                    nz = a as i32;
                }

                // ---- 16-bit ----
                0xBA => {
                    let lo = self.rd(dp + data, t - 2);
                    a = lo as u8;
                    nz = (lo & 0x7F) | (lo >> 1);
                    let hi = self.rd(dp + ((data + 1) & 0xFF), t);
                    y = hi as u8;
                    nz |= hi;
                    inc_pc!();
                }
                0xDA => {
                    self.wr(dp + data, a as i32, t - 1);
                    self.wr(dp + ((data + 1) & 0xFF), y as i32 + NO_READ, t);
                    inc_pc!();
                }
                0x3A | 0x1A => {
                    let ad = data + dp;
                    let mut v = self.rd(ad, t - 3) + (op as i32 >> 4 & 2) - 1;
                    nz = ((v >> 1) | v) & 0x7F;
                    self.wr(ad, v, t - 2);
                    let ad = ((ad + 1) & 0xFF) + dp;
                    v = ((v >> 8) + self.rd(ad, t - 1)) as u8 as i32;
                    nz |= v;
                    self.wr(ad, v, t);
                    inc_pc!();
                }
                0x7A | 0x9A => {
                    let mut lo = self.rd(dp + data, t - 2);
                    let mut hi = self.rd(dp + ((data + 1) & 0xFF), t);
                    if op == 0x9A {
                        lo = (lo ^ 0xFF) + 1;
                        hi ^= 0xFF;
                    }
                    lo += a as i32;
                    let mut result = y as i32 + hi + (lo >> 8);
                    let flags = hi ^ y as i32 ^ result;
                    psw = (psw & !(0x40 | 0x08)) | (flags >> 1 & 0x08) | ((flags + 0x80) >> 2 & 0x40);
                    c = result;
                    a = lo as u8;
                    result &= 0xFF;
                    y = result as u8;
                    nz = (((lo >> 1) | lo) & 0x7F) | result;
                    inc_pc!();
                }
                0x5A => {
                    let mut v = a as i32 - self.rd(dp + data, t - 1);
                    nz = ((v >> 1) | v) & 0x7F;
                    v = y as i32 + (v >> 8);
                    v -= self.rd(dp + ((data + 1) & 0xFF), t);
                    nz |= v;
                    c = !v;
                    nz &= 0xFF;
                    inc_pc!();
                }
                0xCF => {
                    let v = y as i32 * a as i32;
                    a = v as u8;
                    nz = ((v >> 1) | v) & 0x7F;
                    y = (v >> 8) as u8;
                    nz |= y as i32;
                }
                0x9E => {
                    let ya = (y as u32) << 8 | a as u32;
                    let xx = x as u32;
                    psw &= !(0x08 | 0x40);
                    if y >= x { psw |= 0x40; }
                    if y & 15 >= x & 15 { psw |= 0x08; }
                    if (y as u32) < xx * 2 {
                        a = (ya / xx) as u8;
                        y = ya.wrapping_sub(a as u32 * xx) as u8;
                    } else {
                        a = (255 - (ya - xx * 0x200) / (256 - xx)) as u8;
                        y = (xx + (ya - xx * 0x200) % (256 - xx)) as u8;
                    }
                    nz = a as i32;
                }
                0xDF => {
                    if a > 0x99 || c & 0x100 != 0 {
                        a = a.wrapping_add(0x60);
                        c = 0x100;
                    }
                    if a & 0x0F > 9 || psw & 0x08 != 0 { a = a.wrapping_add(6); }
                    nz = a as i32;
                }
                0xBE => {
                    if a > 0x99 || c & 0x100 == 0 {
                        a = a.wrapping_sub(0x60);
                        c = 0;
                    }
                    if a & 0x0F > 9 || psw & 0x08 == 0 { a = a.wrapping_sub(6); }
                    nz = a as i32;
                }

                // ---- stack ----
                0x8E => {
                    let p = pop!();
                    set_psw!(p);
                }
                0x0D => {
                    let p = get_psw!();
                    push!(p);
                }
                0x2D => push!(a),
                0x4D => push!(x),
                0x6D => push!(y),
                0xAE => a = pop!() as u8,
                0xCE => x = pop!() as u8,
                0xEE => y = pop!() as u8,

                // ---- bits ----
                0x02 | 0x22 | 0x42 | 0x62 | 0x82 | 0xA2 | 0xC2 | 0xE2 | 0x12 | 0x32 | 0x52 | 0x72 | 0x92 | 0xB2 | 0xD2 | 0xF2 => {
                    let mut bit = 1 << (op >> 5);
                    let mask = !bit;
                    if op & 0x10 != 0 { bit = 0; }
                    let ad = data + dp;
                    let v = (self.rd(ad, t - 1) & mask) | bit;
                    self.wr(ad, v, t);
                    inc_pc!();
                }
                0x0E | 0x4E => {
                    let ad = self.read16(pc as i32);
                    pc = pc.wrapping_add(2);
                    let mut v = self.rd(ad, t - 2);
                    nz = (a as i32 - v) as u8 as i32;
                    v &= !(a as i32);
                    if op == 0x0E { v |= a as i32; }
                    self.wr(ad, v, t);
                }
                0x4A | 0x6A | 0x0A | 0x2A | 0x8A | 0xAA => {
                    let ad = self.read16(pc as i32);
                    let rel = if matches!(op, 0x0A | 0x2A | 0x8A) { -1 } else { 0 };
                    let bit = (self.rd(ad & 0x1FFF, t + rel) >> (ad >> 13)) << 8 & 0x100;
                    match op {
                        0x4A => c &= bit,
                        0x6A => c &= !bit,
                        0x0A => c |= bit,
                        0x2A => c |= !bit,
                        0x8A => c ^= bit,
                        _ => c = bit,
                    }
                    pc = pc.wrapping_add(2);
                }
                0xEA => {
                    let ad = self.read16(pc as i32);
                    pc = pc.wrapping_add(2);
                    let v = self.rd(ad & 0x1FFF, t - 1) ^ (1 << (ad >> 13));
                    self.wr(ad & 0x1FFF, v, t);
                }
                0xCA => {
                    let ad = self.read16(pc as i32);
                    pc = pc.wrapping_add(2);
                    let bit = ad >> 13;
                    let v = (self.rd(ad & 0x1FFF, t - 2) & !(1 << bit)) | ((c >> 8 & 1) << bit);
                    self.wr(ad & 0x1FFF, v + NO_READ, t);
                }

                // ---- flags ----
                0x60 => c = 0,
                0x80 => c = !0,
                0xED => c ^= 0x100,
                0xE0 => psw &= !(0x40 | 0x08),
                0x20 => dp = 0,
                0x40 => dp = 0x100,
                0xA0 => psw |= 0x04,
                0xC0 => psw &= !0x04,
                0x00 => {}

                // ---- STOP / SLEEP: the CPU halts for good ----
                0xFF | 0xEF => {
                    // (STOP at $FFFF: the program counter wrapped around; carry on from $0000)
                    if op == 0xFF && pc == 0 { continue; }
                    pc = pc.wrapping_sub(1);
                    t = end;
                    self.error = true;
                    break;
                }
            }
        }

        self.time = t;
        self.pc = pc;
        self.a = a;
        self.x = x;
        self.y = y;
        self.sp = sp;
        self.psw = get_psw!() as u8;
    }

    #[cfg(test)]
    pub fn ram(&self) -> &[u8; 0x10000] { &self.ram }
}

/// AND / OR / EOR by the opcode's top bits.
#[inline(always)]
fn logic(op: u8, l: i32, r: i32) -> i32 {
    match op & 0xE0 {
        0x20 => l & r,
        0x00 => l | r,
        _ => l ^ r,
    }
}
