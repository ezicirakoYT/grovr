//! The ARM7TDMI (ARMv4T): both instruction sets, every addressing mode, the banked registers of the six modes, and
//! the quirks code can meet (unaligned loads rotate, an empty register list moves r15 and 64 bytes, STM of the base
//! stores the old or the new base by its place in the list, LDR / POP to the PC stay in their state).
//!
//! Executed one instruction at a time without a pipeline: during an instruction r15 reads as its address + 8 (ARM) or
//! + 4 (Thumb), between instructions it holds the next one's address. Cycles: each memory access costs its region's
//! wait (bus.rs), plus the internal cycles (register shifts, multiplies, loads) and a pipeline refill after a jump.
//! SWI is handled at the instruction (bios.rs: high-level BIOS); IRQs enter through the BIOS vector at $18.
use super::bios;
use super::bus::Bus;

pub const T: u32 = 1 << 5;
pub const I: u32 = 1 << 7;
const NF: u32 = 1 << 31;
const ZF: u32 = 1 << 30;
const CF: u32 = 1 << 29;
const VF: u32 = 1 << 28;

pub const USR: u32 = 0x10;
pub const IRQ: u32 = 0x12;
pub const SVC: u32 = 0x13;
pub const SYS: u32 = 0x1F;

/// Per condition code, the flag combinations (NZCV as a 4-bit index) it passes for.
const COND: [u16; 16] = {
    let mut t = [0u16; 16];
    let mut c = 0;
    while c < 16 {
        let mut f = 0;
        while f < 16 {
            let (n, z, cy, v) = (f & 8 != 0, f & 4 != 0, f & 2 != 0, f & 1 != 0);
            let pass = match c {
                0 => z,
                1 => !z,
                2 => cy,
                3 => !cy,
                4 => n,
                5 => !n,
                6 => v,
                7 => !v,
                8 => cy && !z,
                9 => !cy || z,
                10 => n == v,
                11 => n != v,
                12 => !z && n == v,
                13 => z || n != v,
                14 => true,
                _ => false,
            };
            if pass { t[c] |= 1 << f; }
            f += 1;
        }
        c += 1;
    }
    t
};

/// The register bank a mode uses: 0 user/system, 1 FIQ, 2 IRQ, 3 supervisor, 4 abort, 5 undefined.
fn bank(mode: u32) -> usize {
    match mode & 0x1F { 0x11 => 1, 0x12 => 2, 0x13 => 3, 0x17 => 4, 0x1B => 5, _ => 0 }
}

pub struct Cpu {
    pub r: [u32; 16],
    pub cpsr: u32,
    pub spsr: u32,
    /// r13 / r14 and SPSR of the banks not current.
    sp_lr: [[u32; 2]; 6],
    spsrs: [u32; 6],
    /// r8-r12 of user mode while in FIQ mode, and FIQ's while not.
    hi_other: [u32; 5],
    /// The instruction just run wrote the PC.
    jumped: bool,
    /// An IntrWait in progress (the IRQ flags it waits for): its SWI runs again after each interrupt.
    pub wait: Option<u16>,
}

impl Cpu {
    /// The CPU as the BIOS hands over to a game: system mode, ARM state, the BIOS's stacks, at `entry`.
    pub fn new(entry: u32) -> Cpu {
        let mut c = Cpu { r: [0; 16], cpsr: SYS, spsr: 0, sp_lr: [[0; 2]; 6], spsrs: [0; 6], hi_other: [0; 5], jumped: false, wait: None };
        c.sp_lr[bank(IRQ)][0] = 0x0300_7FA0;
        c.sp_lr[bank(SVC)][0] = 0x0300_7FE0;
        c.r[13] = 0x0300_7F00;
        c.r[15] = entry & !3;
        c
    }

    pub fn thumb(&self) -> bool { self.cpsr & T != 0 }

    /// Switches the register bank to `mode`'s (the CPSR's mode bits become `mode`).
    #[inline(never)]
    pub fn set_mode(&mut self, mode: u32) {
        let (old, new) = (bank(self.cpsr), bank(mode));
        self.cpsr = (self.cpsr & !0x1F) | (mode & 0x1F) | 0x10;
        if old == new { return; }
        self.sp_lr[old] = [self.r[13], self.r[14]];
        self.spsrs[old] = self.spsr;
        if old == 1 || new == 1 {
            let mut hi = [0u32; 5];
            hi.copy_from_slice(&self.r[8..13]);
            self.r[8..13].copy_from_slice(&self.hi_other);
            self.hi_other = hi;
        }
        [self.r[13], self.r[14]] = self.sp_lr[new];
        self.spsr = self.spsrs[new];
    }

    fn write_cpsr(&mut self, v: u32) {
        self.set_mode(v & 0x1F);
        self.cpsr = v | 0x10;
    }

    fn has_spsr(&self) -> bool { bank(self.cpsr) != 0 }

    /// A user-bank register, from any mode (LDM / STM with the S bit).
    fn user_reg(&self, i: usize) -> u32 {
        let b = bank(self.cpsr);
        match i {
            8..=12 if b == 1 => self.hi_other[i - 8],
            13 | 14 if b != 0 => self.sp_lr[0][i - 13],
            _ => self.r[i],
        }
    }

    fn set_user_reg(&mut self, i: usize, v: u32) {
        let b = bank(self.cpsr);
        match i {
            8..=12 if b == 1 => self.hi_other[i - 8] = v,
            13 | 14 if b != 0 => self.sp_lr[0][i - 13] = v,
            _ => self.r[i] = v,
        }
    }

    /// Continues at `addr` in the current state (aligned to it).
    pub fn jump(&mut self, addr: u32) {
        self.r[15] = if self.thumb() { addr & !1 } else { addr & !3 };
        self.jumped = true;
    }

    /// Continues at `addr`, Thumb when its bit 0 is set (BX).
    fn jump_x(&mut self, addr: u32) {
        if addr & 1 != 0 { self.cpsr |= T; } else { self.cpsr &= !T; }
        self.jump(addr);
    }

    /// Writes a register; r15 jumps.
    #[inline]
    fn set(&mut self, rd: usize, v: u32) {
        if rd == 15 { self.jump(v); } else { self.r[rd] = v; }
    }

    /// The IRQ exception (taken between instructions): to the BIOS vector, which calls the handler at $03007FFC.
    #[inline(never)]
    pub fn irq(&mut self, bus: &mut Bus) {
        let ret = self.r[15].wrapping_add(4);
        let old = self.cpsr;
        self.set_mode(IRQ);
        self.spsr = old;
        self.r[14] = ret;
        self.cpsr = (self.cpsr & !T) | I;
        self.r[15] = 0x18;
        bus.now += 3;
    }

    #[inline]
    pub fn step(&mut self, bus: &mut Bus) {
        if self.cpsr & T != 0 { self.step_thumb(bus) } else { self.step_arm(bus) }
    }

    // ---- flags and ALU ----

    #[inline]
    fn carry(&self) -> u32 { (self.cpsr >> 29) & 1 }

    #[inline]
    fn set_nz(&mut self, v: u32) { self.cpsr = (self.cpsr & !(NF | ZF)) | (v & NF) | if v == 0 { ZF } else { 0 }; }

    #[inline]
    fn set_c(&mut self, c: u32) { self.cpsr = (self.cpsr & !CF) | ((c & 1) << 29); }

    /// a + b + carry, with NZCV when `s` (subtractions pass !b and the inverted borrow).
    #[inline]
    fn add(&mut self, a: u32, b: u32, c: u32, s: bool) -> u32 {
        let w = a as u64 + b as u64 + c as u64;
        let r = w as u32;
        if s {
            let v = (!(a ^ b) & (a ^ r)) >> 31;
            self.cpsr = (self.cpsr & !(NF | ZF | CF | VF)) | (r & NF) | if r == 0 { ZF } else { 0 } | ((w >> 32) as u32) << 29 | v << 28;
        }
        r
    }

    /// A shift by an immediate amount (0 meaning LSR / ASR #32 and RRX): (value, carry out).
    #[inline]
    fn shift_imm(&self, ty: u32, v: u32, n: u32) -> (u32, u32) {
        match ty {
            0 => if n == 0 { (v, self.carry()) } else { (v << n, (v >> (32 - n)) & 1) },
            1 => if n == 0 { (0, v >> 31) } else { (v >> n, (v >> (n - 1)) & 1) },
            2 => if n == 0 { (((v as i32) >> 31) as u32, v >> 31) } else { (((v as i32) >> n) as u32, (v >> (n - 1)) & 1) },
            _ => if n == 0 { ((self.carry() << 31) | (v >> 1), v & 1) } else { (v.rotate_right(n), (v >> (n - 1)) & 1) },
        }
    }

    /// A shift by a register's bottom byte: (value, carry out).
    #[inline]
    fn shift_reg(&self, ty: u32, v: u32, n: u32) -> (u32, u32) {
        if n == 0 { return (v, self.carry()); }
        match ty {
            0 => if n < 32 { (v << n, (v >> (32 - n)) & 1) } else if n == 32 { (0, v & 1) } else { (0, 0) },
            1 => if n < 32 { (v >> n, (v >> (n - 1)) & 1) } else if n == 32 { (0, v >> 31) } else { (0, 0) },
            2 => if n < 32 { (((v as i32) >> n) as u32, (v >> (n - 1)) & 1) } else { (((v as i32) >> 31) as u32, v >> 31) },
            _ => { let k = n & 31; if k == 0 { (v, v >> 31) } else { (v.rotate_right(k), (v >> (k - 1)) & 1) } }
        }
    }

    /// The internal cycles of a multiply by `m` (1-4: how many of its top bytes aren't all sign).
    fn mul_cycles(m: u32, signed: bool) -> u64 {
        let ok = |mask: u32| { let t = m & mask; t == 0 || (signed && t == mask) };
        if ok(0xFFFF_FF00) { 1 } else if ok(0xFFFF_0000) { 2 } else if ok(0xFF00_0000) { 3 } else { 4 }
    }

    // ---- ARM ----

    fn step_arm(&mut self, bus: &mut Bus) {
        let pc = self.r[15];
        let op = bus.fetch32(pc);
        self.r[15] = pc.wrapping_add(8);
        if COND[(op >> 28) as usize] >> (self.cpsr >> 28) & 1 != 0 { self.arm(bus, op, pc); }
        if self.jumped {
            self.jumped = false;
            bus.refill(self.r[15], self.cpsr & T != 0);
        } else {
            self.r[15] = pc.wrapping_add(4);
        }
    }

    fn arm(&mut self, bus: &mut Bus, op: u32, pc: u32) {
        match (op >> 25) & 7 {
            0 => {
                if op & 0x0FFF_FFF0 == 0x012F_FF10 {
                    let v = self.r[(op & 15) as usize];
                    self.jump_x(v);
                } else if op & 0x90 == 0x90 {
                    if op & 0x60 == 0 {
                        if op & 0x0FC0_0000 == 0 { self.mul(bus, op) } else if op & 0x0F80_0000 == 0x0080_0000 { self.mull(bus, op) } else if op & 0x0FB0_0F00 == 0x0100_0000 { self.swp(bus, op) }
                    } else {
                        self.ldrh(bus, op);
                    }
                } else if op & 0x0190_0000 == 0x0100_0000 {
                    self.psr(op);
                } else {
                    self.data(bus, op);
                }
            }
            1 => if op & 0x0190_0000 == 0x0100_0000 { self.psr(op) } else { self.data(bus, op) },
            2 => self.ldr(bus, op),
            3 => if op & 0x10 == 0 { self.ldr(bus, op) },
            4 => self.ldm(bus, op),
            5 => {
                if op & (1 << 24) != 0 { self.r[14] = pc.wrapping_add(4); }
                let off = ((op << 8) as i32 >> 6) as u32;
                let to = self.r[15].wrapping_add(off);
                self.jump(to);
            }
            6 => {} // coprocessor transfers: none on the GBA
            _ => if op & (1 << 24) != 0 { bios::swi(self, bus, (op >> 16) as u8, pc) },
        }
    }

    /// MRS / MSR.
    #[inline(never)]
    fn psr(&mut self, op: u32) {
        let spsr = op & (1 << 22) != 0;
        if op & (1 << 21) == 0 {
            if op & 0x000F_0000 == 0x000F_0000 {
                let v = if spsr { if self.has_spsr() { self.spsr } else { self.cpsr } } else { self.cpsr };
                self.r[((op >> 12) & 15) as usize] = v;
            }
            return;
        }
        let v = if op & (1 << 25) != 0 { (op & 0xFF).rotate_right((op >> 7) & 0x1E) } else { self.r[(op & 15) as usize] };
        let mut mask = 0;
        for (bit, m) in [(16, 0xFFu32), (17, 0xFF00), (18, 0xFF_0000), (19, 0xFF00_0000)] {
            if op & (1 << bit) != 0 { mask |= m; }
        }
        if spsr {
            if self.has_spsr() { self.spsr = (self.spsr & !mask) | (v & mask); }
        } else {
            if self.cpsr & 0x1F == USR { mask &= 0xFF00_0000; }
            // the T bit isn't MSR's to change
            let n = ((self.cpsr & !mask) | (v & mask) & !T) | (self.cpsr & T);
            self.write_cpsr(n);
        }
    }

    fn data(&mut self, bus: &mut Bus, op: u32) {
        let s = op & (1 << 20) != 0;
        let opc = (op >> 21) & 15;
        let rn = ((op >> 16) & 15) as usize;
        let rd = ((op >> 12) & 15) as usize;
        let mut a = self.r[rn];
        let (b, sc) = if op & (1 << 25) != 0 {
            let rot = (op >> 7) & 0x1E;
            let v = (op & 0xFF).rotate_right(rot);
            (v, if rot == 0 { self.carry() } else { v >> 31 })
        } else {
            let rm = (op & 15) as usize;
            let ty = (op >> 5) & 3;
            if op & 0x10 != 0 {
                // a register-specified shift: one more cycle, and r15 reads 4 further on
                bus.now += 1;
                if rn == 15 { a = a.wrapping_add(4); }
                let v = if rm == 15 { self.r[15].wrapping_add(4) } else { self.r[rm] };
                self.shift_reg(ty, v, self.r[((op >> 8) & 15) as usize] & 0xFF)
            } else {
                self.shift_imm(ty, self.r[rm], (op >> 7) & 31)
            }
        };
        // with rd = r15 the S bit restores the CPSR instead of setting flags
        let fl = s && rd != 15;
        let c = self.carry();
        let r = match opc {
            0 | 8 => a & b,
            1 | 9 => a ^ b,
            2 | 10 => self.add(a, !b, 1, fl),
            3 => self.add(b, !a, 1, fl),
            4 | 11 => self.add(a, b, 0, fl),
            5 => self.add(a, b, c, fl),
            6 => self.add(a, !b, c, fl),
            7 => self.add(b, !a, c, fl),
            12 => a | b,
            13 => b,
            14 => a & !b,
            _ => !b,
        };
        if fl && !matches!(opc, 2..=7 | 10 | 11) {
            self.set_nz(r);
            self.set_c(sc);
        }
        if (8..=11).contains(&opc) { return; }
        if rd == 15 {
            if s && self.has_spsr() { let v = self.spsr; self.write_cpsr(v); }
            self.jump(r);
        } else {
            self.r[rd] = r;
        }
    }

    fn mul(&mut self, bus: &mut Bus, op: u32) {
        let rd = ((op >> 16) & 15) as usize;
        let (rm, rs) = (self.r[(op & 15) as usize], self.r[((op >> 8) & 15) as usize]);
        let mut v = rm.wrapping_mul(rs);
        bus.now += Self::mul_cycles(rs, true);
        if op & (1 << 21) != 0 {
            v = v.wrapping_add(self.r[((op >> 12) & 15) as usize]);
            bus.now += 1;
        }
        if op & (1 << 20) != 0 { self.set_nz(v); }
        self.set(rd, v);
    }

    fn mull(&mut self, bus: &mut Bus, op: u32) {
        let (hi, lo) = (((op >> 16) & 15) as usize, ((op >> 12) & 15) as usize);
        let (rm, rs) = (self.r[(op & 15) as usize], self.r[((op >> 8) & 15) as usize]);
        let signed = op & (1 << 22) != 0;
        let mut v = if signed { ((rm as i32 as i64) * (rs as i32 as i64)) as u64 } else { rm as u64 * rs as u64 };
        bus.now += Self::mul_cycles(rs, signed) + 1;
        if op & (1 << 21) != 0 {
            v = v.wrapping_add(((self.r[hi] as u64) << 32) | self.r[lo] as u64);
            bus.now += 1;
        }
        if op & (1 << 20) != 0 {
            self.cpsr = (self.cpsr & !(NF | ZF)) | ((v >> 32) as u32 & NF) | if v == 0 { ZF } else { 0 };
        }
        self.r[lo] = v as u32;
        self.r[hi] = (v >> 32) as u32;
    }

    #[inline(never)]
    fn swp(&mut self, bus: &mut Bus, op: u32) {
        let addr = self.r[((op >> 16) & 15) as usize];
        let src = self.r[(op & 15) as usize];
        let rd = ((op >> 12) & 15) as usize;
        let v = if op & (1 << 22) != 0 {
            let v = bus.read8(addr) as u32;
            bus.write8(addr, src as u8);
            v
        } else {
            let v = bus.read32(addr).rotate_right((addr & 3) * 8);
            bus.write32(addr, src);
            v
        };
        bus.now += 1;
        self.set(rd, v);
    }

    /// LDR / STR (word and byte).
    fn ldr(&mut self, bus: &mut Bus, op: u32) {
        let rn = ((op >> 16) & 15) as usize;
        let rd = ((op >> 12) & 15) as usize;
        let off = if op & (1 << 25) != 0 { self.shift_imm((op >> 5) & 3, self.r[(op & 15) as usize], (op >> 7) & 31).0 } else { op & 0xFFF };
        let base = self.r[rn];
        let moved = if op & (1 << 23) != 0 { base.wrapping_add(off) } else { base.wrapping_sub(off) };
        let pre = op & (1 << 24) != 0;
        let addr = if pre { moved } else { base };
        let back = !pre || op & (1 << 21) != 0;
        if op & (1 << 20) != 0 {
            let v = if op & (1 << 22) != 0 { bus.read8(addr) as u32 } else { bus.read32(addr).rotate_right((addr & 3) * 8) };
            bus.now += 1;
            if back { self.set(rn, moved); }
            self.set(rd, v);
        } else {
            let v = if rd == 15 { self.r[15].wrapping_add(4) } else { self.r[rd] };
            if op & (1 << 22) != 0 { bus.write8(addr, v as u8); } else { bus.write32(addr, v); }
            if back { self.set(rn, moved); }
        }
    }

    /// LDRH / STRH / LDRSB / LDRSH.
    fn ldrh(&mut self, bus: &mut Bus, op: u32) {
        let rn = ((op >> 16) & 15) as usize;
        let rd = ((op >> 12) & 15) as usize;
        let off = if op & (1 << 22) != 0 { ((op >> 4) & 0xF0) | (op & 15) } else { self.r[(op & 15) as usize] };
        let base = self.r[rn];
        let moved = if op & (1 << 23) != 0 { base.wrapping_add(off) } else { base.wrapping_sub(off) };
        let pre = op & (1 << 24) != 0;
        let addr = if pre { moved } else { base };
        let back = !pre || op & (1 << 21) != 0;
        let sh = (op >> 5) & 3;
        if op & (1 << 20) != 0 {
            let v = load_half(bus, addr, sh);
            bus.now += 1;
            if back { self.set(rn, moved); }
            self.set(rd, v);
        } else if sh == 1 {
            let v = if rd == 15 { self.r[15].wrapping_add(4) } else { self.r[rd] };
            bus.write16(addr, v as u16);
            if back { self.set(rn, moved); }
        }
    }

    /// LDM / STM.
    #[inline(never)]
    fn ldm(&mut self, bus: &mut Bus, op: u32) {
        let rn = ((op >> 16) & 15) as usize;
        let mut list = op & 0xFFFF;
        let (pre, up, s, wb, load) = (op & (1 << 24) != 0, op & (1 << 23) != 0, op & (1 << 22) != 0, op & (1 << 21) != 0, op & (1 << 20) != 0);
        // an empty list moves r15, and the base by 64 bytes
        let size = if list == 0 { list = 0x8000; 0x40 } else { 4 * list.count_ones() };
        let base = self.r[rn];
        let new = if up { base.wrapping_add(size) } else { base.wrapping_sub(size) };
        let mut addr = match (pre, up) { (false, true) => base, (true, true) => base.wrapping_add(4), (false, false) => base.wrapping_sub(size).wrapping_add(4), (true, false) => base.wrapping_sub(size) };
        let user = s && !(load && list & 0x8000 != 0);
        if load {
            if wb && list & (1 << rn) == 0 { self.r[rn] = new; }
            for i in 0..16 {
                if list & (1 << i) == 0 { continue; }
                let v = bus.read32(addr);
                addr = addr.wrapping_add(4);
                if i == 15 {
                    if s && self.has_spsr() { let p = self.spsr; self.write_cpsr(p); }
                    self.jump(v);
                } else if user {
                    self.set_user_reg(i, v);
                } else {
                    self.r[i] = v;
                }
            }
            bus.now += 1;
        } else {
            let first = list.trailing_zeros() as usize;
            for i in 0..16 {
                if list & (1 << i) == 0 { continue; }
                let v = if i == 15 { self.r[15].wrapping_add(4) } else if i == rn && i != first && wb { new } else if user { self.user_reg(i) } else { self.r[i] };
                bus.write32(addr, v);
                addr = addr.wrapping_add(4);
            }
            if wb { self.r[rn] = new; }
        }
    }

    // ---- Thumb ----

    fn step_thumb(&mut self, bus: &mut Bus) {
        let pc = self.r[15];
        let op = bus.fetch16(pc) as u32;
        self.r[15] = pc.wrapping_add(4);
        self.thumb_op(bus, op, pc);
        if self.jumped {
            self.jumped = false;
            bus.refill(self.r[15], self.cpsr & T != 0);
        } else {
            self.r[15] = pc.wrapping_add(2);
        }
    }

    fn thumb_op(&mut self, bus: &mut Bus, op: u32, pc: u32) {
        let lo = |n: u32| ((op >> n) & 7) as usize;
        match op >> 11 {
            0..=2 => {
                let (v, c) = self.shift_imm(op >> 11, self.r[lo(3)], (op >> 6) & 31);
                self.r[lo(0)] = v;
                self.set_nz(v);
                self.set_c(c);
            }
            3 => {
                let a = self.r[lo(3)];
                let b = if op & 0x400 != 0 { (op >> 6) & 7 } else { self.r[lo(6)] };
                self.r[lo(0)] = if op & 0x200 != 0 { self.add(a, !b, 1, true) } else { self.add(a, b, 0, true) };
            }
            4..=7 => {
                let rd = lo(8);
                let imm = op & 0xFF;
                match (op >> 11) & 3 {
                    0 => { self.r[rd] = imm; self.set_nz(imm); }
                    1 => { self.add(self.r[rd], !imm, 1, true); }
                    2 => self.r[rd] = self.add(self.r[rd], imm, 0, true),
                    _ => self.r[rd] = self.add(self.r[rd], !imm, 1, true),
                }
            }
            8 => if op & 0x400 == 0 { self.thumb_alu(bus, op) } else { self.thumb_hi(op) },
            9 => {
                let addr = (self.r[15] & !3).wrapping_add((op & 0xFF) * 4);
                self.r[lo(8)] = bus.read32(addr);
                bus.now += 1;
            }
            10 | 11 => {
                let addr = self.r[lo(3)].wrapping_add(self.r[lo(6)]);
                let rd = lo(0);
                if op & 0x200 == 0 {
                    match (op >> 10) & 3 {
                        0 => bus.write32(addr, self.r[rd]),
                        1 => bus.write8(addr, self.r[rd] as u8),
                        2 => { self.r[rd] = bus.read32(addr).rotate_right((addr & 3) * 8); bus.now += 1; }
                        _ => { self.r[rd] = bus.read8(addr) as u32; bus.now += 1; }
                    }
                } else {
                    // bit 11 H, bit 10 S: STRH, LDSB, LDRH, LDSH
                    match (op >> 10) & 3 {
                        0 => bus.write16(addr, self.r[rd] as u16),
                        1 => { self.r[rd] = load_half(bus, addr, 2); bus.now += 1; }
                        2 => { self.r[rd] = load_half(bus, addr, 1); bus.now += 1; }
                        _ => { self.r[rd] = load_half(bus, addr, 3); bus.now += 1; }
                    }
                }
            }
            12..=15 => {
                let byte = op & 0x1000 != 0;
                let off = (op >> 6) & 31;
                let addr = self.r[lo(3)].wrapping_add(if byte { off } else { off * 4 });
                let rd = lo(0);
                match (byte, op & 0x800 != 0) {
                    (false, false) => bus.write32(addr, self.r[rd]),
                    (false, true) => { self.r[rd] = bus.read32(addr).rotate_right((addr & 3) * 8); bus.now += 1; }
                    (true, false) => bus.write8(addr, self.r[rd] as u8),
                    (true, true) => { self.r[rd] = bus.read8(addr) as u32; bus.now += 1; }
                }
            }
            16 | 17 => {
                let addr = self.r[lo(3)].wrapping_add(((op >> 6) & 31) * 2);
                if op & 0x800 != 0 { self.r[lo(0)] = load_half(bus, addr, 1); bus.now += 1; } else { bus.write16(addr, self.r[lo(0)] as u16); }
            }
            18 | 19 => {
                let addr = self.r[13].wrapping_add((op & 0xFF) * 4);
                if op & 0x800 != 0 { self.r[lo(8)] = bus.read32(addr).rotate_right((addr & 3) * 8); bus.now += 1; } else { bus.write32(addr, self.r[lo(8)]); }
            }
            20 | 21 => {
                let base = if op & 0x800 != 0 { self.r[13] } else { self.r[15] & !3 };
                self.r[lo(8)] = base.wrapping_add((op & 0xFF) * 4);
            }
            22 | 23 => {
                if op & 0x0F00 == 0 {
                    let off = (op & 0x7F) * 4;
                    self.r[13] = if op & 0x80 != 0 { self.r[13].wrapping_sub(off) } else { self.r[13].wrapping_add(off) };
                } else if op & 0x0600 == 0x0400 {
                    self.push_pop(bus, op);
                }
            }
            24 | 25 => self.thumb_ldm(bus, op),
            26 | 27 => {
                let cond = (op >> 8) & 15;
                if cond == 15 {
                    bios::swi(self, bus, op as u8, pc);
                } else if cond != 14 && COND[cond as usize] >> (self.cpsr >> 28) & 1 != 0 {
                    let to = self.r[15].wrapping_add(((op as u8 as i8 as i32) << 1) as u32);
                    self.jump(to);
                }
            }
            28 => {
                let to = self.r[15].wrapping_add((((op << 21) as i32) >> 20) as u32);
                self.jump(to);
            }
            29 => {} // BLX (ARMv5): undefined here
            30 => self.r[14] = self.r[15].wrapping_add((((op << 21) as i32) >> 9) as u32),
            _ => {
                let to = self.r[14].wrapping_add((op & 0x7FF) << 1);
                self.r[14] = pc.wrapping_add(2) | 1;
                self.jump(to);
            }
        }
    }

    fn thumb_alu(&mut self, bus: &mut Bus, op: u32) {
        let rd = (op & 7) as usize;
        let (a, b) = (self.r[rd], self.r[((op >> 3) & 7) as usize]);
        let c = self.carry();
        let r = match (op >> 6) & 15 {
            0 => a & b,
            1 => a ^ b,
            2..=4 | 7 => {
                bus.now += 1;
                let ty = match (op >> 6) & 15 { 2 => 0, 3 => 1, 4 => 2, _ => 3 };
                let (v, sc) = self.shift_reg(ty, a, b & 0xFF);
                self.set_c(sc);
                v
            }
            5 => { let v = self.add(a, b, c, true); self.r[rd] = v; return; }
            6 => { let v = self.add(a, !b, c, true); self.r[rd] = v; return; }
            8 => { self.set_nz(a & b); return; }
            9 => { let v = self.add(0, !b, 1, true); self.r[rd] = v; return; }
            10 => { self.add(a, !b, 1, true); return; }
            11 => { self.add(a, b, 0, true); return; }
            12 => a | b,
            13 => { bus.now += Self::mul_cycles(a, true); a.wrapping_mul(b) }
            14 => a & !b,
            _ => !b,
        };
        self.r[rd] = r;
        self.set_nz(r);
    }

    /// High-register ADD / CMP / MOV and BX.
    fn thumb_hi(&mut self, op: u32) {
        let rd = ((op & 7) | ((op >> 4) & 8)) as usize;
        let v = self.r[((op >> 3) & 15) as usize];
        match (op >> 8) & 3 {
            0 => { let r = self.r[rd].wrapping_add(v); self.set(rd, r); }
            1 => { self.add(self.r[rd], !v, 1, true); }
            2 => self.set(rd, v),
            _ => self.jump_x(v),
        }
    }

    #[inline(never)]
    fn push_pop(&mut self, bus: &mut Bus, op: u32) {
        let list = op & 0xFF;
        let extra = op & 0x100 != 0;
        let n = list.count_ones() + extra as u32;
        if op & 0x800 == 0 {
            let mut addr = self.r[13].wrapping_sub(4 * n);
            self.r[13] = addr;
            for i in 0..8 {
                if list & (1 << i) != 0 { bus.write32(addr, self.r[i]); addr = addr.wrapping_add(4); }
            }
            if extra { bus.write32(addr, self.r[14]); }
        } else {
            let mut addr = self.r[13];
            for i in 0..8 {
                if list & (1 << i) != 0 { self.r[i] = bus.read32(addr); addr = addr.wrapping_add(4); }
            }
            if extra { let v = bus.read32(addr); addr = addr.wrapping_add(4); self.jump(v); }
            self.r[13] = addr;
            bus.now += 1;
        }
    }

    #[inline(never)]
    fn thumb_ldm(&mut self, bus: &mut Bus, op: u32) {
        let rb = ((op >> 8) & 7) as usize;
        let list = op & 0xFF;
        let mut addr = self.r[rb];
        if list == 0 {
            // an empty list moves r15 and the base by 64 bytes
            if op & 0x800 != 0 { let v = bus.read32(addr); self.jump(v); } else { bus.write32(addr, self.r[15].wrapping_add(2)); }
            self.r[rb] = addr.wrapping_add(0x40);
            return;
        }
        let new = addr.wrapping_add(4 * list.count_ones());
        if op & 0x800 != 0 {
            for i in 0..8 {
                if list & (1 << i) != 0 { self.r[i] = bus.read32(addr); addr = addr.wrapping_add(4); }
            }
            if list & (1 << rb) == 0 { self.r[rb] = new; }
            bus.now += 1;
        } else {
            let first = list.trailing_zeros() as usize;
            for i in 0..8 {
                if list & (1 << i) != 0 {
                    let v = if i == rb && i != first { new } else { self.r[i] };
                    bus.write32(addr, v);
                    addr = addr.wrapping_add(4);
                }
            }
            self.r[rb] = new;
        }
    }
}

/// LDRH (sh 1: an odd address rotates), LDRSB (2), LDRSH (3: an odd address loads a signed byte).
fn load_half(bus: &mut Bus, addr: u32, sh: u32) -> u32 {
    match sh {
        1 => (bus.read16(addr) as u32).rotate_right((addr & 1) * 8),
        2 => bus.read8(addr) as i8 as i32 as u32,
        _ => if addr & 1 != 0 { bus.read8(addr) as i8 as i32 as u32 } else { bus.read16(addr) as i16 as i32 as u32 },
    }
}
