//! The 2A03's 6502 core: every official instruction (no decimal mode, as on the 2A03), the stable unofficial ones
//! (SLO RLA SRE RRA SAX LAX DCP ISC ANC ALR ARR AXS, the unofficial NOPs and SBC $EB) and approximations of the
//! unstable ones (XAA LXA LAS TAS SHY SHX AHX). JAM opcodes end the running routine. Cycle counts include the
//! page-crossing and branch penalties. Interrupts aren't delivered (NSF players don't use them).

pub trait Bus {
    fn read(&mut self, addr: u16, t: u64) -> u8;
    fn write(&mut self, addr: u16, v: u8, t: u64);
}

/// The return address of init / play: reaching it means the routine returned. (Inside the bank-switch registers'
/// page, which holds no code.)
pub const SENTINEL: u16 = 0x5FF5;

const C: u8 = 0x01;
const Z: u8 = 0x02;
const I: u8 = 0x04;
const D: u8 = 0x08;
const B: u8 = 0x10;
const U: u8 = 0x20;
const V: u8 = 0x40;
const N: u8 = 0x80;

/// Base cycles per opcode.
const CYCLES: [u8; 256] = [
    7, 6, 2, 8, 3, 3, 5, 5, 3, 2, 2, 2, 4, 4, 6, 6, // 0
    2, 5, 2, 8, 4, 4, 6, 6, 2, 4, 2, 7, 4, 4, 7, 7, // 1
    6, 6, 2, 8, 3, 3, 5, 5, 4, 2, 2, 2, 4, 4, 6, 6, // 2
    2, 5, 2, 8, 4, 4, 6, 6, 2, 4, 2, 7, 4, 4, 7, 7, // 3
    6, 6, 2, 8, 3, 3, 5, 5, 3, 2, 2, 2, 3, 4, 6, 6, // 4
    2, 5, 2, 8, 4, 4, 6, 6, 2, 4, 2, 7, 4, 4, 7, 7, // 5
    6, 6, 2, 8, 3, 3, 5, 5, 4, 2, 2, 2, 5, 4, 6, 6, // 6
    2, 5, 2, 8, 4, 4, 6, 6, 2, 4, 2, 7, 4, 4, 7, 7, // 7
    2, 6, 2, 6, 3, 3, 3, 3, 2, 2, 2, 2, 4, 4, 4, 4, // 8
    2, 6, 2, 6, 4, 4, 4, 4, 2, 5, 2, 5, 5, 5, 5, 5, // 9
    2, 6, 2, 6, 3, 3, 3, 3, 2, 2, 2, 2, 4, 4, 4, 4, // A
    2, 5, 2, 5, 4, 4, 4, 4, 2, 4, 2, 4, 4, 4, 4, 4, // B
    2, 6, 2, 8, 3, 3, 5, 5, 2, 2, 2, 2, 4, 4, 6, 6, // C
    2, 5, 2, 8, 4, 4, 6, 6, 2, 4, 2, 7, 4, 4, 7, 7, // D
    2, 6, 2, 8, 3, 3, 5, 5, 2, 2, 2, 2, 4, 4, 6, 6, // E
    2, 5, 2, 8, 4, 4, 6, 6, 2, 4, 2, 7, 4, 4, 7, 7, // F
];

#[derive(Clone, Copy, Debug, Default)]
pub struct Regs {
    pub a: u8,
    pub x: u8,
    pub y: u8,
    pub s: u8,
    pub p: u8,
    pub pc: u16,
}

pub struct Cpu {
    pub r: Regs,
    /// the clock: CPU cycles since the song started
    pub cycles: u64,
}

impl Cpu {
    pub fn new() -> Cpu { Cpu { r: Regs { s: 0xFD, p: I | U, ..Default::default() }, cycles: 0 } }

    /// Pushes the return address of a call to `SENTINEL` and jumps to `addr`.
    pub fn call<M: Bus>(&mut self, m: &mut M, addr: u16) {
        let ret = SENTINEL.wrapping_sub(1);
        self.push(m, (ret >> 8) as u8);
        self.push(m, ret as u8);
        self.r.pc = addr;
    }

    #[inline]
    fn push<M: Bus>(&mut self, m: &mut M, v: u8) {
        m.write(0x100 | self.r.s as u16, v, self.cycles);
        self.r.s = self.r.s.wrapping_sub(1);
    }
    #[inline]
    fn pull<M: Bus>(&mut self, m: &mut M) -> u8 {
        self.r.s = self.r.s.wrapping_add(1);
        m.read(0x100 | self.r.s as u16, self.cycles)
    }

    #[inline]
    fn nz(&mut self, v: u8) { self.r.p = (self.r.p & !(N | Z)) | (v & N) | if v == 0 { Z } else { 0 }; }

    #[inline]
    fn adc(&mut self, v: u8) {
        let a = self.r.a as u16;
        let s = a + v as u16 + (self.r.p & C) as u16;
        let r = s as u8;
        self.r.p &= !(C | V);
        if s > 0xFF { self.r.p |= C; }
        if (!(a as u8 ^ v) & (a as u8 ^ r)) & 0x80 != 0 { self.r.p |= V; }
        self.r.a = r;
        self.nz(r);
    }
    #[inline]
    fn cmp(&mut self, reg: u8, v: u8) {
        let r = reg.wrapping_sub(v);
        self.r.p = (self.r.p & !C) | if reg >= v { C } else { 0 };
        self.nz(r);
    }
    #[inline]
    fn asl(&mut self, v: u8) -> u8 { self.r.p = (self.r.p & !C) | (v >> 7); let r = v << 1; self.nz(r); r }
    #[inline]
    fn lsr(&mut self, v: u8) -> u8 { self.r.p = (self.r.p & !C) | (v & 1); let r = v >> 1; self.nz(r); r }
    #[inline]
    fn rol(&mut self, v: u8) -> u8 { let c = self.r.p & C; self.r.p = (self.r.p & !C) | (v >> 7); let r = (v << 1) | c; self.nz(r); r }
    #[inline]
    fn ror(&mut self, v: u8) -> u8 { let c = self.r.p & C; self.r.p = (self.r.p & !C) | (v & 1); let r = (v >> 1) | (c << 7); self.nz(r); r }

    /// Runs until the clock reaches `end` or the routine returns to SENTINEL (true then). An instruction that
    /// starts before `end` finishes, so the clock may pass it by a few cycles.
    pub fn run<M: Bus>(&mut self, m: &mut M, end: u64) -> bool {
        while self.cycles < end {
            if self.r.pc == SENTINEL { return true; }
            self.step(m);
        }
        self.r.pc == SENTINEL
    }

    #[inline]
    fn fetch<M: Bus>(&mut self, m: &mut M) -> u8 { let v = m.read(self.r.pc, self.cycles); self.r.pc = self.r.pc.wrapping_add(1); v }
    #[inline]
    fn fetch16<M: Bus>(&mut self, m: &mut M) -> u16 { let lo = self.fetch(m) as u16; lo | (self.fetch(m) as u16) << 8 }
    #[inline]
    fn read16_zp<M: Bus>(&mut self, m: &mut M, z: u8) -> u16 {
        let lo = m.read(z as u16, self.cycles) as u16;
        lo | (m.read(z.wrapping_add(1) as u16, self.cycles) as u16) << 8
    }

    /// Executes one instruction.
    pub fn step<M: Bus>(&mut self, m: &mut M) {
        let op = self.fetch(m);
        self.cycles += CYCLES[op as usize] as u64;
        let t = self.cycles;
        // the effective address for the memory-operand opcodes (`penalty`: whether a page crossing adds a cycle)
        let mode = ADDR[op as usize];
        let ea: u16 = match mode {
            AM_IMP => 0,
            AM_IMM => { let a = self.r.pc; self.r.pc = a.wrapping_add(1); a }
            AM_ZP => self.fetch(m) as u16,
            AM_ZPX => self.fetch(m).wrapping_add(self.r.x) as u16,
            AM_ZPY => self.fetch(m).wrapping_add(self.r.y) as u16,
            AM_ABS => self.fetch16(m),
            AM_ABX | AM_ABY => {
                let base = self.fetch16(m);
                let a = base.wrapping_add(if mode == AM_ABX { self.r.x } else { self.r.y } as u16);
                if PENALTY[op as usize] && (a ^ base) & 0xFF00 != 0 { self.cycles += 1; }
                a
            }
            AM_IZX => { let z = self.fetch(m).wrapping_add(self.r.x); self.read16_zp(m, z) }
            AM_IZY => {
                let z = self.fetch(m);
                let base = self.read16_zp(m, z);
                let a = base.wrapping_add(self.r.y as u16);
                if PENALTY[op as usize] && (a ^ base) & 0xFF00 != 0 { self.cycles += 1; }
                a
            }
            AM_REL => self.fetch(m) as i8 as i16 as u16,
            _ => 0,
        };
        macro_rules! rd { () => { m.read(ea, t) } }
        macro_rules! wr { ($v:expr) => { { let v = $v; m.write(ea, v, t) } } }
        macro_rules! branch { ($cond:expr) => {
            if $cond {
                let target = self.r.pc.wrapping_add(ea);
                self.cycles += 1 + ((target ^ self.r.pc) & 0xFF00 != 0) as u64;
                self.r.pc = target;
            }
        } }
        macro_rules! rmw { ($f:ident) => { { let v = rd!(); let r = self.$f(v); wr!(r); } } }
        match op {
            // loads, stores, transfers
            0xA9 | 0xA5 | 0xB5 | 0xAD | 0xBD | 0xB9 | 0xA1 | 0xB1 => { let v = rd!(); self.r.a = v; self.nz(v); }
            0xA2 | 0xA6 | 0xB6 | 0xAE | 0xBE => { let v = rd!(); self.r.x = v; self.nz(v); }
            0xA0 | 0xA4 | 0xB4 | 0xAC | 0xBC => { let v = rd!(); self.r.y = v; self.nz(v); }
            0x85 | 0x95 | 0x8D | 0x9D | 0x99 | 0x81 | 0x91 => wr!(self.r.a),
            0x86 | 0x96 | 0x8E => wr!(self.r.x),
            0x84 | 0x94 | 0x8C => wr!(self.r.y),
            0xAA => { self.r.x = self.r.a; self.nz(self.r.x); }
            0x8A => { self.r.a = self.r.x; self.nz(self.r.a); }
            0xA8 => { self.r.y = self.r.a; self.nz(self.r.y); }
            0x98 => { self.r.a = self.r.y; self.nz(self.r.a); }
            0xBA => { self.r.x = self.r.s; self.nz(self.r.x); }
            0x9A => self.r.s = self.r.x,
            // arithmetic and logic
            0x69 | 0x65 | 0x75 | 0x6D | 0x7D | 0x79 | 0x61 | 0x71 => { let v = rd!(); self.adc(v); }
            0xE9 | 0xEB | 0xE5 | 0xF5 | 0xED | 0xFD | 0xF9 | 0xE1 | 0xF1 => { let v = rd!(); self.adc(!v); }
            0x29 | 0x25 | 0x35 | 0x2D | 0x3D | 0x39 | 0x21 | 0x31 => { let v = rd!(); self.r.a &= v; self.nz(self.r.a); }
            0x09 | 0x05 | 0x15 | 0x0D | 0x1D | 0x19 | 0x01 | 0x11 => { let v = rd!(); self.r.a |= v; self.nz(self.r.a); }
            0x49 | 0x45 | 0x55 | 0x4D | 0x5D | 0x59 | 0x41 | 0x51 => { let v = rd!(); self.r.a ^= v; self.nz(self.r.a); }
            0xC9 | 0xC5 | 0xD5 | 0xCD | 0xDD | 0xD9 | 0xC1 | 0xD1 => { let v = rd!(); self.cmp(self.r.a, v); }
            0xE0 | 0xE4 | 0xEC => { let v = rd!(); self.cmp(self.r.x, v); }
            0xC0 | 0xC4 | 0xCC => { let v = rd!(); self.cmp(self.r.y, v); }
            0x24 | 0x2C => {
                let v = rd!();
                self.r.p = (self.r.p & !(N | V | Z)) | (v & (N | V)) | if self.r.a & v == 0 { Z } else { 0 };
            }
            // shifts, increments
            0x0A => { self.r.a = self.asl(self.r.a); }
            0x4A => { self.r.a = self.lsr(self.r.a); }
            0x2A => { self.r.a = self.rol(self.r.a); }
            0x6A => { self.r.a = self.ror(self.r.a); }
            0x06 | 0x16 | 0x0E | 0x1E => rmw!(asl),
            0x46 | 0x56 | 0x4E | 0x5E => rmw!(lsr),
            0x26 | 0x36 | 0x2E | 0x3E => rmw!(rol),
            0x66 | 0x76 | 0x6E | 0x7E => rmw!(ror),
            0xE6 | 0xF6 | 0xEE | 0xFE => { let v = rd!().wrapping_add(1); self.nz(v); wr!(v); }
            0xC6 | 0xD6 | 0xCE | 0xDE => { let v = rd!().wrapping_sub(1); self.nz(v); wr!(v); }
            0xE8 => { self.r.x = self.r.x.wrapping_add(1); self.nz(self.r.x); }
            0xCA => { self.r.x = self.r.x.wrapping_sub(1); self.nz(self.r.x); }
            0xC8 => { self.r.y = self.r.y.wrapping_add(1); self.nz(self.r.y); }
            0x88 => { self.r.y = self.r.y.wrapping_sub(1); self.nz(self.r.y); }
            // flow
            0x10 => branch!(self.r.p & N == 0),
            0x30 => branch!(self.r.p & N != 0),
            0x50 => branch!(self.r.p & V == 0),
            0x70 => branch!(self.r.p & V != 0),
            0x90 => branch!(self.r.p & C == 0),
            0xB0 => branch!(self.r.p & C != 0),
            0xD0 => branch!(self.r.p & Z == 0),
            0xF0 => branch!(self.r.p & Z != 0),
            0x4C => self.r.pc = ea,
            0x6C => {
                // the indirect jump's pointer doesn't carry into its high byte
                let lo = m.read(ea, t) as u16;
                let hi = m.read((ea & 0xFF00) | (ea.wrapping_add(1) & 0x00FF), t) as u16;
                self.r.pc = lo | hi << 8;
            }
            0x20 => {
                let ret = self.r.pc.wrapping_sub(1);
                self.push(m, (ret >> 8) as u8);
                self.push(m, ret as u8);
                self.r.pc = ea;
            }
            0x60 => {
                let lo = self.pull(m) as u16;
                let hi = self.pull(m) as u16;
                self.r.pc = (lo | hi << 8).wrapping_add(1);
            }
            0x40 => {
                let p = self.pull(m);
                self.r.p = (p & !B) | U;
                let lo = self.pull(m) as u16;
                let hi = self.pull(m) as u16;
                self.r.pc = lo | hi << 8;
            }
            0x00 => {
                let ret = self.r.pc.wrapping_add(1);
                self.push(m, (ret >> 8) as u8);
                self.push(m, ret as u8);
                let p = self.r.p | B | U;
                self.push(m, p);
                self.r.p |= I;
                let lo = m.read(0xFFFE, t) as u16;
                self.r.pc = lo | (m.read(0xFFFF, t) as u16) << 8;
            }
            // stack and flags
            0x48 => { let a = self.r.a; self.push(m, a); }
            0x08 => { let p = self.r.p | B | U; self.push(m, p); }
            0x68 => { let v = self.pull(m); self.r.a = v; self.nz(v); }
            0x28 => { let p = self.pull(m); self.r.p = (p & !B) | U; }
            0x18 => self.r.p &= !C,
            0x38 => self.r.p |= C,
            0x58 => self.r.p &= !I,
            0x78 => self.r.p |= I,
            0xB8 => self.r.p &= !V,
            0xD8 => self.r.p &= !D,
            0xF8 => self.r.p |= D,
            0xEA | 0x1A | 0x3A | 0x5A | 0x7A | 0xDA | 0xFA => {}
            // unofficial NOPs with operands (the reads happen, so a page crossing costs its cycle)
            0x80 | 0x82 | 0x89 | 0xC2 | 0xE2 | 0x04 | 0x44 | 0x64 | 0x14 | 0x34 | 0x54 | 0x74 | 0xD4 | 0xF4 | 0x0C
            | 0x1C | 0x3C | 0x5C | 0x7C | 0xDC | 0xFC => {}
            // unofficial read-modify-write combinations
            0x07 | 0x17 | 0x0F | 0x1F | 0x1B | 0x03 | 0x13 => { let v = rd!(); let r = self.asl(v); wr!(r); self.r.a |= r; self.nz(self.r.a); }
            0x27 | 0x37 | 0x2F | 0x3F | 0x3B | 0x23 | 0x33 => { let v = rd!(); let r = self.rol(v); wr!(r); self.r.a &= r; self.nz(self.r.a); }
            0x47 | 0x57 | 0x4F | 0x5F | 0x5B | 0x43 | 0x53 => { let v = rd!(); let r = self.lsr(v); wr!(r); self.r.a ^= r; self.nz(self.r.a); }
            0x67 | 0x77 | 0x6F | 0x7F | 0x7B | 0x63 | 0x73 => { let v = rd!(); let r = self.ror(v); wr!(r); self.adc(r); }
            0x87 | 0x97 | 0x8F | 0x83 => wr!(self.r.a & self.r.x),
            0xA7 | 0xB7 | 0xAF | 0xBF | 0xA3 | 0xB3 => { let v = rd!(); self.r.a = v; self.r.x = v; self.nz(v); }
            0xC7 | 0xD7 | 0xCF | 0xDF | 0xDB | 0xC3 | 0xD3 => { let v = rd!().wrapping_sub(1); wr!(v); self.cmp(self.r.a, v); }
            0xE7 | 0xF7 | 0xEF | 0xFF | 0xFB | 0xE3 | 0xF3 => { let v = rd!().wrapping_add(1); wr!(v); self.adc(!v); }
            0x0B | 0x2B => { let v = rd!(); self.r.a &= v; self.nz(self.r.a); self.r.p = (self.r.p & !C) | (self.r.a >> 7); }
            0x4B => { let v = rd!(); self.r.a &= v; self.r.a = self.lsr(self.r.a); }
            0x6B => {
                let v = rd!();
                let a = self.r.a & v;
                let r = (a >> 1) | ((self.r.p & C) << 7);
                self.r.a = r;
                self.nz(r);
                let c = (r >> 6) & 1;
                let o = ((r >> 6) ^ (r >> 5)) & 1;
                self.r.p = (self.r.p & !(C | V)) | c | (o << 6);
            }
            0xCB => {
                let v = rd!();
                let ax = self.r.a & self.r.x;
                self.r.p = (self.r.p & !C) | if ax >= v { C } else { 0 };
                self.r.x = ax.wrapping_sub(v);
                self.nz(self.r.x);
            }
            // unstable ones, as commonly approximated
            0x8B => { let v = rd!(); self.r.a = (self.r.a | 0xEE) & self.r.x & v; self.nz(self.r.a); }
            0xAB => { let v = rd!(); self.r.a = (self.r.a | 0xEE) & v; self.r.x = self.r.a; self.nz(self.r.a); }
            0xBB => { let v = rd!() & self.r.s; self.r.a = v; self.r.x = v; self.r.s = v; self.nz(v); }
            0x9B => { self.r.s = self.r.a & self.r.x; wr!(self.r.s & ((ea >> 8) as u8).wrapping_add(1)); }
            0x9C => wr!(self.r.y & ((ea >> 8) as u8).wrapping_add(1)),
            0x9E => wr!(self.r.x & ((ea >> 8) as u8).wrapping_add(1)),
            0x93 | 0x9F => wr!(self.r.a & self.r.x & ((ea >> 8) as u8).wrapping_add(1)),
            // JAM: the routine can't go on; treat it as returned
            _ => self.r.pc = SENTINEL,
        }
    }
}

const AM_IMP: u8 = 0;
const AM_IMM: u8 = 1;
const AM_ZP: u8 = 2;
const AM_ZPX: u8 = 3;
const AM_ZPY: u8 = 4;
const AM_ABS: u8 = 5;
const AM_ABX: u8 = 6;
const AM_ABY: u8 = 7;
const AM_IZX: u8 = 8;
const AM_IZY: u8 = 9;
const AM_REL: u8 = 10;

/// Addressing mode per opcode (JMP (ind) is ABS here: its pointer is the operand).
const ADDR: [u8; 256] = {
    const P: u8 = AM_IMP;
    const M: u8 = AM_IMM;
    const Z: u8 = AM_ZP;
    const ZX: u8 = AM_ZPX;
    const ZY: u8 = AM_ZPY;
    const A: u8 = AM_ABS;
    const AX: u8 = AM_ABX;
    const AY: u8 = AM_ABY;
    const IX: u8 = AM_IZX;
    const IY: u8 = AM_IZY;
    const R: u8 = AM_REL;
    [
        P, IX, P, IX, Z, Z, Z, Z, P, M, P, M, A, A, A, A, // 0
        R, IY, P, IY, ZX, ZX, ZX, ZX, P, AY, P, AY, AX, AX, AX, AX, // 1
        A, IX, P, IX, Z, Z, Z, Z, P, M, P, M, A, A, A, A, // 2
        R, IY, P, IY, ZX, ZX, ZX, ZX, P, AY, P, AY, AX, AX, AX, AX, // 3
        P, IX, P, IX, Z, Z, Z, Z, P, M, P, M, A, A, A, A, // 4
        R, IY, P, IY, ZX, ZX, ZX, ZX, P, AY, P, AY, AX, AX, AX, AX, // 5
        P, IX, P, IX, Z, Z, Z, Z, P, M, P, M, A, A, A, A, // 6
        R, IY, P, IY, ZX, ZX, ZX, ZX, P, AY, P, AY, AX, AX, AX, AX, // 7
        M, IX, M, IX, Z, Z, Z, Z, P, M, P, M, A, A, A, A, // 8
        R, IY, P, IY, ZX, ZX, ZY, ZY, P, AY, P, AY, AX, AX, AY, AY, // 9
        M, IX, M, IX, Z, Z, Z, Z, P, M, P, M, A, A, A, A, // A
        R, IY, P, IY, ZX, ZX, ZY, ZY, P, AY, P, AY, AX, AX, AY, AY, // B
        M, IX, M, IX, Z, Z, Z, Z, P, M, P, M, A, A, A, A, // C
        R, IY, P, IY, ZX, ZX, ZX, ZX, P, AY, P, AY, AX, AX, AX, AX, // D
        M, IX, M, IX, Z, Z, Z, Z, P, M, P, M, A, A, A, A, // E
        R, IY, P, IY, ZX, ZX, ZX, ZX, P, AY, P, AY, AX, AX, AX, AX, // F
    ]
};

/// Opcodes whose indexed read costs a cycle more when it crosses a page (reads only; writes and RMW always pay).
const PENALTY: [bool; 256] = {
    let mut t = [false; 256];
    let ops: [u8; 32] = [
        0x7D, 0x79, 0x71, 0x3D, 0x39, 0x31, 0xDD, 0xD9, 0xD1, 0x5D, 0x59, 0x51, 0xBD, 0xB9, 0xB1, 0xBE, 0xBC, 0x1D, 0x19,
        0x11, 0xFD, 0xF9, 0xF1, 0xBF, 0xB3, 0xBB, 0x1C, 0x3C, 0x5C, 0x7C, 0xDC, 0xFC,
    ];
    let mut i = 0;
    while i < ops.len() { t[ops[i] as usize] = true; i += 1; }
    t
};

#[cfg(test)]
mod tests {
    use super::*;

    struct Ram([u8; 65536]);
    impl Bus for Ram {
        fn read(&mut self, a: u16, _: u64) -> u8 { self.0[a as usize] }
        fn write(&mut self, a: u16, v: u8, _: u64) { self.0[a as usize] = v; }
    }

    fn run(code: &[u8]) -> (Cpu, Ram) {
        let mut m = Ram([0; 65536]);
        m.0[0x8000..0x8000 + code.len()].copy_from_slice(code);
        let mut c = Cpu::new();
        c.call(&mut m, 0x8000);
        c.run(&mut m, 100_000);
        (c, m)
    }

    #[test]
    fn arithmetic_flags() {
        // LDA #$50; CLC; ADC #$50 -> $A0, V set, C clear; SEC; SBC #$F0 -> $B0, C clear; RTS
        let (c, _) = run(&[0xA9, 0x50, 0x18, 0x69, 0x50, 0x38, 0xE9, 0xF0, 0x60]);
        assert_eq!(c.r.a, 0xB0);
        assert_eq!(c.r.p & C, 0);
        // decimal mode has no effect: SED; CLC; LDA #$09; ADC #$01 -> $0A
        let (c, _) = run(&[0xF8, 0x18, 0xA9, 0x09, 0x69, 0x01, 0x60]);
        assert_eq!(c.r.a, 0x0A);
    }

    #[test]
    fn indirect_jump_page_bug_and_unofficial() {
        // JMP ($10FF) reads $10FF and $1000
        let mut m = Ram([0; 65536]);
        m.0[0x10FF] = 0x34;
        m.0[0x1000] = 0x90;
        m.0[0x1100] = 0x12;
        m.0[0x9034] = 0x60; // RTS
        m.0[0x8000..0x8003].copy_from_slice(&[0x6C, 0xFF, 0x10]);
        let mut c = Cpu::new();
        c.call(&mut m, 0x8000);
        assert!(c.run(&mut m, 1000));
        // LAX $20 / DCP $21 / ISC $22 / AXS #2
        let (c, m) = run(&[0xA7, 0x20, 0xC7, 0x21, 0xE7, 0x22, 0xA2, 0x07, 0xA9, 0x0F, 0xCB, 0x02, 0x60]);
        assert_eq!(c.r.x, 0x05);
        assert_eq!(m.0[0x21], 0xFF);
        assert_eq!(m.0[0x22], 0x01);
    }

    #[test]
    fn cycle_counts() {
        // LDA $80FF,X with X=1 crosses a page: 2 (LDX) + 5 + 6 (RTS) ; plus the branch costs
        let (c, _) = run(&[0xA2, 0x01, 0xBD, 0xFF, 0x80, 0x60]);
        assert_eq!(c.cycles, 2 + 5 + 6);
        // a taken branch to the same page: 3
        let (c, _) = run(&[0x18, 0x90, 0x00, 0x60]);
        assert_eq!(c.cycles, 2 + 3 + 6);
    }

    #[test]
    fn jam_ends_the_routine() {
        let (c, _) = run(&[0xEA, 0x02, 0xEA]);
        assert_eq!(c.r.pc, SENTINEL);
    }
}
