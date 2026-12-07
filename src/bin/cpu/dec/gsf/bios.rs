//! The BIOS, without Nintendo's image: a few words of real code for the IRQ path, and the SWI calls done in Rust.
//!
//! IRQ: the vector at $18 branches to $128, which does what the real BIOS does there: push r0-r3, r12, lr, call the
//! game's handler through the pointer at $03007FFC (BX, so ARM or Thumb), pop, `subs pc, lr, #4`.
//!
//! SWIs, handled at the instruction (no supervisor-mode entry; the cycle cost is rough):
//!   $00 SoftReset, $01 RegisterRamReset, $02 Halt, $03 Stop (as Halt), $04 IntrWait, $05 VBlankIntrWait,
//!   $06 Div, $07 DivArm, $08 Sqrt, $09 ArcTan, $0A ArcTan2, $0B CpuSet, $0C CpuFastSet, $0D GetBiosChecksum,
//!   $10 BitUnPack, $11 / $12 LZ77UnComp (WRAM / VRAM), $13 HuffUnComp, $14 / $15 RLUnComp, $16 / $17
//!   Diff8bitUnFilter, $18 Diff16bitUnFilter, $19 SoundBias (set at once, not ramped), $1F MidiKey2Freq.
//! Not handled (they return doing nothing): $0E / $0F the affine-matrix calls (graphics), the BIOS's own sound driver
//! ($1A-$1E, $20-$2A: SoundDriverInit / Main / VSync, MusicPlayer…: a few early games use it instead of their own
//! copy of the m4a engine), $25 MultiBoot and the undocumented ones.
//!
//! IntrWait waits as the BIOS does: with IME set, halted until the game's handler has set one of the flags waited for
//! in $03007FF8. The SWI instruction runs again after each interrupt (the CPU remembers it's waiting, so it doesn't
//! discard the flags again) until they're set.
use super::arm::{Cpu, IRQ, SVC, SYS};
use super::bus::Bus;

/// The BIOS area: the IRQ vector and the IRQ dispatcher at $128 (ARM), the rest zero.
pub fn image() -> Vec<u8> {
    let mut b = vec![0u8; 0x4000];
    let mut put = |at: usize, ops: &[u32]| for (i, op) in ops.iter().enumerate() { b[at + 4 * i..at + 4 * i + 4].copy_from_slice(&op.to_le_bytes()); };
    put(0x00, &[0xEAFF_FFFE]); // reset: b .
    put(0x08, &[0xE1B0_F00E]); // swi: movs pc, lr (never reached: SWIs are handled at the instruction)
    put(0x18, &[0xEA00_0042]); // irq: b $128
    put(0x128, &[
        0xE92D_500F, // stmfd sp!, {r0-r3, r12, lr}
        0xE3A0_0301, // mov r0, #$04000000
        0xE28F_E000, // add lr, pc, #0
        0xE510_F004, // ldr pc, [r0, #-4]
        0xE8BD_500F, // ldmfd sp!, {r0-r3, r12, lr}
        0xE25E_F004, // subs pc, lr, #4
    ]);
    b
}

const INTR_CHECK: u32 = 0x0300_7FF8;

#[inline(never)]
pub fn swi(cpu: &mut Cpu, bus: &mut Bus, n: u8, at: u32) {
    bus.now += 12;
    let r = &mut cpu.r;
    match n {
        0x00 => soft_reset(cpu, bus),
        0x01 => bus.ram_reset(r[0]),
        0x02 | 0x03 => bus.halted = true,
        0x04 | 0x05 => intr_wait(cpu, bus, n, at),
        0x06 => div(r, r[0] as i32, r[1] as i32),
        0x07 => div(r, r[1] as i32, r[0] as i32),
        0x08 => { r[0] = isqrt(r[0]); bus.now += 30; }
        0x09 => { let (v, a, b) = arctan(r[0] as i32); r[0] = v as u32; r[1] = a as u32; r[3] = b as u32; }
        0x0A => { r[0] = arctan2(r[0] as i16 as i32, r[1] as i16 as i32) as u16 as u32; }
        0x0B => cpu_set(bus, r[0], r[1], r[2]),
        0x0C => cpu_fast_set(bus, r[0], r[1], r[2]),
        0x0D => r[0] = 0xBAAE_187F,
        0x10 => bit_unpack(bus, r[0], r[1], r[2]),
        0x11 | 0x12 => { let d = lz77(bus, r[0]); put(bus, r[1], &d, n == 0x12); }
        0x13 => huff(bus, r[0], r[1]),
        0x14 | 0x15 => { let d = rl(bus, r[0]); put(bus, r[1], &d, n == 0x15); }
        0x16 | 0x17 => { let d = diff(bus, r[0], false); put(bus, r[1], &d, n == 0x17); }
        0x18 => { let d = diff(bus, r[0], true); put(bus, r[1], &d, true); }
        0x19 => bus.audio.set_bias_level(r[0] != 0),
        0x1F => midi_key2freq(bus, r),
        _ => {}
    }
    // what a BIOS read from game code sees after an SWI returns
    bus.bios_latch = 0xE3A0_2004;
}

fn soft_reset(cpu: &mut Cpu, bus: &mut Bus) {
    let to_ewram = bus.iwram[0x7FFA] != 0;
    bus.iwram[0x7E00..].fill(0);
    for (mode, sp) in [(SVC, 0x0300_7FE0), (IRQ, 0x0300_7FA0), (SYS, 0x0300_7F00)] {
        cpu.set_mode(mode);
        cpu.r[13] = sp;
        cpu.r[14] = 0;
        cpu.spsr = 0;
    }
    cpu.r[..13].fill(0);
    cpu.cpsr = SYS;
    cpu.wait = None;
    cpu.jump(if to_ewram { 0x0200_0000 } else { 0x0800_0000 });
}

fn intr_wait(cpu: &mut Cpu, bus: &mut Bus, n: u8, at: u32) {
    let mask = if n == 5 { 1 } else { cpu.r[1] as u16 };
    // the first call discards flags already set (r0 = 1; always for VBlankIntrWait); a repeat after an IRQ doesn't
    if cpu.wait.is_none() && (n == 5 || cpu.r[0] != 0) {
        let f = bus.peek16(INTR_CHECK);
        bus.poke16(INTR_CHECK, f & !mask);
    }
    bus.ime = true;
    let f = bus.peek16(INTR_CHECK);
    if f & mask != 0 {
        bus.poke16(INTR_CHECK, f & !mask);
        cpu.wait = None;
        return;
    }
    cpu.wait = Some(mask);
    bus.halted = true;
    cpu.jump(at);
}

fn div(r: &mut [u32; 16], num: i32, den: i32) {
    if den == 0 {
        // the BIOS never returns from this; something finite instead
        r[0] = if num < 0 { -1i32 as u32 } else { 1 };
        r[1] = num as u32;
        r[3] = 1;
        return;
    }
    let q = num.wrapping_div(den);
    r[0] = q as u32;
    r[1] = num.wrapping_rem(den) as u32;
    r[3] = q.unsigned_abs();
}

fn isqrt(v: u32) -> u32 {
    let mut x = (v as f64).sqrt() as u64;
    while x * x > v as u64 { x -= 1; }
    while (x + 1) * (x + 1) <= v as u64 { x += 1; }
    x as u32
}

/// The BIOS's ArcTan polynomial (1.14 fixed point in, result and its r1 / r3 leftovers out).
fn arctan(i: i32) -> (i32, i32, i32) {
    let a = -(i.wrapping_mul(i) >> 14);
    let mut b = (0xA9i32.wrapping_mul(a) >> 14) + 0x390;
    for k in [0x91C, 0xFB6, 0x16AA, 0x2081, 0x3651, 0xA2F9] { b = (b.wrapping_mul(a) >> 14) + k; }
    (i.wrapping_mul(b) >> 16, a, b)
}

fn arctan2(x: i32, y: i32) -> i32 {
    let at = |v: i32| arctan(v).0;
    if y == 0 { return if x >= 0 { 0 } else { 0x8000 }; }
    if x == 0 { return if y >= 0 { 0x4000 } else { 0xC000 }; }
    if y >= 0 {
        if x >= 0 {
            if x >= y { return at((y << 14) / x); }
        } else if -x >= y {
            return at((y << 14) / x) + 0x8000;
        }
        0x4000 - at((x << 14) / y)
    } else {
        if x <= 0 {
            if -x > -y { return at((y << 14) / x) + 0x8000; }
        } else if x >= -y {
            return at((y << 14) / x) + 0x10000;
        }
        0xC000 - at((x << 14) / y)
    }
}

fn cpu_set(bus: &mut Bus, src: u32, dst: u32, ctl: u32) {
    let n = ctl & 0x1F_FFFF;
    let fill = ctl & (1 << 24) != 0;
    if ctl & (1 << 26) != 0 {
        let (src, dst) = (src & !3, dst & !3);
        let v = bus.read32(src);
        for i in 0..n {
            let x = if fill { v } else { bus.read32(src.wrapping_add(4 * i)) };
            bus.write32(dst.wrapping_add(4 * i), x);
        }
    } else {
        let (src, dst) = (src & !1, dst & !1);
        let v = bus.read16(src);
        for i in 0..n {
            let x = if fill { v } else { bus.read16(src.wrapping_add(2 * i)) };
            bus.write16(dst.wrapping_add(2 * i), x);
        }
    }
}

fn cpu_fast_set(bus: &mut Bus, src: u32, dst: u32, ctl: u32) {
    let n = ((ctl & 0x1F_FFFF) + 7) & !7;
    cpu_set(bus, src, dst, (ctl & (1 << 24)) | (1 << 26) | n);
}

/// The uncompressed size in a compression header (at most 16 MiB).
fn header_size(bus: &mut Bus, src: u32) -> usize { (bus.read32(src) >> 8) as usize }

fn lz77(bus: &mut Bus, src: u32) -> Vec<u8> {
    let size = header_size(bus, src);
    let mut out: Vec<u8> = Vec::with_capacity(size.min(1 << 20));
    let mut p = src.wrapping_add(4);
    let mut byte = |bus: &mut Bus| { let v = bus.read8(p); p = p.wrapping_add(1); v };
    while out.len() < size {
        let flags = byte(bus);
        for k in 0..8 {
            if out.len() >= size { break; }
            if flags & (0x80 >> k) == 0 {
                out.push(byte(bus));
            } else {
                let (b0, b1) = (byte(bus), byte(bus));
                let disp = (((b0 as usize & 15) << 8) | b1 as usize) + 1;
                for _ in 0..(b0 >> 4) as usize + 3 {
                    if out.len() >= size { break; }
                    let v = if disp <= out.len() { out[out.len() - disp] } else { 0 };
                    out.push(v);
                }
            }
        }
    }
    out
}

fn rl(bus: &mut Bus, src: u32) -> Vec<u8> {
    let size = header_size(bus, src);
    let mut out: Vec<u8> = Vec::with_capacity(size.min(1 << 20));
    let mut p = src.wrapping_add(4);
    while out.len() < size {
        let f = bus.read8(p);
        p = p.wrapping_add(1);
        if f & 0x80 != 0 {
            let v = bus.read8(p);
            p = p.wrapping_add(1);
            for _ in 0..(f & 0x7F) as usize + 3 { if out.len() < size { out.push(v); } }
        } else {
            for _ in 0..(f & 0x7F) as usize + 1 {
                if out.len() < size { out.push(bus.read8(p)); }
                p = p.wrapping_add(1);
            }
        }
    }
    out
}

fn diff(bus: &mut Bus, src: u32, wide: bool) -> Vec<u8> {
    let size = header_size(bus, src);
    let mut out = Vec::with_capacity(size.min(1 << 20));
    let p = src.wrapping_add(4);
    if wide {
        let mut acc = 0u16;
        for i in 0..size / 2 {
            acc = acc.wrapping_add(bus.read16(p.wrapping_add(2 * i as u32)));
            out.extend_from_slice(&acc.to_le_bytes());
        }
    } else {
        let mut acc = 0u8;
        for i in 0..size {
            acc = acc.wrapping_add(bus.read8(p.wrapping_add(i as u32)));
            out.push(acc);
        }
    }
    out
}

/// Writes decompressed data: bytewise (WRAM) or as halfwords (VRAM).
fn put(bus: &mut Bus, dst: u32, d: &[u8], halves: bool) {
    if halves {
        for (i, c) in d.chunks(2).enumerate() {
            bus.write16(dst.wrapping_add(2 * i as u32), c[0] as u16 | (*c.get(1).unwrap_or(&0) as u16) << 8);
        }
    } else {
        for (i, &v) in d.iter().enumerate() { bus.write8(dst.wrapping_add(i as u32), v); }
    }
}

fn huff(bus: &mut Bus, src: u32, dst: u32) {
    let head = bus.read32(src);
    let bits = match head & 15 { 4 => 4, _ => 8 };
    let size = (head >> 8) as usize;
    let tree = src.wrapping_add(5);
    let tree_len = (bus.read8(src.wrapping_add(4)) as u32 + 1) * 2;
    let mut p = src.wrapping_add(4).wrapping_add(tree_len);
    let (mut word, mut nbits) = (0u32, 0u32);
    let (mut outw, mut outn, mut written) = (0u32, 0u32, 0usize);
    let mut node = tree;
    let mut val = bus.read8(node);
    // a broken tree can't loop forever: at most 32 bits for each output bit
    let mut budget = size as u64 * 8 * 32 + 64;
    while written < size && budget > 0 {
        budget -= 1;
        if nbits == 0 {
            word = bus.read32(p);
            p = p.wrapping_add(4);
            nbits = 32;
        }
        let bit = word >> 31;
        word <<= 1;
        nbits -= 1;
        let child = (node & !1).wrapping_add(((val & 0x3F) as u32 + 1) * 2).wrapping_add(bit);
        let leaf = val & (if bit == 0 { 0x80 } else { 0x40 }) != 0;
        if leaf {
            let sym = bus.read8(child) as u32 & if bits == 4 { 15 } else { 0xFF };
            outw |= sym << outn;
            outn += bits;
            if outn == 32 {
                bus.write32(dst.wrapping_add(written as u32), outw);
                written += 4;
                outw = 0;
                outn = 0;
            }
            node = tree;
        } else {
            node = child;
        }
        val = bus.read8(node);
    }
}

fn bit_unpack(bus: &mut Bus, src: u32, dst: u32, info: u32) {
    let len = bus.read16(info) as u32;
    let sw = bus.read8(info.wrapping_add(2)) as u32;
    let dw = bus.read8(info.wrapping_add(3)) as u32;
    let off = bus.read32(info.wrapping_add(4));
    if !matches!(sw, 1 | 2 | 4 | 8) || !matches!(dw, 1 | 2 | 4 | 8 | 16 | 32) { return; }
    let (base, zero) = (off & 0x7FFF_FFFF, off & 0x8000_0000 != 0);
    let (mut outw, mut outn, mut d) = (0u64, 0u32, dst);
    for i in 0..len {
        let b = bus.read8(src.wrapping_add(i)) as u32;
        for k in (0..8).step_by(sw as usize) {
            let mut v = (b >> k) & ((1 << sw) - 1);
            if v != 0 || zero { v = v.wrapping_add(base); }
            outw |= ((v as u64) & ((1u64 << dw) - 1)) << outn;
            outn += dw;
            if outn >= 32 {
                bus.write32(d, outw as u32);
                d = d.wrapping_add(4);
                outw >>= 32;
                outn -= 32;
            }
        }
    }
}

/// MidiKey2Freq: the sample rate of WaveData r0 played at MIDI key r1 + r2/256 (key 60 + 120 = its own rate × 2^…).
fn midi_key2freq(bus: &mut Bus, r: &mut [u32; 16]) {
    let freq = bus.read32(r[0].wrapping_add(4)) as f64;
    let key = (r[1] & 0xFF) as f64 + (r[2] & 0xFF) as f64 / 256.0;
    r[0] = (freq / 2f64.powf((180.0 - key) / 12.0)) as u32;
}
