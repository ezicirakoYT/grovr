//! The machine a GBS runs on: the SM83 CPU (LR35902, every opcode including the CB page, with its cycle timings), the
//! memory map (ROM bank 0 at $0000, the switchable bank at $4000 picked by writes to $2000-$3FFF, RAM above $8000
//! with echo RAM, I/O and high RAM), the timer registers, and the APU.
//!
//! A GBS is driven the way GBS players drive it: init is called with the song number in A, then the play routine is
//! called at the header's rate — the timer's (TAC bit 2: (256 − TMA) × 2^n clocks, halved for double speed) or
//! v-blank's (70224 clocks, 59.7 Hz). Calls return to an idle address, where the CPU waits for the next call; a HALT
//! also waits for it (and resumes after the HALT when play returns, as from an interrupt). The CPU always costs
//! time (at least 4 clocks per instruction), so a routine that never returns just runs on: bounded work per second.
use super::apu::Apu;
use super::synth::Synth;

/// Where calls return to: the CPU idles when it gets here.
pub const IDLE: u16 = 0xF00D;

/// Clocks per opcode (branches: not taken), for the unprefixed page. CB: 8, 16 with (HL), 12 for BIT n,(HL).
const CYCLES: [u8; 256] = [
    4, 12, 8, 8, 4, 4, 8, 4, 20, 8, 8, 8, 4, 4, 8, 4, //
    4, 12, 8, 8, 4, 4, 8, 4, 12, 8, 8, 8, 4, 4, 8, 4, //
    8, 12, 8, 8, 4, 4, 8, 4, 8, 8, 8, 8, 4, 4, 8, 4, //
    8, 12, 8, 8, 12, 12, 12, 4, 8, 8, 8, 8, 4, 4, 8, 4, //
    4, 4, 4, 4, 4, 4, 8, 4, 4, 4, 4, 4, 4, 4, 8, 4, //
    4, 4, 4, 4, 4, 4, 8, 4, 4, 4, 4, 4, 4, 4, 8, 4, //
    4, 4, 4, 4, 4, 4, 8, 4, 4, 4, 4, 4, 4, 4, 8, 4, //
    8, 8, 8, 8, 8, 8, 4, 8, 4, 4, 4, 4, 4, 4, 8, 4, //
    4, 4, 4, 4, 4, 4, 8, 4, 4, 4, 4, 4, 4, 4, 8, 4, //
    4, 4, 4, 4, 4, 4, 8, 4, 4, 4, 4, 4, 4, 4, 8, 4, //
    4, 4, 4, 4, 4, 4, 8, 4, 4, 4, 4, 4, 4, 4, 8, 4, //
    4, 4, 4, 4, 4, 4, 8, 4, 4, 4, 4, 4, 4, 4, 8, 4, //
    8, 12, 12, 16, 12, 16, 8, 16, 8, 16, 12, 0, 12, 24, 8, 16, //
    8, 12, 12, 4, 12, 16, 8, 16, 8, 16, 12, 4, 12, 4, 8, 16, //
    12, 12, 8, 4, 4, 16, 8, 16, 16, 4, 16, 4, 4, 4, 8, 16, //
    12, 12, 8, 4, 4, 16, 8, 16, 12, 8, 16, 4, 4, 4, 8, 16, //
];

const ZF: u8 = 0x80;
const NF: u8 = 0x40;
const HF: u8 = 0x20;
const CF: u8 = 0x10;

pub struct Machine {
    pub a: u8,
    pub f: u8,
    pub b: u8,
    pub c: u8,
    pub d: u8,
    pub e: u8,
    pub h: u8,
    pub l: u8,
    pub sp: u16,
    pub pc: u16,
    halted: bool,
    rom: Vec<u8>,
    bank: usize,
    /// $8000-$FFFF.
    ram: Vec<u8>,
    pub apu: Apu,
    pub synth: Synth,
    /// CPU clocks since init was called.
    pub time: u64,
    div_base: u64,
    load: u16,
    play: u16,
    tac_header: u8,
    period: u64,
    next_play: u64,
    /// Every instruction 4 clocks (Game_Music_Emu's CPU timing; for comparisons only).
    pub flat: bool,
}

impl Machine {
    /// The machine with `data` (the file after its header) loaded at `load`, ready to call init for song `song`
    /// (from 0).
    pub fn new(data: &[u8], load: u16, init: u16, play: u16, sp: u16, tma: u8, tac: u8, song: u8) -> Machine {
        let size = (load as usize + data.len()).max(0x8000).next_power_of_two();
        let mut rom = vec![0u8; size];
        rom[load as usize..load as usize + data.len()].copy_from_slice(data);
        let mut ram = vec![0u8; 0x8000];
        ram[0x7E00..0x7F80].fill(0xFF); // OAM, I/O
        ram[0x7F06] = tma; // $FF06
        ram[0x7F07] = tac; // $FF07
        let mut m = Machine {
            a: song, f: 0, b: 0, c: 0, d: 0, e: 0, h: 0, l: 0, sp, pc: IDLE, halted: false,
            rom, bank: 0x4000, ram, apu: Apu::new(), synth: Synth::new(), time: 0, div_base: 0,
            load, play, tac_header: tac, period: 70224, next_play: 0, flat: false,
        };
        m.set_bank(1);
        m.update_period();
        m.next_play = m.period;
        m.call(init);
        m
    }

    fn update_period(&mut self) {
        self.period = if self.tac_header & 4 != 0 {
            const SHIFTS: [u32; 4] = [10, 4, 6, 8]; // 4096, 262144, 65536, 16384 Hz
            let shift = SHIFTS[(self.ram[0x7F07] & 3) as usize] - (self.tac_header >> 7) as u32;
            (256 - self.ram[0x7F06] as u64) << shift
        } else {
            70224
        };
    }

    fn set_bank(&mut self, n: u8) {
        let off = (n as usize * 0x4000) & (self.rom.len() - 1);
        // bank 0 selects nothing when there's more than one bank (as rips expect)
        if off == 0 && self.rom.len() > 0x4000 { return; }
        self.bank = off;
    }

    /// Calls a routine from where the CPU is idling: it returns there.
    fn call(&mut self, addr: u16) {
        self.push(self.pc);
        self.pc = addr;
        self.halted = false;
    }

    /// Runs the CPU (and play calls) up to clock `end`.
    pub fn run(&mut self, end: u64) {
        while self.time < end {
            if self.pc == IDLE || self.halted {
                if self.next_play > end {
                    self.time = end;
                    break;
                }
                self.time = self.time.max(self.next_play);
                self.next_play += self.period;
                let play = self.play;
                self.call(play);
                continue;
            }
            self.step();
        }
        self.apu.run_until(&mut self.synth, self.time.max(end));
    }

    #[inline]
    fn rd(&mut self, a: u16) -> u8 {
        match a {
            0..=0x3FFF => self.rom[a as usize],
            0x4000..=0x7FFF => self.rom[self.bank + (a as usize - 0x4000)],
            0xE000..=0xFDFF => self.ram[a as usize - 0xA000],
            0xFF00 => 0xCF, // joypad: nothing pressed
            0xFF04 => ((self.time - self.div_base) >> 8) as u8,
            0xFF10..=0xFF3F => self.apu.read(&mut self.synth, self.time, a),
            _ => self.ram[a as usize - 0x8000],
        }
    }

    #[inline]
    fn wr(&mut self, a: u16, v: u8) {
        match a {
            0x2000..=0x3FFF => self.set_bank(v),
            0..=0x7FFF => {}
            0xE000..=0xFDFF => self.ram[a as usize - 0xA000] = v,
            0xFF04 => self.div_base = self.time,
            0xFF06 | 0xFF07 => { self.ram[a as usize - 0x8000] = v; self.update_period(); }
            0xFF10..=0xFF3F => self.apu.write(&mut self.synth, self.time, a, v),
            _ => self.ram[a as usize - 0x8000] = v,
        }
    }

    #[inline]
    fn imm(&mut self) -> u8 { let v = self.rd(self.pc); self.pc = self.pc.wrapping_add(1); v }
    #[inline]
    fn imm16(&mut self) -> u16 { let lo = self.imm() as u16; lo | (self.imm() as u16) << 8 }
    fn push(&mut self, v: u16) {
        self.sp = self.sp.wrapping_sub(1);
        self.wr(self.sp, (v >> 8) as u8);
        self.sp = self.sp.wrapping_sub(1);
        self.wr(self.sp, v as u8);
    }
    fn pop(&mut self) -> u16 {
        let lo = self.rd(self.sp) as u16;
        self.sp = self.sp.wrapping_add(1);
        let hi = self.rd(self.sp) as u16;
        self.sp = self.sp.wrapping_add(1);
        lo | hi << 8
    }
    pub fn hl(&self) -> u16 { (self.h as u16) << 8 | self.l as u16 }
    fn set_hl(&mut self, v: u16) { self.h = (v >> 8) as u8; self.l = v as u8; }
    /// bc, de, hl, sp
    fn r16(&self, i: u8) -> u16 {
        match i { 0 => (self.b as u16) << 8 | self.c as u16, 1 => (self.d as u16) << 8 | self.e as u16, 2 => self.hl(), _ => self.sp }
    }
    fn set_r16(&mut self, i: u8, v: u16) {
        match i {
            0 => { self.b = (v >> 8) as u8; self.c = v as u8; }
            1 => { self.d = (v >> 8) as u8; self.e = v as u8; }
            2 => self.set_hl(v),
            _ => self.sp = v,
        }
    }
    /// b, c, d, e, h, l, (hl), a
    #[inline]
    fn r8(&mut self, i: u8) -> u8 {
        match i { 0 => self.b, 1 => self.c, 2 => self.d, 3 => self.e, 4 => self.h, 5 => self.l, 6 => { let a = self.hl(); self.rd(a) } _ => self.a }
    }
    #[inline]
    fn set_r8(&mut self, i: u8, v: u8) {
        match i { 0 => self.b = v, 1 => self.c = v, 2 => self.d = v, 3 => self.e = v, 4 => self.h = v, 5 => self.l = v, 6 => { let a = self.hl(); self.wr(a, v) } _ => self.a = v }
    }
    fn cond(&self, op: u8) -> bool {
        match (op >> 3) & 3 { 0 => self.f & ZF == 0, 1 => self.f & ZF != 0, 2 => self.f & CF == 0, _ => self.f & CF != 0 }
    }
    fn extra(&mut self, clocks: u64) { if !self.flat { self.time += clocks; } }

    /// The eight ALU operations on A: add adc sub sbc and xor or cp.
    fn alu(&mut self, op: u8, v: u8) {
        let a = self.a;
        let carry = (self.f & CF != 0) as u8;
        match op & 7 {
            0 | 1 => {
                let c = if op & 7 == 1 { carry } else { 0 };
                let r = a as u16 + v as u16 + c as u16;
                let h = (a & 15) + (v & 15) + c > 15;
                self.a = r as u8;
                self.f = z(self.a) | if h { HF } else { 0 } | if r > 0xFF { CF } else { 0 };
            }
            2 | 3 | 7 => {
                let c = if op & 7 == 3 { carry } else { 0 };
                let r = a as i16 - v as i16 - c as i16;
                let h = ((a & 15) as i16) - ((v & 15) as i16) - (c as i16) < 0;
                self.f = z(r as u8) | NF | if h { HF } else { 0 } | if r < 0 { CF } else { 0 };
                if op & 7 != 7 { self.a = r as u8; }
            }
            4 => { self.a &= v; self.f = z(self.a) | HF; }
            5 => { self.a ^= v; self.f = z(self.a); }
            _ => { self.a |= v; self.f = z(self.a); }
        }
    }

    /// SP + signed e8, with ADD SP / LD HL,SP+e flags.
    fn sp_plus(&mut self) -> u16 {
        let e = self.imm();
        let sp = self.sp;
        let h = (sp & 15) + (e as u16 & 15) > 15;
        let c = (sp & 0xFF) + e as u16 > 0xFF;
        self.f = if h { HF } else { 0 } | if c { CF } else { 0 };
        sp.wrapping_add(e as i8 as u16)
    }

    fn cb(&mut self) {
        let op = self.imm();
        let r = op & 7;
        if !self.flat { self.time += if r != 6 { 8 } else if op & 0xC0 == 0x40 { 12 } else { 16 }; }
        let v = self.r8(r);
        let c = self.f & CF != 0;
        let n = (op >> 3) & 7;
        match op >> 6 {
            0 => {
                let (res, out) = match n {
                    0 => (v.rotate_left(1), v & 0x80 != 0),
                    1 => (v.rotate_right(1), v & 1 != 0),
                    2 => (v << 1 | c as u8, v & 0x80 != 0),
                    3 => (v >> 1 | (c as u8) << 7, v & 1 != 0),
                    4 => (v << 1, v & 0x80 != 0),
                    5 => ((v as i8 >> 1) as u8, v & 1 != 0),
                    6 => (v.rotate_left(4), false),
                    _ => (v >> 1, v & 1 != 0),
                };
                self.f = z(res) | if out { CF } else { 0 };
                self.set_r8(r, res);
            }
            1 => self.f = (self.f & CF) | HF | if v & (1 << n) == 0 { ZF } else { 0 },
            2 => self.set_r8(r, v & !(1 << n)),
            _ => self.set_r8(r, v | 1 << n),
        }
    }

    /// Executes one instruction.
    pub fn step(&mut self) {
        let op = self.imm();
        self.time += if self.flat { 4 } else { CYCLES[op as usize] as u64 };
        match op {
            0x00 => {}
            0x10 => { self.imm(); } // STOP: as a NOP
            0x76 => self.halted = true,
            0x01 | 0x11 | 0x21 | 0x31 => { let v = self.imm16(); self.set_r16(op >> 4, v); }
            0x02 | 0x12 => { let a = self.r16(op >> 4); self.wr(a, self.a); }
            0x0A | 0x1A => { let a = self.r16(op >> 4); self.a = self.rd(a); }
            0x22 | 0x32 => { let a = self.hl(); self.wr(a, self.a); self.set_hl(if op == 0x22 { a.wrapping_add(1) } else { a.wrapping_sub(1) }); }
            0x2A | 0x3A => { let a = self.hl(); self.a = self.rd(a); self.set_hl(if op == 0x2A { a.wrapping_add(1) } else { a.wrapping_sub(1) }); }
            0x03 | 0x13 | 0x23 | 0x33 => { let i = op >> 4; let v = self.r16(i).wrapping_add(1); self.set_r16(i, v); }
            0x0B | 0x1B | 0x2B | 0x3B => { let i = op >> 4; let v = self.r16(i).wrapping_sub(1); self.set_r16(i, v); }
            0x09 | 0x19 | 0x29 | 0x39 => {
                let (hl, v) = (self.hl(), self.r16(op >> 4));
                let r = hl as u32 + v as u32;
                self.f = (self.f & ZF) | if (hl & 0xFFF) + (v & 0xFFF) > 0xFFF { HF } else { 0 } | if r > 0xFFFF { CF } else { 0 };
                self.set_hl(r as u16);
            }
            0x04 | 0x0C | 0x14 | 0x1C | 0x24 | 0x2C | 0x34 | 0x3C => {
                let i = (op >> 3) & 7;
                let v = self.r8(i).wrapping_add(1);
                self.f = (self.f & CF) | z(v) | if v & 15 == 0 { HF } else { 0 };
                self.set_r8(i, v);
            }
            0x05 | 0x0D | 0x15 | 0x1D | 0x25 | 0x2D | 0x35 | 0x3D => {
                let i = (op >> 3) & 7;
                let v = self.r8(i).wrapping_sub(1);
                self.f = (self.f & CF) | z(v) | NF | if v & 15 == 15 { HF } else { 0 };
                self.set_r8(i, v);
            }
            0x06 | 0x0E | 0x16 | 0x1E | 0x26 | 0x2E | 0x36 | 0x3E => { let v = self.imm(); self.set_r8((op >> 3) & 7, v); }
            0x07 => { let c = self.a >> 7; self.a = self.a.rotate_left(1); self.f = c << 4; }
            0x0F => { let c = self.a & 1; self.a = self.a.rotate_right(1); self.f = c << 4; }
            0x17 => { let c = self.a >> 7; self.a = self.a << 1 | (self.f >> 4 & 1); self.f = c << 4; }
            0x1F => { let c = self.a & 1; self.a = self.a >> 1 | (self.f & CF) << 3; self.f = c << 4; }
            0x08 => { let a = self.imm16(); self.wr(a, self.sp as u8); self.wr(a.wrapping_add(1), (self.sp >> 8) as u8); }
            0x18 => { let e = self.imm() as i8; self.pc = self.pc.wrapping_add(e as u16); }
            0x20 | 0x28 | 0x30 | 0x38 => { let e = self.imm() as i8; if self.cond(op) { self.pc = self.pc.wrapping_add(e as u16); self.extra(4); } }
            0x27 => {
                let mut a = self.a;
                let mut c = self.f & CF != 0;
                if self.f & NF == 0 {
                    if c || a > 0x99 { a = a.wrapping_add(0x60); c = true; }
                    if self.f & HF != 0 || a & 15 > 9 { a = a.wrapping_add(6); }
                } else {
                    if c { a = a.wrapping_sub(0x60); }
                    if self.f & HF != 0 { a = a.wrapping_sub(6); }
                }
                self.a = a;
                self.f = (self.f & NF) | z(a) | if c { CF } else { 0 };
            }
            0x2F => { self.a = !self.a; self.f |= NF | HF; }
            0x37 => self.f = (self.f & ZF) | CF,
            0x3F => self.f = (self.f & ZF) | ((self.f & CF) ^ CF),
            0x40..=0x7F => { let v = self.r8(op & 7); self.set_r8((op >> 3) & 7, v); }
            0x80..=0xBF => { let v = self.r8(op & 7); self.alu(op >> 3, v); }
            0xC6 | 0xCE | 0xD6 | 0xDE | 0xE6 | 0xEE | 0xF6 | 0xFE => { let v = self.imm(); self.alu(op >> 3, v); }
            0xC0 | 0xC8 | 0xD0 | 0xD8 => if self.cond(op) { self.pc = self.pop(); self.extra(12); },
            0xC9 => self.pc = self.pop(),
            0xD9 => self.pc = self.pop(), // RETI (interrupts aren't used)
            0xC1 | 0xD1 | 0xE1 => { let v = self.pop(); self.set_r16((op >> 4) & 3, v); }
            0xF1 => { let v = self.pop(); self.a = (v >> 8) as u8; self.f = v as u8 & 0xF0; }
            0xC5 | 0xD5 | 0xE5 => { let v = self.r16((op >> 4) & 3); self.push(v); }
            0xF5 => self.push((self.a as u16) << 8 | self.f as u16),
            0xC2 | 0xCA | 0xD2 | 0xDA => { let t = self.imm16(); if self.cond(op) { self.pc = t; self.extra(4); } }
            0xC3 => self.pc = self.imm16(),
            0xE9 => self.pc = self.hl(),
            0xC4 | 0xCC | 0xD4 | 0xDC => { let t = self.imm16(); if self.cond(op) { self.extra(12); self.push(self.pc); self.pc = t; } }
            0xCD => { let t = self.imm16(); self.push(self.pc); self.pc = t; }
            // RST: the vectors are relative to the load address in a GBS
            0xC7 | 0xCF | 0xD7 | 0xDF | 0xE7 | 0xEF | 0xF7 | 0xFF => { self.push(self.pc); self.pc = self.load.wrapping_add((op & 0x38) as u16); }
            0xCB => self.cb(),
            0xE0 => { let a = 0xFF00 | self.imm() as u16; self.wr(a, self.a); }
            0xF0 => { let a = 0xFF00 | self.imm() as u16; self.a = self.rd(a); }
            0xE2 => self.wr(0xFF00 | self.c as u16, self.a),
            0xF2 => self.a = self.rd(0xFF00 | self.c as u16),
            0xEA => { let a = self.imm16(); self.wr(a, self.a); }
            0xFA => { let a = self.imm16(); self.a = self.rd(a); }
            0xE8 => self.sp = self.sp_plus(),
            0xF8 => { let v = self.sp_plus(); self.set_hl(v); }
            0xF9 => self.sp = self.hl(),
            0xF3 | 0xFB => {} // DI / EI
            // D3 DB DD E3 E4 EB EC ED F4 FC FD: no such instruction (the console locks up); passed over
            _ => {}
        }
    }
}

#[inline]
fn z(v: u8) -> u8 { if v == 0 { ZF } else { 0 } }
