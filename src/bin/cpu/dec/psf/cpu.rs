//! The PlayStation's CPU, an R3000A (MIPS I: load and branch delay slots, COP0 exceptions and interrupts; the GTE,
//! COP2, isn't there and its instructions do nothing), and the hardware around it a sound driver touches: 2 MB of RAM,
//! the 1 KB scratchpad, the interrupt controller, the three root counters, VBlank, DMA (the SPU's channel and the
//! ordering-table clear; the others just complete) and the SPU (spu.rs). There's no BIOS ROM: the BIOS entry points
//! in low RAM hold trap words (a reserved opcode) that bios.rs answers in Rust.
//!
//! Timing: the CPU clock is 33.8688 MHz, 768 cycles per 44.1 kHz sample. Every instruction counts CPI cycles (an
//! average: the real cost depends on caches and bus waits nobody can know from a rip). Drivers pace themselves by
//! interrupts (VBlank or a root counter), and those arrive at their exact cycle. A short loop that can't change anything
//! until the next interrupt (taken twice with the same registers, nothing stored, no timer read) skips ahead to the
//! next event: drivers spend most of their time in such a loop, and the skip is what makes decoding fast.
use super::bios::Bios;
use super::spu::Spu;

pub const CLOCK: u64 = 33_868_800;
/// CPU cycles per output sample (44.1 kHz).
pub const SAMPLE_CYCLES: u64 = 768;
/// Cycles per instruction.
const CPI: u64 = 2;
pub const RAM_SIZE: usize = 0x20_0000;
/// The trap word: primary opcode 3Fh (reserved on the R3000A); the low 26 bits say what bios.rs is to do.
pub const TRAP: u32 = 0x3F << 26;
/// Counter 0's dot clock as a divider of the CPU clock (it depends on the GPU's video mode; roughly 320 pixels wide).
const DOT_DIV: u64 = 5;

/// A root counter (mode bits as the hardware has them). `last` is the cycle the count was brought up to.
#[derive(Clone, Default)]
struct Timer {
    count: u32,
    mode: u32,
    target: u32,
    last: u64,
    /// a one-shot counter (mode bit 6 clear) already raised its interrupt
    fired: bool,
}

#[derive(Clone, Copy, Default)]
struct Dma {
    madr: u32,
    bcr: u32,
    chcr: u32,
}

#[derive(Clone)]
pub struct Psx {
    pub r: [u32; 32],
    pub hi: u32,
    pub lo: u32,
    /// the next instruction, the one after it, and whether the next one sits in a branch delay slot
    pub pc: u32,
    pub npc: u32,
    pub delay: bool,
    /// the instruction executing (for exceptions)
    pub cur: u32,
    cur_delay: bool,
    /// the load in flight (register, value; register 0 = none), written after the next instruction, and the one the
    /// current instruction starts
    pub ld: (usize, u32),
    next_ld: (usize, u32),
    // COP0
    pub sr: u32,
    pub cause: u32,
    pub epc: u32,
    badv: u32,
    /// fixed size, so the masked indexing needs no bounds checks
    pub ram: Box<[u8; RAM_SIZE]>,
    scratch: Vec<u8>,
    pub cycles: u64,
    /// where the instruction loop stops to look at events; 0 makes it stop after the current instruction
    pub stop: u64,
    pub i_stat: u32,
    pub i_mask: u32,
    timers: [Timer; 3],
    dma: [Dma; 7],
    dpcr: u32,
    dicr: u32,
    pub spu: Spu,
    pub bios: Bios,
    next_vblank: u64,
    /// cycles per video frame and per scanline
    frame: u64,
    line: u64,
    // the idle-loop detector: something was stored (or a timer read) since the last backward branch, and the branch
    // and registers seen there
    pub wrote: bool,
    loop_pc: u32,
    loop_regs: [u32; 32],
    loop_ld: (usize, u32),
    /// backward branches to let pass unchecked: a loop whose registers changed between two turns (a counter) isn't
    /// waiting, and checking it every turn would cost more than the loop
    loop_skip: u32,
}

impl Psx {
    /// A machine with empty RAM, the video running at `refresh` Hz (50 or 60).
    pub fn new(refresh: u32) -> Psx {
        let frame = CLOCK / refresh.clamp(1, 1000) as u64;
        Psx {
            r: [0; 32],
            hi: 0,
            lo: 0,
            pc: 0xBFC0_0000,
            npc: 0xBFC0_0004,
            delay: false,
            cur: 0,
            cur_delay: false,
            ld: (0, 0),
            next_ld: (0, 0),
            sr: 0,
            cause: 0,
            epc: 0,
            badv: 0,
            ram: vec![0u8; RAM_SIZE].into_boxed_slice().try_into().unwrap_or_else(|_| unreachable!()),
            scratch: vec![0; 0x400],
            cycles: 0,
            stop: 0,
            i_stat: 0,
            i_mask: 0,
            timers: Default::default(),
            dma: [Dma::default(); 7],
            dpcr: 0x0765_4321,
            dicr: 0,
            spu: Spu::new(),
            bios: Bios::new(),
            next_vblank: frame,
            frame,
            // 263 lines a frame at 60 Hz, 314 at 50
            line: if refresh <= 55 { frame / 314 } else { frame / 263 },
            wrote: true,
            loop_pc: u32::MAX,
            loop_regs: [0; 32],
            loop_ld: (0, 0),
            loop_skip: 0,
        }
    }

    /// Runs the CPU (and the counters, VBlank, interrupts) up to cycle `until`.
    pub fn run(&mut self, until: u64) {
        while self.cycles < until {
            self.events();
            self.stop = self.next_event().min(until);
            while self.cycles < self.stop { self.step(); }
        }
    }

    /// VBlank and counter interrupts due by now, then an interrupt exception if one is pending and enabled.
    fn events(&mut self) {
        while self.cycles >= self.next_vblank {
            self.i_stat |= 1;
            self.next_vblank += self.frame;
        }
        for n in 0..3 { self.sync(n); }
        if self.i_stat & self.i_mask != 0 { self.cause |= 0x400 } else { self.cause &= !0x400 }
        if self.sr & 1 != 0 && self.cause & self.sr & 0x700 != 0 {
            self.cur = self.pc;
            self.cur_delay = self.delay;
            self.exception(0);
        }
    }

    fn next_event(&self) -> u64 { (0..3).map(|n| self.next_irq(n)).min().unwrap_or(u64::MAX).min(self.next_vblank) }

    // ---------------------------------------------------------------- instructions

    #[inline(always)]
    fn set(&mut self, i: usize, v: u32) {
        self.r[i] = v;
        self.r[0] = 0;
        if self.ld.0 == i { self.ld.0 = 0; }
    }
    /// A load's result: written after the next instruction (one already in flight to the same register is dropped).
    #[inline(always)]
    fn set_load(&mut self, i: usize, v: u32) {
        if i == 0 { return; }
        if self.ld.0 == i { self.ld.0 = 0; }
        self.next_ld = (i, v);
    }
    /// Writes the load in flight now (before Rust code changes registers behind the program's back).
    pub fn flush_load(&mut self) {
        let (r, v) = self.ld;
        if r != 0 { self.r[r] = v; }
        self.ld = (0, 0);
        self.next_ld = (0, 0);
    }

    #[inline(always)]
    pub fn step(&mut self) {
        let pc = self.pc;
        self.cur = pc;
        self.cur_delay = self.delay;
        self.pc = self.npc;
        self.npc = self.npc.wrapping_add(4);
        self.delay = false;
        self.cycles += CPI;
        if pc & 3 != 0 {
            self.badv = pc;
            self.exception(4);
        } else {
            let p = pc & 0x1FFF_FFFF;
            let op = if p < 0x80_0000 { self.ram32(p) } else { self.read32(pc) };
            self.exec(op);
        }
        let (r, v) = self.ld;
        if r != 0 { self.r[r] = v; }
        self.ld = self.next_ld;
        self.next_ld = (0, 0);
    }

    /// A branch: the next instruction is its delay slot, then `to` when taken.
    #[inline(always)]
    fn branch(&mut self, taken: bool, to: u32) {
        self.delay = true;
        if taken {
            self.npc = to;
            if to <= self.cur && self.cur - to <= 64 { self.backward(); }
        }
    }

    /// A short loop's branch back: the same branch twice with nothing stored in between and the same registers means
    /// the loop waits for an interrupt, so time skips to the next event.
    fn backward(&mut self) {
        if self.wrote {
            self.wrote = false;
            self.loop_pc = u32::MAX;
            self.loop_skip = 0;
        } else if self.loop_skip > 0 {
            self.loop_skip -= 1;
        } else if self.loop_pc == self.cur && self.ld == self.loop_ld && self.r == self.loop_regs {
            self.cycles = self.cycles.max(self.stop);
        } else {
            if self.loop_pc == self.cur { self.loop_skip = 64; }
            self.loop_pc = self.cur;
            self.loop_regs = self.r;
            self.loop_ld = self.ld;
        }
    }

    fn exec(&mut self, op: u32) {
        let rs = ((op >> 21) & 31) as usize;
        let rt = ((op >> 16) & 31) as usize;
        let rd = ((op >> 11) & 31) as usize;
        let imm = op as u16 as i16 as i32 as u32;
        let s = self.r[rs];
        let t = self.r[rt];
        match op >> 26 {
            0x00 => {
                let sa = (op >> 6) & 31;
                match op & 0x3F {
                    0x00 => self.set(rd, t << sa),
                    0x02 => self.set(rd, t >> sa),
                    0x03 => self.set(rd, ((t as i32) >> sa) as u32),
                    0x04 => self.set(rd, t << (s & 31)),
                    0x06 => self.set(rd, t >> (s & 31)),
                    0x07 => self.set(rd, ((t as i32) >> (s & 31)) as u32),
                    0x08 => self.branch(true, s),
                    0x09 => {
                        self.set(rd, self.cur.wrapping_add(8));
                        self.branch(true, s);
                    }
                    0x0C => self.exception(8),
                    0x0D => self.exception(9),
                    0x10 => self.set(rd, self.hi),
                    0x11 => self.hi = s,
                    0x12 => self.set(rd, self.lo),
                    0x13 => self.lo = s,
                    0x18 => {
                        let p = (s as i32 as i64) * (t as i32 as i64);
                        self.hi = (p >> 32) as u32;
                        self.lo = p as u32;
                    }
                    0x19 => {
                        let p = s as u64 * t as u64;
                        self.hi = (p >> 32) as u32;
                        self.lo = p as u32;
                    }
                    0x1A => {
                        let (n, d) = (s as i32, t as i32);
                        if d == 0 {
                            self.hi = n as u32;
                            self.lo = if n >= 0 { 0xFFFF_FFFF } else { 1 };
                        } else if n == i32::MIN && d == -1 {
                            self.hi = 0;
                            self.lo = 0x8000_0000;
                        } else {
                            self.hi = (n % d) as u32;
                            self.lo = (n / d) as u32;
                        }
                    }
                    0x1B => {
                        if t == 0 {
                            self.hi = s;
                            self.lo = 0xFFFF_FFFF;
                        } else {
                            self.hi = s % t;
                            self.lo = s / t;
                        }
                    }
                    0x20 => match (s as i32).checked_add(t as i32) {
                        Some(v) => self.set(rd, v as u32),
                        None => self.exception(12),
                    },
                    0x21 => self.set(rd, s.wrapping_add(t)),
                    0x22 => match (s as i32).checked_sub(t as i32) {
                        Some(v) => self.set(rd, v as u32),
                        None => self.exception(12),
                    },
                    0x23 => self.set(rd, s.wrapping_sub(t)),
                    0x24 => self.set(rd, s & t),
                    0x25 => self.set(rd, s | t),
                    0x26 => self.set(rd, s ^ t),
                    0x27 => self.set(rd, !(s | t)),
                    0x2A => self.set(rd, ((s as i32) < (t as i32)) as u32),
                    0x2B => self.set(rd, (s < t) as u32),
                    _ => self.exception(10),
                }
            }
            0x01 => {
                // BLTZ / BGEZ, and with the link (rt 10h / 11h; the R3000A decodes only bits 4 and 0)
                let taken = if rt & 1 != 0 { s as i32 >= 0 } else { (s as i32) < 0 };
                if rt & 0x1E == 0x10 { self.set(31, self.cur.wrapping_add(8)); }
                self.branch(taken, self.pc.wrapping_add(imm << 2));
            }
            0x02 => self.branch(true, (self.pc & 0xF000_0000) | ((op & 0x3FF_FFFF) << 2)),
            0x03 => {
                self.set(31, self.cur.wrapping_add(8));
                self.branch(true, (self.pc & 0xF000_0000) | ((op & 0x3FF_FFFF) << 2));
            }
            0x04 => self.branch(s == t, self.pc.wrapping_add(imm << 2)),
            0x05 => self.branch(s != t, self.pc.wrapping_add(imm << 2)),
            0x06 => self.branch(s as i32 <= 0, self.pc.wrapping_add(imm << 2)),
            0x07 => self.branch(s as i32 > 0, self.pc.wrapping_add(imm << 2)),
            0x08 => match (s as i32).checked_add(imm as i32) {
                Some(v) => self.set(rt, v as u32),
                None => self.exception(12),
            },
            0x09 => self.set(rt, s.wrapping_add(imm)),
            0x0A => self.set(rt, ((s as i32) < (imm as i32)) as u32),
            0x0B => self.set(rt, (s < imm) as u32),
            0x0C => self.set(rt, s & (op & 0xFFFF)),
            0x0D => self.set(rt, s | (op & 0xFFFF)),
            0x0E => self.set(rt, s ^ (op & 0xFFFF)),
            0x0F => self.set(rt, op << 16),
            0x10 => match rs {
                0x00 => {
                    let v = match rd {
                        8 => self.badv,
                        12 => self.sr,
                        13 => self.cause,
                        14 => self.epc,
                        15 => 2, // PRId
                        _ => 0,
                    };
                    self.set_load(rt, v);
                }
                0x04 => match rd {
                    12 => {
                        self.sr = t;
                        self.stop = 0;
                    }
                    13 => {
                        self.cause = (self.cause & !0x300) | (t & 0x300);
                        self.stop = 0;
                    }
                    _ => {}
                },
                0x10 if op & 0x3F == 0x10 => {
                    // RFE
                    self.sr = (self.sr & !0xF) | ((self.sr >> 2) & 0xF);
                    self.stop = 0;
                }
                _ => {}
            },
            0x11 | 0x13 => {
                self.cause = (self.cause & !0x3000_0000) | (((op >> 26) & 3) << 28);
                self.exception(11);
            }
            0x12 => {
                // the GTE: absent (MFC2 / CFC2 read 0)
                if rs == 0 || rs == 2 { self.set_load(rt, 0); }
            }
            0x20 => {
                let a = s.wrapping_add(imm);
                let v = self.read8(a) as i8 as i32 as u32;
                self.set_load(rt, v);
            }
            0x21 => {
                let a = s.wrapping_add(imm);
                if a & 1 != 0 { return self.addr_error(a, 4); }
                let v = self.read16(a) as i16 as i32 as u32;
                self.set_load(rt, v);
            }
            0x22 | 0x26 => {
                // LWL / LWR merge with the register as it will be, the load in flight included
                let a = s.wrapping_add(imm);
                let old = if self.ld.0 == rt { self.ld.1 } else { t };
                let w = self.read32(a & !3);
                let v = if op >> 26 == 0x22 {
                    match a & 3 {
                        0 => (old & 0x00FF_FFFF) | (w << 24),
                        1 => (old & 0x0000_FFFF) | (w << 16),
                        2 => (old & 0x0000_00FF) | (w << 8),
                        _ => w,
                    }
                } else {
                    match a & 3 {
                        0 => w,
                        1 => (old & 0xFF00_0000) | (w >> 8),
                        2 => (old & 0xFFFF_0000) | (w >> 16),
                        _ => (old & 0xFFFF_FF00) | (w >> 24),
                    }
                };
                self.set_load(rt, v);
            }
            0x23 => {
                let a = s.wrapping_add(imm);
                if a & 3 != 0 { return self.addr_error(a, 4); }
                let v = self.read32(a);
                self.set_load(rt, v);
            }
            0x24 => {
                let a = s.wrapping_add(imm);
                let v = self.read8(a) as u32;
                self.set_load(rt, v);
            }
            0x25 => {
                let a = s.wrapping_add(imm);
                if a & 1 != 0 { return self.addr_error(a, 4); }
                let v = self.read16(a) as u32;
                self.set_load(rt, v);
            }
            0x28 => self.write8(s.wrapping_add(imm), t),
            0x29 => {
                let a = s.wrapping_add(imm);
                if a & 1 != 0 { return self.addr_error(a, 5); }
                self.write16(a, t);
            }
            0x2A | 0x2E => {
                let a = s.wrapping_add(imm);
                let w = self.read32(a & !3);
                let v = if op >> 26 == 0x2A {
                    match a & 3 {
                        0 => (w & 0xFFFF_FF00) | (t >> 24),
                        1 => (w & 0xFFFF_0000) | (t >> 16),
                        2 => (w & 0xFF00_0000) | (t >> 8),
                        _ => t,
                    }
                } else {
                    match a & 3 {
                        0 => t,
                        1 => (w & 0x0000_00FF) | (t << 8),
                        2 => (w & 0x0000_FFFF) | (t << 16),
                        _ => (w & 0x00FF_FFFF) | (t << 24),
                    }
                };
                self.write32(a & !3, v);
            }
            0x2B => {
                let a = s.wrapping_add(imm);
                if a & 3 != 0 { return self.addr_error(a, 5); }
                self.write32(a, t);
            }
            0x32 | 0x3A => {} // LWC2 / SWC2: no GTE
            0x3F => self.trap(op & 0x3FF_FFFF),
            _ => self.exception(10),
        }
    }

    fn addr_error(&mut self, a: u32, code: u32) {
        self.badv = a;
        self.exception(code);
    }

    /// Takes exception `code` for the instruction `cur` (or, for an interrupt, the one about to run): EPC, Cause (with
    /// BD for a delay slot), the SR mode stack pushed, then the vector.
    pub fn exception(&mut self, code: u32) {
        self.flush_load();
        let bd = self.cur_delay;
        self.epc = if bd { self.cur.wrapping_sub(4) } else { self.cur };
        self.cause = (self.cause & !0x8000_007C) | ((code & 31) << 2) | if bd { 0x8000_0000 } else { 0 };
        self.sr = (self.sr & !0x3F) | ((self.sr << 2) & 0x3F);
        let v = if self.sr & 0x40_0000 != 0 { 0xBFC0_0180 } else { 0x8000_0080 };
        self.pc = v;
        self.npc = v + 4;
        self.delay = false;
        self.wrote = true;
    }

    // ---------------------------------------------------------------- memory

    #[inline(always)]
    fn ram32(&self, p: u32) -> u32 {
        let i = (p & 0x1F_FFFC) as usize;
        u32::from_le_bytes([self.ram[i], self.ram[i | 1], self.ram[i | 2], self.ram[i | 3]])
    }

    pub fn read32(&mut self, a: u32) -> u32 {
        let p = a & 0x1FFF_FFFF;
        if p < 0x80_0000 { return self.ram32(p); }
        if p & !0x3FF == 0x1F80_0000 {
            let i = (p & 0x3FC) as usize;
            return u32::from_le_bytes([self.scratch[i], self.scratch[i + 1], self.scratch[i + 2], self.scratch[i + 3]]);
        }
        self.io_read(p & !3, 4)
    }
    pub fn read16(&mut self, a: u32) -> u16 {
        let p = a & 0x1FFF_FFFF;
        if p < 0x80_0000 {
            let i = (p & 0x1F_FFFE) as usize;
            return u16::from_le_bytes([self.ram[i], self.ram[i | 1]]);
        }
        if p & !0x3FF == 0x1F80_0000 {
            let i = (p & 0x3FE) as usize;
            return u16::from_le_bytes([self.scratch[i], self.scratch[i + 1]]);
        }
        self.io_read(p & !1, 2) as u16
    }
    pub fn read8(&mut self, a: u32) -> u8 {
        let p = a & 0x1FFF_FFFF;
        if p < 0x80_0000 { return self.ram[(p & 0x1F_FFFF) as usize]; }
        if p & !0x3FF == 0x1F80_0000 { return self.scratch[(p & 0x3FF) as usize]; }
        self.io_read(p, 1) as u8
    }

    pub fn write32(&mut self, a: u32, v: u32) {
        self.wrote = true;
        if self.sr & 0x1_0000 != 0 { return; } // cache isolated: stores go to the cache
        let p = a & 0x1FFF_FFFF;
        if p < 0x80_0000 {
            let i = (p & 0x1F_FFFC) as usize;
            self.ram[i..i + 4].copy_from_slice(&v.to_le_bytes());
        } else if p & !0x3FF == 0x1F80_0000 {
            let i = (p & 0x3FC) as usize;
            self.scratch[i..i + 4].copy_from_slice(&v.to_le_bytes());
        } else {
            self.io_write(p & !3, v, 4);
        }
    }
    pub fn write16(&mut self, a: u32, v: u32) {
        self.wrote = true;
        if self.sr & 0x1_0000 != 0 { return; }
        let p = a & 0x1FFF_FFFF;
        if p < 0x80_0000 {
            let i = (p & 0x1F_FFFE) as usize;
            self.ram[i..i + 2].copy_from_slice(&(v as u16).to_le_bytes());
        } else if p & !0x3FF == 0x1F80_0000 {
            let i = (p & 0x3FE) as usize;
            self.scratch[i..i + 2].copy_from_slice(&(v as u16).to_le_bytes());
        } else {
            self.io_write(p & !1, v & 0xFFFF, 2);
        }
    }
    pub fn write8(&mut self, a: u32, v: u32) {
        self.wrote = true;
        if self.sr & 0x1_0000 != 0 { return; }
        let p = a & 0x1FFF_FFFF;
        if p < 0x80_0000 {
            self.ram[(p & 0x1F_FFFF) as usize] = v as u8;
        } else if p & !0x3FF == 0x1F80_0000 {
            self.scratch[(p & 0x3FF) as usize] = v as u8;
        } else {
            self.io_write(p, v & 0xFF, 1);
        }
    }

    /// A hardware register read (`p` physical, aligned to `size`).
    fn io_read(&mut self, p: u32, size: u32) -> u32 {
        let shift = (p & 3) * 8;
        match p {
            0x1F80_1070..=0x1F80_1073 => self.i_stat >> shift,
            0x1F80_1074..=0x1F80_1077 => self.i_mask >> shift,
            0x1F80_1080..=0x1F80_10EF => {
                let d = &self.dma[((p - 0x1F80_1080) >> 4) as usize];
                [d.madr, d.bcr, d.chcr, 0][((p >> 2) & 3) as usize] >> shift
            }
            0x1F80_10F0..=0x1F80_10F3 => self.dpcr >> shift,
            0x1F80_10F4..=0x1F80_10F7 => self.dicr >> shift,
            0x1F80_1100..=0x1F80_112F => {
                // a program polling a counter can't be skipped ahead
                self.wrote = true;
                let n = ((p >> 4) & 3) as usize;
                self.sync(n);
                let t = &mut self.timers[n];
                match (p >> 2) & 3 {
                    0 => t.count,
                    1 => {
                        let m = t.mode;
                        t.mode &= !0x1800;
                        m
                    }
                    2 => t.target,
                    _ => 0,
                }
            }
            0x1F80_1C00..=0x1F80_1FFF => {
                let lo = self.spu.read((p & 0x3FE) as usize) as u32;
                let v = if size == 4 { lo | (self.spu.read(((p + 2) & 0x3FE) as usize) as u32) << 16 } else { lo };
                v >> ((p & 1) * 8)
            }
            0x1F80_1814..=0x1F80_1817 => 0x1C00_0000 >> shift, // GPUSTAT: ready for commands and DMA
            0x1F80_1044 => 5,                                  // JOY_STAT: ready to send
            _ => 0,
        }
    }

    /// A hardware register write (`p` physical, aligned to `size`; `v` holds just `size` bytes).
    fn io_write(&mut self, p: u32, v: u32, size: u32) {
        let v = v << ((p & 3) * 8);
        match p & !3 {
            0x1F80_1070 => {
                // writing 0 bits acknowledges; bytes not written stay
                let keep = match size { 4 => 0, 2 => !(0xFFFFu32 << ((p & 2) * 8)), _ => !(0xFFu32 << ((p & 3) * 8)) };
                self.i_stat &= v | keep;
                self.stop = 0;
            }
            0x1F80_1074 => {
                self.i_mask = v & 0x7FF;
                self.stop = 0;
            }
            0x1F80_1080..=0x1F80_10EC => {
                let ch = ((p - 0x1F80_1080) >> 4) as usize;
                match (p >> 2) & 3 {
                    0 => self.dma[ch].madr = v & 0xFF_FFFF,
                    1 => self.dma[ch].bcr = v,
                    2 => {
                        self.dma[ch].chcr = v;
                        if v & 0x0100_0000 != 0 { self.dma_run(ch); }
                    }
                    _ => {}
                }
            }
            0x1F80_10F0 => self.dpcr = v,
            0x1F80_10F4 => {
                let ack = v & 0x7F00_0000;
                self.dicr = (self.dicr & 0x7F00_0000 & !ack) | (v & 0x00FF_803F);
                self.dicr_update();
            }
            0x1F80_1100..=0x1F80_112C => self.timer_write(((p >> 4) & 3) as usize, (p >> 2) & 3, v),
            0x1F80_1C00..=0x1F80_1FFC => {
                if size == 4 {
                    self.spu.write((p & 0x3FE) as usize, v as u16);
                    self.spu.write(((p + 2) & 0x3FE) as usize, (v >> 16) as u16);
                } else {
                    let half = (v >> ((p & 2) * 8)) as u16;
                    self.spu.write((p & 0x3FE) as usize, half);
                }
                self.spu_irq();
            }
            _ => {}
        }
    }

    /// An interrupt the SPU raised (its IRQ address was touched) into I_STAT.
    pub fn spu_irq(&mut self) {
        if std::mem::take(&mut self.spu.irq) {
            self.i_stat |= 0x200;
            self.stop = 0;
        }
    }

    // ---------------------------------------------------------------- root counters

    fn tdiv(&self, n: usize) -> u64 {
        let src = (self.timers[n].mode >> 8) & 3;
        match n {
            0 if src & 1 != 0 => DOT_DIV,
            1 if src & 1 != 0 => self.line,
            2 if src & 2 != 0 => 8,
            _ => 1,
        }
    }
    /// Counter 2 in sync modes 0 and 3 stands still (the other counters' sync to the video is not emulated).
    fn tstopped(&self, n: usize) -> bool {
        let m = self.timers[n].mode;
        n == 2 && m & 1 != 0 && matches!((m >> 1) & 3, 0 | 3)
    }

    /// Brings counter n up to now: the count, the reached-target / reached-FFFFh flags, its interrupt.
    fn sync(&mut self, n: usize) {
        let now = self.cycles;
        let d = self.tdiv(n);
        let stopped = self.tstopped(n);
        let t = &mut self.timers[n];
        if stopped {
            t.last = now;
            return;
        }
        if now <= t.last { return; }
        let ticks = (now - t.last) / d;
        if ticks == 0 { return; }
        t.last += ticks * d;
        let old = t.count as u64;
        let target = t.target as u64;
        let mut c = old + ticks;
        let mut irq = false;
        if c >= target && old < target {
            t.mode |= 0x800;
            irq |= t.mode & 0x10 != 0;
        }
        if c >= 0xFFFF {
            t.mode |= 0x1000;
            irq |= t.mode & 0x20 != 0;
        }
        if t.mode & 8 != 0 {
            c = if target > 0 { c % target } else { 0 };
        } else if c > 0xFFFF {
            c %= 0x1_0000;
        }
        t.count = c as u32;
        if irq && (t.mode & 0x40 != 0 || !t.fired) {
            t.fired = true;
            // bit 10 is the interrupt line, active low: pulsed, or toggled each time in toggle mode
            if t.mode & 0x80 != 0 { t.mode ^= 0x400 } else { t.mode &= !0x400 }
            if t.mode & 0x400 == 0 { self.i_stat |= 0x10 << n; }
            if t.mode & 0x80 == 0 { t.mode |= 0x400; }
        }
    }

    /// The cycle counter n next raises an interrupt (u64::MAX: not before something changes).
    fn next_irq(&self, n: usize) -> u64 {
        let t = &self.timers[n];
        if self.tstopped(n) || t.mode & 0x30 == 0 || (t.mode & 0x40 == 0 && t.fired) { return u64::MAX; }
        let (c, target) = (t.count as u64, t.target as u64);
        let mut ticks = u64::MAX;
        if t.mode & 0x10 != 0 {
            if target > c { ticks = target - c } else if t.mode & 8 == 0 { ticks = 0xFFFF - c + target }
        }
        // FFFFh is out of reach of a count that resets at its target
        if t.mode & 0x20 != 0 && c < 0xFFFF && !(t.mode & 8 != 0 && (target > c || target == 0)) { ticks = ticks.min(0xFFFF - c); }
        if ticks == u64::MAX { return u64::MAX; }
        t.last + ticks.max(1) * self.tdiv(n)
    }

    pub fn timer_write(&mut self, n: usize, reg: u32, v: u32) {
        self.sync(n);
        let now = self.cycles;
        let t = &mut self.timers[n];
        match reg {
            0 => t.count = v & 0xFFFF,
            1 => {
                t.mode = (v & 0x3FF) | 0x400;
                t.count = 0;
                t.fired = false;
                t.last = now;
            }
            2 => t.target = v & 0xFFFF,
            _ => {}
        }
        self.stop = 0;
    }
    pub fn timer_count(&mut self, n: usize) -> u32 {
        self.sync(n);
        self.timers[n].count
    }

    // ---------------------------------------------------------------- DMA

    /// A started DMA transfer, done at once.
    fn dma_run(&mut self, ch: usize) {
        let d = self.dma[ch];
        let sync = (d.chcr >> 9) & 3;
        let words = match sync {
            0 => match d.bcr & 0xFFFF { 0 => 0x1_0000, n => n },
            1 => (d.bcr & 0xFFFF) * (d.bcr >> 16),
            _ => 0,
        };
        let step = if d.chcr & 2 != 0 { 4u32.wrapping_neg() } else { 4 };
        let mut a = d.madr;
        match ch {
            4 => {
                for _ in 0..words {
                    let i = (a & 0x1F_FFFC) as usize;
                    if d.chcr & 1 != 0 {
                        let w = self.ram32(i as u32);
                        self.spu.dma_write(w as u16);
                        self.spu.dma_write((w >> 16) as u16);
                    } else {
                        let w = self.spu.dma_read() as u32 | (self.spu.dma_read() as u32) << 16;
                        self.ram[i..i + 4].copy_from_slice(&w.to_le_bytes());
                    }
                    a = a.wrapping_add(step);
                }
            }
            6 => {
                // the ordering-table clear: a list of pointers each to the word before, the last FFFFFFh
                for k in 0..words {
                    let i = (a & 0x1F_FFFC) as usize;
                    let next = if k + 1 == words { 0xFF_FFFF } else { a.wrapping_sub(4) & 0x1F_FFFF };
                    self.ram[i..i + 4].copy_from_slice(&next.to_le_bytes());
                    a = a.wrapping_sub(4);
                }
            }
            _ => {}
        }
        if sync == 1 {
            self.dma[ch].madr = a & 0xFF_FFFF;
            self.dma[ch].bcr &= 0xFFFF;
        }
        self.dma[ch].chcr &= !0x1100_0000;
        if self.dicr & (1 << (16 + ch)) != 0 { self.dicr |= 1 << (24 + ch); }
        self.dicr_update();
        self.spu_irq();
        self.wrote = true;
    }

    /// DICR's master flag (bit 31), and the DMA interrupt when it goes up.
    fn dicr_update(&mut self) {
        let was = self.dicr & 0x8000_0000 != 0;
        let on = self.dicr & 0x8000 != 0 || (self.dicr & 0x80_0000 != 0 && (self.dicr >> 16) & (self.dicr >> 24) & 0x7F != 0);
        self.dicr = (self.dicr & 0x7FFF_FFFF) | if on { 0x8000_0000 } else { 0 };
        if on && !was {
            self.i_stat |= 8;
            self.stop = 0;
        }
    }
}
