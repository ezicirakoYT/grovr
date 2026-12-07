//! GSF tests: the CPU (ARM and Thumb instructions, modes, interworking, IRQs), the BIOS calls, the sound hardware
//! (Direct Sound through timer + DMA, the PSG channels), interrupt-driven drivers, tags / probe / libraries, fade and
//! volume, seeking, broken files, speed. The programs are assembled here (a small ARM / Thumb encoder) and the GSF
//! files written to the temp folder.
//! GSF_DIR=<folder> with `cargo test --release gsf::tests::real_files -- --ignored --nocapture` decodes the real
//! rips in a folder (default %USERPROFILE%\Downloads\GrovrTestFiles\gsf).
use super::*;

// ---- a small ARM / Thumb assembler ----

const AL: u32 = 0xE000_0000;
const EQ: u32 = 0;
const NE: u32 = 1;
const AND: u32 = 0;
const EOR: u32 = 1;
const SUB: u32 = 2;
const RSB: u32 = 3;
const ADD: u32 = 4;
const ADC: u32 = 5;
const SBC: u32 = 6;
const TST: u32 = 8;
const CMP: u32 = 10;
const ORR: u32 = 12;
const MOV: u32 = 13;
const BIC: u32 = 14;
const MVN: u32 = 15;
const LSL: u32 = 0;
const LSR: u32 = 1;
const ASR: u32 = 2;
const ROR: u32 = 3;

/// An operand-2 immediate, if `v` is one.
fn try_imm(v: u32) -> Option<u32> { (0..16).find(|&r| v.rotate_left(2 * r) < 256).map(|r| 1 << 25 | r << 8 | v.rotate_left(2 * r)) }
fn imm(v: u32) -> u32 { try_imm(v).unwrap_or_else(|| panic!("{v:#x} isn't an ARM immediate")) }
/// rm shifted by an immediate / by a register.
fn sh(rm: u32, ty: u32, n: u32) -> u32 { rm | ty << 5 | n << 7 }
fn shr(rm: u32, ty: u32, rs: u32) -> u32 { rm | ty << 5 | 1 << 4 | rs << 8 }
fn dp(opc: u32, s: bool, rd: u32, rn: u32, op2: u32) -> u32 { AL | opc << 21 | (s as u32) << 20 | rn << 16 | rd << 12 | op2 }
fn mov(rd: u32, op2: u32) -> u32 { dp(MOV, false, rd, 0, op2) }
fn movs(rd: u32, op2: u32) -> u32 { dp(MOV, true, rd, 0, op2) }
fn cmp(rn: u32, op2: u32) -> u32 { dp(CMP, true, 0, rn, op2) }
fn mem(base: u32, rd: u32, rn: u32, off: i32) -> u32 { AL | base | ((off >= 0) as u32) << 23 | rn << 16 | rd << 12 | off.unsigned_abs() }
fn ldr(rd: u32, rn: u32, off: i32) -> u32 { mem(0x0510_0000, rd, rn, off) }
fn str_(rd: u32, rn: u32, off: i32) -> u32 { mem(0x0500_0000, rd, rn, off) }
fn ldrb(rd: u32, rn: u32, off: i32) -> u32 { mem(0x0550_0000, rd, rn, off) }
/// ldr rd, [rn, rm, lsl #n]
fn ldr_r(rd: u32, rn: u32, rm: u32, n: u32) -> u32 { AL | 0x0790_0000 | rn << 16 | rd << 12 | sh(rm, LSL, n) }
/// Halfword transfers: sh 1 H, 2 SB, 3 SH.
fn half(load: bool, shk: u32, rd: u32, rn: u32, off: i32) -> u32 {
    let o = off.unsigned_abs();
    AL | 1 << 24 | ((off >= 0) as u32) << 23 | 1 << 22 | (load as u32) << 20 | rn << 16 | rd << 12 | (o >> 4) << 8 | 0x90 | shk << 5 | (o & 15)
}
fn ldrh(rd: u32, rn: u32, off: i32) -> u32 { half(true, 1, rd, rn, off) }
fn strh(rd: u32, rn: u32, off: i32) -> u32 { half(false, 1, rd, rn, off) }
/// LDM / STM: kind "ia", "ib", "da", "db".
fn block(load: bool, kind: &str, rn: u32, wb: bool, list: u32) -> u32 {
    let (p, u) = match kind { "ia" => (0, 1), "ib" => (1, 1), "da" => (0, 0), _ => (1, 0) };
    AL | 0x0800_0000 | p << 24 | u << 23 | (wb as u32) << 21 | (load as u32) << 20 | rn << 16 | list
}
fn bx(rm: u32) -> u32 { AL | 0x012F_FF10 | rm }
fn swi(n: u32) -> u32 { AL | 0x0F00_0000 | n << 16 }
fn mrs(rd: u32) -> u32 { AL | 0x010F_0000 | rd << 12 }
/// msr cpsr_c, #v
fn msr_c(v: u32) -> u32 { AL | 0x0321_F000 | (imm(v) & 0xFFF) }
fn mul(rd: u32, rm: u32, rs: u32) -> u32 { AL | rd << 16 | rs << 8 | 0x90 | rm }
fn mla(rd: u32, rm: u32, rs: u32, rn: u32) -> u32 { mul(rd, rm, rs) | 1 << 21 | rn << 12 }
/// Long multiplies: signed, accumulate.
fn mull(signed: bool, acc: bool, lo: u32, hi: u32, rm: u32, rs: u32) -> u32 { AL | 0x0080_0090 | (signed as u32) << 22 | (acc as u32) << 21 | hi << 16 | lo << 12 | rs << 8 | rm }
fn swp(rd: u32, rm: u32, rn: u32) -> u32 { AL | 0x0100_0090 | rn << 16 | rd << 12 | rm }

// Thumb
fn t_shift(ty: u16, rd: u16, rs: u16, n: u16) -> u16 { ty << 11 | n << 6 | rs << 3 | rd }
fn t_add3(rd: u16, rn: u16, rm: u16) -> u16 { 0x1800 | rm << 6 | rn << 3 | rd }
fn t_sub3(rd: u16, rn: u16, rm: u16) -> u16 { 0x1A00 | rm << 6 | rn << 3 | rd }
fn t_movi(rd: u16, i: u16) -> u16 { 0x2000 | rd << 8 | i }
fn t_cmpi(rd: u16, i: u16) -> u16 { 0x2800 | rd << 8 | i }
fn t_addi(rd: u16, i: u16) -> u16 { 0x3000 | rd << 8 | i }
fn t_subi(rd: u16, i: u16) -> u16 { 0x3800 | rd << 8 | i }
fn t_alu(op: u16, rd: u16, rs: u16) -> u16 { 0x4000 | op << 6 | rs << 3 | rd }
fn t_hi(op: u16, rd: u16, rs: u16) -> u16 { 0x4400 | op << 8 | (rd & 8) << 4 | rs << 3 | (rd & 7) }
fn t_bx(rs: u16) -> u16 { 0x4700 | rs << 3 }
fn t_ldr_pc(rd: u16, i: u16) -> u16 { 0x4800 | rd << 8 | i }
/// Register-offset transfers: op 0 STR, 1 STRH, 2 STRB, 3 LDSB, 4 LDR, 5 LDRH, 6 LDRB, 7 LDSH.
fn t_mem_r(op: u16, rd: u16, rb: u16, ro: u16) -> u16 { 0x5000 | op << 9 | ro << 6 | rb << 3 | rd }
fn t_ldr_i(rd: u16, rb: u16, words: u16) -> u16 { 0x6800 | words << 6 | rb << 3 | rd }
fn t_str_i(rd: u16, rb: u16, words: u16) -> u16 { 0x6000 | words << 6 | rb << 3 | rd }
fn t_strb_i(rd: u16, rb: u16, off: u16) -> u16 { 0x7000 | off << 6 | rb << 3 | rd }
fn t_ldrh_i(rd: u16, rb: u16, halves: u16) -> u16 { 0x8800 | halves << 6 | rb << 3 | rd }
fn t_strh_i(rd: u16, rb: u16, halves: u16) -> u16 { 0x8000 | halves << 6 | rb << 3 | rd }
fn t_str_sp(rd: u16, words: u16) -> u16 { 0x9000 | rd << 8 | words }
fn t_ldr_sp(rd: u16, words: u16) -> u16 { 0x9800 | rd << 8 | words }
fn t_sp(neg: bool, words: u16) -> u16 { 0xB000 | (neg as u16) << 7 | words }
fn t_push(list: u16, lr: bool) -> u16 { 0xB400 | (lr as u16) << 8 | list }
fn t_pop(list: u16, pc: bool) -> u16 { 0xBC00 | (pc as u16) << 8 | list }
fn t_stmia(rb: u16, list: u16) -> u16 { 0xC000 | rb << 8 | list }
fn t_ldmia(rb: u16, list: u16) -> u16 { 0xC800 | rb << 8 | list }

/// Code being assembled at `base`.
struct Asm {
    base: u32,
    b: Vec<u8>,
}

impl Asm {
    fn new(base: u32) -> Asm { Asm { base, b: Vec::new() } }
    fn pc(&self) -> u32 { self.base + self.b.len() as u32 }
    fn a(&mut self, op: u32) -> &mut Asm { self.b.extend_from_slice(&op.to_le_bytes()); self }
    fn t(&mut self, op: u16) -> &mut Asm { self.b.extend_from_slice(&op.to_le_bytes()); self }
    fn word(&mut self, v: u32) -> &mut Asm { self.a(v) }
    fn align(&mut self, n: usize) { while self.b.len() % n != 0 { self.b.push(0); } }
    /// rd = v (mov / mvn, or mov + orrs of its bytes).
    fn li(&mut self, rd: u32, v: u32) -> &mut Asm {
        if let Some(e) = try_imm(v) { return self.a(mov(rd, e)); }
        if let Some(e) = try_imm(!v) { return self.a(dp(MVN, false, rd, 0, e)); }
        self.a(mov(rd, imm(v & 0xFF)));
        for k in 1..4 {
            let part = v & (0xFF << (8 * k));
            if part != 0 { self.a(dp(ORR, false, rd, rd, imm(part))); }
        }
        self
    }
    /// A branch (cond, link) to `to`.
    fn b(&mut self, cond: u32, link: bool, to: u32) -> &mut Asm {
        let off = (to.wrapping_sub(self.pc()).wrapping_sub(8) >> 2) & 0xFF_FFFF;
        self.a(cond << 28 | 0x0A00_0000 | (link as u32) << 24 | off)
    }
    /// Branch to self (the end of a test program).
    fn halt_here(&mut self) -> u32 { let at = self.pc(); self.b(0xE, false, at); at }
    /// Thumb: rd = v (bytes shifted in; uses only rd).
    fn t_li(&mut self, rd: u16, v: u32) -> &mut Asm {
        self.t(t_movi(rd, (v >> 24) as u16));
        for k in (0..3).rev() {
            self.t(t_shift(0, rd, rd, 8));
            let byte = (v >> (8 * k)) as u16 & 0xFF;
            if byte != 0 { self.t(t_addi(rd, byte)); }
        }
        self
    }
    fn t_bcond(&mut self, cond: u16, to: u32) -> &mut Asm {
        let off = (to.wrapping_sub(self.pc()).wrapping_sub(4) >> 1) as u16 & 0xFF;
        self.t(0xD000 | cond << 8 | off)
    }
    fn t_b(&mut self, to: u32) -> &mut Asm {
        let off = (to.wrapping_sub(self.pc()).wrapping_sub(4) >> 1) as u16 & 0x7FF;
        self.t(0xE000 | off)
    }
    fn t_bl(&mut self, to: u32) -> &mut Asm {
        let off = to.wrapping_sub(self.pc()).wrapping_sub(4);
        self.t(0xF000 | ((off >> 12) & 0x7FF) as u16);
        self.t(0xF800 | ((off >> 1) & 0x7FF) as u16)
    }
    /// Stores v (16-bit) to the I/O register at $04000000 + off, through r0 (= $04000000) and r1.
    fn io16(&mut self, off: u32, v: u32) -> &mut Asm {
        self.li(1, v);
        if off < 256 { self.a(strh(1, 0, off as i32)) } else { self.li(2, 0x0400_0000 + off).a(strh(1, 2, 0)) }
    }
}

// ---- machines and files ----

/// A machine running `code` from the cartridge's start.
fn gba(code: &[u8]) -> Gba { Gba::new(psf::Image { entry: 0x0800_0000, data: code.to_vec() }) }

/// Runs until the PC reaches `end` (taking IRQs as the real loop does).
fn run_to(g: &mut Gba, end: u32, max: usize) {
    for _ in 0..max {
        if g.cpu.r[15] == end { return; }
        if g.bus.now >= g.bus.next_event { g.bus.events(); }
        if g.bus.halted {
            if g.bus.ie & g.bus.iflags != 0 { g.bus.halted = false; } else { g.bus.now = g.bus.next_event; continue; }
        }
        if g.bus.irq_pending() && g.cpu.cpsr & arm::I == 0 { g.cpu.irq(&mut g.bus); }
        g.cpu.step(&mut g.bus);
    }
    panic!("didn't reach {end:#x}: pc {:#x}", g.cpu.r[15]);
}

/// ARM instructions run from $08000000 to their end.
fn exec(ops: &[u32]) -> Gba {
    let mut a = Asm::new(0x0800_0000);
    for &op in ops { a.a(op); }
    let end = a.halt_here();
    let mut g = gba(&a.b);
    run_to(&mut g, end, 100_000);
    g
}

fn flags(g: &Gba) -> u32 { g.cpu.cpsr >> 28 }

fn adler32(d: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &c in d { a = (a + c as u32) % 65521; b = (b + a) % 65521; }
    b << 16 | a
}

fn crc32(d: &[u8]) -> u32 {
    let mut c = !0u32;
    for &x in d {
        c ^= x as u32;
        for _ in 0..8 { c = if c & 1 != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 }; }
    }
    !c
}

/// zlib with stored blocks.
fn zlib(d: &[u8]) -> Vec<u8> {
    let mut o = vec![0x78, 0x01];
    let chunks: Vec<&[u8]> = if d.is_empty() { vec![&[][..]] } else { d.chunks(65535).collect() };
    for (i, c) in chunks.iter().enumerate() {
        o.push((i + 1 == chunks.len()) as u8);
        o.extend_from_slice(&(c.len() as u16).to_le_bytes());
        o.extend_from_slice(&(!(c.len() as u16)).to_le_bytes());
        o.extend_from_slice(c);
    }
    o.extend_from_slice(&adler32(d).to_be_bytes());
    o
}

/// A GSF file: the program (entry, offset, data) and tag lines.
fn gsf_file(entry: u32, offset: u32, data: &[u8], tags: &str) -> Vec<u8> {
    let mut p = Vec::new();
    for v in [entry, offset, data.len() as u32] { p.extend_from_slice(&v.to_le_bytes()); }
    p.extend_from_slice(data);
    let z = zlib(&p);
    let mut f = b"PSF\x22".to_vec();
    for v in [0, z.len() as u32, crc32(&z)] { f.extend_from_slice(&v.to_le_bytes()); }
    f.extend_from_slice(&z);
    if !tags.is_empty() {
        f.extend_from_slice(b"[TAG]");
        f.extend_from_slice(tags.as_bytes());
    }
    f
}

fn rom_file(code: &[u8], tags: &str) -> Vec<u8> { gsf_file(0x0800_0000, 0x0800_0000, code, tags) }

fn temp_dir() -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("grovr_gsf_test_{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn temp(name: &str, bytes: &[u8]) -> std::path::PathBuf {
    let p = temp_dir().join(name);
    std::fs::write(&p, bytes).unwrap();
    p
}

fn decode(path: &Path, at: f64, frames: usize) -> (Vec<f32>, u64) {
    let (mut s, first) = open(path, at).unwrap();
    assert_eq!((s.rate(), s.channels()), (48000, 2));
    let mut out = Vec::new();
    let mut v = Vec::new();
    while out.len() < frames * 2 {
        v.clear();
        if !s.read(&mut v) { break; }
        assert!(!v.is_empty() && v.len() <= CHUNK * 2 && v.len() % 2 == 0);
        out.extend_from_slice(&v);
    }
    out.truncate(frames * 2);
    (out, first)
}

fn left(pcm: &[f32], from: f64, to: f64) -> Vec<f32> {
    let (a, b) = ((from * 48000.0) as usize, ((to * 48000.0) as usize).min(pcm.len() / 2));
    pcm[2 * a..2 * b].iter().step_by(2).copied().collect()
}

fn rms(x: &[f32]) -> f64 { (x.iter().map(|&v| v as f64 * v as f64).sum::<f64>() / x.len().max(1) as f64).sqrt() }

/// The strongest frequency (1 Hz steps) in lo..hi.
fn peak(x: &[f32], lo: u32, hi: u32) -> f64 {
    let mean = x.iter().map(|&v| v as f64).sum::<f64>() / x.len() as f64;
    let power = |f: f64| {
        let w = 2.0 * std::f64::consts::PI * f / 48000.0;
        let (mut re, mut im) = (0.0, 0.0);
        for (i, &v) in x.iter().enumerate() { let v = v as f64 - mean; re += v * (w * i as f64).cos(); im += v * (w * i as f64).sin(); }
        re * re + im * im
    };
    let best = (lo..hi).max_by(|&a, &b| power(a as f64).total_cmp(&power(b as f64))).unwrap() as f64;
    // refine to 0.1 Hz
    (-10..=10).map(|k| best + k as f64 / 10.0).max_by(|a, b| power(*a).total_cmp(&power(*b))).unwrap()
}

// ---- CPU ----

#[test]
fn arm_alu_and_flags() {
    let g = exec(&[
        dp(MVN, false, 0, 0, imm(0x8000_0000)), // r0 = $7FFFFFFF
        dp(ADD, true, 1, 0, imm(1)),            // $80000000: N V
        mrs(2),
        dp(SUB, true, 3, 0, 0),                 // 0: Z C
        mrs(4),
        mov(5, imm(0)),
        dp(SUB, true, 5, 5, imm(1)),            // -1: N, borrow (C clear)
        mrs(6),
        dp(MVN, false, 7, 0, imm(0)),
        dp(ADD, true, 7, 7, imm(1)),            // 0, C set
        mov(8, imm(0)),
        dp(ADC, false, 8, 8, imm(5)),           // 6
        dp(RSB, false, 9, 0, imm(0)),           // -$7FFFFFFF
        dp(SBC, false, 10, 8, imm(1)),          // C still set: 6 - 1 = 5
        dp(EOR, false, 11, 0, imm(0xFF)),
        dp(BIC, false, 12, 0, imm(0xF000_0000)),
        dp(TST, true, 0, 0, imm(0x8000_0000)),  // Z
    ]);
    let r = &g.cpu.r;
    assert_eq!(r[1], 0x8000_0000);
    assert_eq!(r[2] >> 28, 0b1001);
    assert_eq!((r[3], r[4] >> 28), (0, 0b0110));
    assert_eq!((r[5], r[6] >> 28), (0xFFFF_FFFF, 0b1000));
    assert_eq!((r[7], r[8], r[9], r[10]), (0, 6, 0x8000_0001, 5));
    assert_eq!((r[11], r[12]), (0x7FFF_FF00, 0x0FFF_FFFF));
    assert_eq!(flags(&g) & 0b0100, 0b0100);
}

#[test]
fn arm_shifts() {
    let g = exec(&[
        mov(0, imm(1)),
        dp(ORR, false, 0, 0, imm(0x8000_0000)), // r0 = $80000001
        movs(1, sh(0, LSL, 1)),                 // 2, C = 1
        mrs(9),
        movs(2, sh(0, LSR, 0)),                 // LSR #32: 0, C = 1
        movs(3, sh(0, ASR, 0)),                 // ASR #32: -1, C = 1
        movs(4, sh(0, ROR, 0)),                 // RRX: $C0000000, C = 1
        mov(5, imm(33)),
        movs(6, shr(0, LSL, 5)),                // LSL by 33: 0, C = 0
        mrs(10),
        mov(5, imm(32)),
        movs(7, shr(0, LSR, 5)),                // LSR by 32: 0, C = 1
        mrs(11),
        mov(5, imm(36)),
        movs(8, shr(0, ROR, 5)),                // ROR by 36 = 4: $18000000, C = 0
        mrs(12),
        mov(5, imm(0)),
        dp(MOV, true, 5, 0, shr(0, ASR, 5)),    // by 0: unchanged, C kept (0)
    ]);
    let r = &g.cpu.r;
    assert_eq!((r[1], r[9] >> 29 & 1), (2, 1));
    assert_eq!((r[2], r[3], r[4]), (0, 0xFFFF_FFFF, 0xC000_0000));
    assert_eq!((r[6], r[10] >> 29 & 1), (0, 0));
    assert_eq!((r[7], r[11] >> 29 & 1), (0, 1));
    assert_eq!((r[8], r[12] >> 29 & 1), (0x1800_0000, 0));
    assert_eq!((r[5], flags(&g) >> 1 & 1), (0x8000_0001, 0));
}

#[test]
fn arm_multiply() {
    let g = exec(&[
        mov(0, imm(7)),
        dp(MVN, false, 1, 0, imm(2)), // -3
        mul(2, 0, 1),
        mla(3, 0, 1, 0),
        mull(false, false, 4, 5, 1, 0),
        mull(true, false, 6, 7, 1, 0),
        mull(true, true, 6, 7, 0, 0), // + 49
        mov(8, imm(1)),
        mov(9, imm(0x8000_0000)),
        mull(false, true, 8, 10, 9, 0), // r10 = 0 first? (r10 starts 0) 1 + $80000000 × 7
        dp(MOV, true, 11, 0, imm(0)),
        mul(12, 0, 0) | 1 << 20,        // muls: 49, Z clear
    ]);
    let r = &g.cpu.r;
    assert_eq!((r[2] as i32, r[3] as i32), (-21, -14));
    assert_eq!((r[4], r[5]), (0xFFFF_FFEB, 6));
    assert_eq!((r[6], r[7]), (28, 0));
    assert_eq!(((r[10] as u64) << 32 | r[8] as u64), 0x8000_0000u64 * 7 + 1);
    assert_eq!((r[12], flags(&g) & 0b0100), (49, 0));
}

#[test]
fn arm_loads_stores_and_blocks() {
    // rd = $03000000 + off
    let iw = |rd: u32, off: u32| [mov(rd, imm(0x0300_0000)), dp(ADD, false, rd, rd, imm(off))];
    let g = exec(&[
        iw(13, 0x1000)[0], iw(13, 0x1000)[1],
        mov(0, imm(1)), mov(1, imm(2)), mov(2, imm(3)), mov(3, imm(4)),
        block(false, "db", 13, true, 0b1111),           // stmdb sp!, {r0-r3}
        block(true, "ia", 13, true, 0b1111_0000),       // ldmia sp!, {r4-r7}
        iw(8, 0x100)[0], iw(8, 0x100)[1],
        mov(9, imm(9)),
        block(false, "ia", 8, true, 1 << 7 | 1 << 8 | 1 << 9), // stmia r8!, {r7-r9}: r8 not first -> new base stored
        iw(11, 0x100)[0], iw(11, 0x100)[1],
        ldr(10, 11, 4),
        // unaligned word load rotates; halfword and signed loads
        iw(0, 0x200)[0], iw(0, 0x200)[1],
        mov(1, imm(0x44)), dp(ORR, false, 1, 1, imm(0x3300)), dp(ORR, false, 1, 1, imm(0xF1_0000)), dp(ORR, false, 1, 1, imm(0x8000_0000)),
        str_(1, 0, 0),                                  // $80F13344
        ldr(12, 0, 1),                                  // rotated: $4480F133
        half(true, 2, 2, 0, 0),                         // ldrsb $44
        half(true, 2, 3, 0, 3),                         // ldrsb $80 -> -128
        half(true, 3, 4, 0, 2),                         // ldrsh $80F1
        ldrh(5, 0, 1),                                  // odd: $3344 rotated by 8
        half(true, 3, 6, 0, 3),                         // ldrsh odd: ldrsb $80
        mov(7, imm(0x77)),
        swp(14, 7, 0),                                  // r14 = old word, mem = $77
        ldrb(1, 0, 0),
        // pre-indexed writeback and post-indexed
        iw(2, 0x300)[0], iw(2, 0x300)[1],
        str_(7, 2, 8) | 1 << 21,                        // str r7, [r2, #8]!
        mem(0x0410_0000, 3, 2, 4),                      // ldr r3, [r2], #4
    ]);
    let r = &g.cpu.r;
    assert_eq!((r[4], r[5], r[6], r[7]), (0xFFFF_80F1, 0x4400_0033, 0xFFFF_FF80, 0x77));
    assert_eq!(r[13], 0x0300_1000);
    assert_eq!(r[10], 0x0300_010C);
    assert_eq!(r[12], 0x4480_F133);
    assert_eq!((r[14], r[1]), (0x80F1_3344, 0x77));
    assert_eq!((r[2], r[3]), (0x0300_030C, 0x77));
    let g2 = exec(&[
        iw(0, 0x200)[0], iw(0, 0x200)[1],
        mov(1, imm(0x44)), dp(ORR, false, 1, 1, imm(0x3300)), dp(ORR, false, 1, 1, imm(0xF1_0000)), dp(ORR, false, 1, 1, imm(0x8000_0000)),
        str_(1, 0, 0),
        half(true, 2, 2, 0, 0),
        half(true, 2, 3, 0, 3),
        half(true, 3, 4, 0, 2),
    ]);
    assert_eq!((g2.cpu.r[2], g2.cpu.r[3], g2.cpu.r[4]), (0x44, 0xFFFF_FF80, 0xFFFF_80F1));
}

#[test]
fn modes_banked_registers_and_interworking() {
    let (back, thumb_at) = (0x0800_0080, 0x0800_0100);
    let sub = thumb_at + 0x40;
    let mut a = Asm::new(0x0800_0000);
    a.a(mrs(10));
    a.a(msr_c(0xD2));                     // IRQ mode
    a.a(mov(13, imm(0x100)));
    a.a(mov(14, imm(0x200)));
    a.a(msr_c(0x1F));                     // back to system
    a.a(mov(1, sh(13, LSL, 0)));
    a.a(mov(2, sh(14, LSL, 0)));
    a.a(msr_c(0x12));
    a.a(mov(3, sh(13, LSL, 0)));
    a.a(msr_c(0x1F));
    // into Thumb (BX), a BL there, and back to ARM (BX)
    a.li(4, thumb_at | 1).li(6, back).a(bx(4));
    while a.pc() < back { a.a(0); }
    a.a(mrs(9));
    let end = a.halt_here();
    while a.pc() < thumb_at { a.a(0); }
    a.t(t_movi(0, 42)).t(t_addi(0, 1));
    a.t_bl(sub);
    a.t(t_bx(6));
    while a.pc() < sub { a.t(0); }
    a.t(t_movi(5, 7)).t(t_bx(14));
    let mut g = gba(&a.b);
    run_to(&mut g, end, 10_000);
    let r = &g.cpu.r;
    assert_eq!(r[10] & 0x1F, 0x1F);
    assert_eq!((r[1], r[2], r[3]), (0x0300_7F00, 0, 0x100));
    assert_eq!((r[0], r[5]), (43, 7));
    assert_eq!(r[9] & 0x3F, 0x1F, "ARM, system mode");
}

#[test]
fn thumb_instructions() {
    let mut a = Asm::new(0x0800_0000);
    a.li(0, 0x0800_0011);
    a.a(bx(0));
    while a.pc() < 0x0800_0010 { a.a(0); }
    a.t(t_movi(0, 5)).t(t_movi(1, 3));
    a.t(t_add3(2, 0, 1));                    // 8
    a.t(t_sub3(3, 0, 1));                    // 2
    a.t(t_shift(0, 4, 0, 4));                // 80
    a.t(t_shift(1, 5, 4, 3));                // 10
    a.t(t_movi(6, 1)).t(t_alu(9, 6, 6));     // neg: -1
    a.t(t_shift(2, 7, 6, 4));                // asr: -1
    a.t(t_alu(13, 0, 1));                    // mul: 15
    // hi registers
    a.t(t_hi(2, 8, 0));                      // mov r8, r0
    a.t(t_hi(0, 8, 1));                      // add r8, r1: 18
    a.t(t_hi(2, 1, 8));                      // mov r1, r8
    // stack: push / pop, sp-relative
    a.t(t_push(0b11, true));                 // r0, r1, lr
    a.t(t_ldr_sp(2, 1));                     // r2 = pushed r1 = 18
    a.t(t_sp(true, 2));                      // sp -= 8
    a.t(t_str_sp(0, 0));
    a.t(t_sp(false, 2));
    a.t(t_pop(0b1000, false));               // r3 = pushed r0 = 15
    a.t(t_sp(false, 2));
    // memory through registers / immediates
    a.t_li(6, 0x0300_0040);
    a.t(t_str_i(0, 6, 1));                   // [r6+4] = 15
    a.t(t_ldr_i(4, 6, 1));
    a.t(t_strh_i(1, 6, 4));                  // [r6+8] = 18 (half)
    a.t(t_ldrh_i(5, 6, 4));
    a.t(t_movi(7, 0xF0)).t(t_strb_i(7, 6, 12));
    a.t(t_movi(7, 12)).t(t_mem_r(3, 7, 6, 7)); // ldsb r7, [r6, r7] = -16
    // conditional branches and stmia / ldmia
    a.t(t_cmpi(0, 15));
    let skip = a.pc() + 4 + 2;
    a.t_bcond(EQ as u16, skip);
    a.t(t_movi(0, 0));                       // skipped
    a.t(t_movi(0, 0));
    assert_eq!(a.pc(), skip);
    a.t(t_stmia(6, 0b11));                   // [r6] = r0, r1; r6 += 8
    a.t(t_subi(6, 8));
    a.t(t_ldmia(6, 0b1100));                 // r2 = r0, r3 = r1 ... (overwrites)
    // literal pool load
    let lit_load = a.pc();
    a.t(t_ldr_pc(1, 1));                     // from (lit_load + 4) & !3 + 4
    let end = a.pc();
    a.t_b(end);
    a.align(4);
    let lit = ((lit_load + 4) & !3) + 4;
    while a.pc() < lit { a.t(0); }
    a.word(0x1234_5678);
    let mut g = gba(&a.b);
    run_to(&mut g, end, 10_000);
    let r = &g.cpu.r;
    assert!(g.cpu.thumb());
    assert_eq!((r[0], r[8], r[1]), (15, 18, 0x1234_5678));
    assert_eq!((r[2], r[3]), (15, 18));
    assert_eq!((r[4], r[5], r[7]), (15, 18, 0xFFFF_FFF0));
    assert_eq!(r[6], 0x0300_0048);
    assert_eq!(r[13], 0x0300_7F00);
}

#[test]
fn irq_through_the_bios_vector() {
    let mut a = Asm::new(0x0800_0000);
    let handler = 0x0800_0200;
    a.li(0, 0x0300_7FFC).li(1, handler).a(str_(1, 0, 0));
    a.a(mov(0, imm(0x0400_0000)));
    a.io16(4, 8);              // DISPSTAT: VBlank IRQ
    a.io16(0x200, 1);          // IE: VBlank
    a.io16(0x208, 1);          // IME
    a.a(mov(7, imm(0)));
    let lp = a.pc();
    a.a(cmp(7, imm(0)));
    a.b(EQ, false, lp);
    a.a(mrs(9));
    let end = a.halt_here();
    while a.pc() < handler { a.a(0); }
    a.a(mov(3, imm(0x0400_0000))).a(dp(ADD, false, 3, 3, imm(0x200))).a(mov(2, imm(1))).a(strh(2, 3, 2));
    a.a(mrs(8));
    a.a(mov(7, imm(1)));
    a.a(mov(0, imm(0x55)));    // r0-r3 come back from the BIOS's stack
    a.a(bx(14));
    let mut g = gba(&a.b);
    run_to(&mut g, end, 1_000_000);
    let r = &g.cpu.r;
    assert_eq!(r[7], 1);
    assert_eq!(r[8] & 0x9F, 0x92, "IRQ mode, IRQs off in the handler");
    assert_eq!(r[9] & 0xBF, 0x1F, "back in system mode, ARM, IRQs on");
    assert_eq!(r[0], 0x0400_0000);
    assert_eq!(g.bus.iflags, 0);
    assert!(g.bus.now >= 160 * bus::LINE && g.bus.now < 161 * bus::LINE, "VBlank at line 160: {}", g.bus.now);
}

#[test]
fn bios_calls() {
    let mut a = Asm::new(0x0800_0000);
    let data = 0x0800_0400;
    a.a(dp(MVN, false, 0, 0, imm(99))).a(mov(1, imm(7))).a(swi(6));            // -100 / 7
    a.a(mov(8, sh(0, LSL, 0))).a(mov(9, sh(1, LSL, 0))).a(mov(10, sh(3, LSL, 0)));
    a.li(0, 1_000_000).a(swi(8)).a(mov(11, sh(0, LSL, 0)));                     // sqrt
    a.li(0, data).li(1, 0x0200_0000).a(swi(0x11));                              // LZ77 to EWRAM
    a.li(0, data + 0x20).li(1, 0x0300_0100).li(2, 4 | 1 << 24 | 1 << 26).a(swi(0x0B)); // CpuSet fill 4 words
    a.li(0, data + 0x40).li(1, 0x0300_0200).a(swi(0x14));                       // RL
    a.a(mov(0, imm(1))).a(swi(0x19));                                           // SoundBias
    let end = a.halt_here();
    while a.pc() < data { a.a(0); }
    a.b.extend_from_slice(&[0x10, 12, 0, 0, 0x10, b'A', b'B', b'C', 0x60, 0x02]);
    while a.pc() < data + 0x20 { a.b.push(0); }
    a.word(0xDEAD_BEEF);
    while a.pc() < data + 0x40 { a.b.push(0); }
    a.b.extend_from_slice(&[0x30, 7, 0, 0, 0x81, b'x', 0x01, b'y', b'z']);       // "xxxx" + "yz" ... 4 + 2 = 6, size 7 -> last from next
    a.b.extend_from_slice(&[0x80, b'w']);
    let mut g = gba(&a.b);
    run_to(&mut g, end, 100_000);
    let r = &g.cpu.r;
    assert_eq!((r[8] as i32, r[9] as i32, r[10]), (-14, -2, 14));
    assert_eq!(r[11], 1000);
    assert_eq!(&g.bus.ewram[..12], b"ABCABCABCABC");
    assert!(g.bus.iwram[0x100..0x110].chunks(4).all(|c| c == 0xDEAD_BEEFu32.to_le_bytes()));
    assert_eq!(&g.bus.iwram[0x200..0x207], b"xxxxyzw");
}

// ---- sound programs ----

const SINE_AT: u32 = 0x0800_1000;
const SINE_LEN: usize = 16384 + 256;

/// Direct Sound A: a 512 Hz sine (32 samples a cycle at 16 384 Hz from timer 0), streamed by DMA 1 from the ROM; timer
/// 1 counts timer 0's overflows (cascade) and its IRQ restarts the DMA every 16 384 samples (a second).
fn direct_sound_rom() -> Vec<u8> {
    let mut a = Asm::new(0x0800_0000);
    let handler = 0x0800_0400;
    a.li(0, 0x0300_7FFC).li(1, handler).a(str_(1, 0, 0));
    a.a(mov(0, imm(0x0400_0000)));
    a.io16(0x84, 0x80);
    a.io16(0x82, 0x0B04);                      // A: 100 %, left + right, timer 0, reset
    a.li(1, SINE_AT).a(str_(1, 0, 0xBC));
    a.li(1, 0x0400_00A0).a(str_(1, 0, 0xC0));
    a.io16(0xC6, 0xB640);                      // DMA 1: on, sound FIFO timing, repeat, 32-bit, dest fixed
    a.io16(0x104, 0xC000).io16(0x106, 0xC4);   // timer 1: cascade, IRQ
    a.io16(0x100, 0xFC00).io16(0x102, 0x80);   // timer 0: 1024 cycles
    a.io16(0x200, 0x10).io16(0x208, 1);
    let lp = a.pc();
    a.a(swi(2));
    a.b(0xE, false, lp);
    while a.pc() < handler { a.a(0); }
    a.a(mov(0, imm(0x0400_0000)));
    a.io16(0x202, 0x10);
    a.io16(0xC6, 0);
    a.li(1, SINE_AT).a(str_(1, 0, 0xBC));
    a.io16(0xC6, 0xB640);
    a.a(bx(14));
    while a.pc() < SINE_AT { a.a(0); }
    for i in 0..SINE_LEN { a.b.push(((i as f64 * std::f64::consts::PI / 16.0).sin() * 64.0).round() as i8 as u8); }
    a.b
}

/// The Game Boy square 1 changing pitch every 32 frames: the VBlank handler counts frames, the main loop waits with
/// VBlankIntrWait and sets the frequency from a table.
fn psg_sequence_rom() -> Vec<u8> {
    let mut a = Asm::new(0x0800_0000);
    let (handler, table) = (0x0800_0200, 0x0800_0300);
    a.li(0, 0x0300_7FFC).li(1, handler).a(str_(1, 0, 0));
    a.a(mov(0, imm(0x0400_0000)));
    a.io16(0x84, 0x80);
    a.io16(0x80, 0x1177);                      // square 1 left + right, master volume 7
    a.io16(0x82, 2);                           // PSG 100 %
    a.io16(0x62, 0xF080);                      // 50 % duty, volume 15
    a.io16(0x64, 0x8000 | 1792);               // trigger at 512 Hz
    a.io16(4, 8).io16(0x200, 1).io16(0x208, 1);
    a.li(4, 0x0300_0000).li(7, table);
    let lp = a.pc();
    a.a(swi(5));
    a.a(ldr(5, 4, 0));
    a.a(mov(6, sh(5, LSR, 5))).a(dp(AND, false, 6, 6, imm(3)));
    a.a(ldr_r(1, 7, 6, 2));
    a.a(mov(0, imm(0x0400_0000))).a(strh(1, 0, 0x64));
    a.b(0xE, false, lp);
    while a.pc() < handler { a.a(0); }
    a.a(mov(0, imm(0x0400_0000))).io16(0x202, 1);
    a.li(0, 0x0300_7FF8).a(ldrh(1, 0, 0)).a(dp(ORR, false, 1, 1, imm(1))).a(strh(1, 0, 0));
    a.li(0, 0x0300_0000).a(ldr(1, 0, 0)).a(dp(ADD, false, 1, 1, imm(1))).a(str_(1, 0, 0));
    a.a(bx(14));
    while a.pc() < table { a.a(0); }
    for f in [1792u32, 1856, 1920, 1664] { a.word(f); }
    a.b
}

/// I/O writes (offset, value, 16-bit) then halting for good.
fn writes_rom(w: &[(u32, u32)]) -> Vec<u8> {
    let mut a = Asm::new(0x0800_0000);
    a.a(mov(0, imm(0x0400_0000)));
    for &(off, v) in w { a.io16(off, v); }
    let lp = a.pc();
    a.a(swi(2));
    a.b(0xE, false, lp);
    a.b
}

#[test]
fn direct_sound_through_timer_and_dma() {
    let p = temp("ds.gsf", &rom_file(&direct_sound_rom(), "length=3\nfade=0\n"));
    let (pcm, _) = decode(&p, 0.0, 48000 * 3);
    assert_eq!(pcm.len(), 48000 * 3 * 2);
    for (from, to) in [(0.1, 0.4), (1.1, 1.4), (2.3, 2.6)] {
        let x = left(&pcm, from, to);
        let f = peak(&x, 200, 2000);
        assert!((f - 512.0).abs() < 1.0, "{from}: {f} Hz");
        // amplitude 64 × 4 / 512 = 0.5 peak: RMS 0.354
        assert!((rms(&x) - 0.354).abs() < 0.02, "{from}: rms {}", rms(&x));
    }
    let r: Vec<f32> = pcm[48000 * 2..48100 * 2].iter().skip(1).step_by(2).copied().collect();
    assert!(rms(&r) > 0.3, "right channel too");
}

#[test]
fn psg_sequence_driven_by_vblank_interrupts() {
    let p = temp("seq.gsf", &rom_file(&psg_sequence_rom(), "length=2.5\n"));
    let (pcm, _) = decode(&p, 0.0, 48000 * 5 / 2);
    // 32 frames at 59.73 Hz: changes at 0.531, 1.067, 1.602 s
    for (from, to, want) in [(0.1, 0.45, 512.0), (0.6, 1.0, 682.67), (1.15, 1.55, 1024.0), (1.7, 2.1, 341.33)] {
        let f = peak(&left(&pcm, from, to), 200, 1500);
        assert!((f - want).abs() < 1.5, "{from}..{to}: {f} Hz, want {want}");
    }
    // one square at full volume: ±120 / 512
    let x = left(&pcm, 0.2, 0.3);
    let m = x.iter().fold(0f32, |m, &v| m.max(v.abs()));
    assert!((m - 120.0 / 512.0).abs() < 0.01, "peak {m}");
}

#[test]
fn psg_wave_noise_length_and_envelope() {
    // the wave channel: a 32-sample sine in bank 0 (written while bank 1 plays), then played: 512 Hz
    let mut w = vec![(0x84, 0x80), (0x80, 0x4477), (0x82, 2), (0x70, 0x40)];
    for i in 0..8 {
        let nyb = |k: u32| ((((k as f64) * std::f64::consts::PI / 16.0).sin() * 7.5 + 7.5).round() as u32) & 15;
        let b = |k: u32| nyb(k) << 4 | nyb(k + 1);
        w.push((0x90 + 2 * i, b(4 * i) | b(4 * i + 2) << 8));
    }
    w.extend([(0x70, 0x80), (0x72, 0x2000), (0x74, 0x8000 | 1920)]);
    let p = temp("wave.gsf", &rom_file(&writes_rom(&w), "length=1\n"));
    let (pcm, _) = decode(&p, 0.0, 48000);
    let x = left(&pcm, 0.2, 0.6);
    assert!((peak(&x, 200, 2000) - 512.0).abs() < 1.0);
    assert!(rms(&x) > 0.1);

    // noise: loud, and not periodic
    let p = temp("noise.gsf", &rom_file(&writes_rom(&[(0x84, 0x80), (0x80, 0x8877), (0x82, 2), (0x78, 0xF000), (0x7C, 0x8001)]), "length=1\n"));
    let (pcm, _) = decode(&p, 0.0, 48000);
    let x = left(&pcm, 0.2, 0.7);
    assert!(rms(&x) > 0.1, "noise rms {}", rms(&x));
    let e: f64 = x.iter().map(|&v| v as f64 * v as f64).sum();
    for lag in [3usize, 7, 50, 127, 1000] {
        let c: f64 = x.iter().zip(&x[lag..]).map(|(&a, &b)| a as f64 * b as f64).sum();
        assert!(c.abs() / e < 0.5, "lag {lag}: {}", c / e);
    }

    // square 2 with length (64 / 256 s) and square 1 with a falling envelope (15 steps of 1/64 s)
    let p = temp("len.gsf", &rom_file(&writes_rom(&[(0x84, 0x80), (0x80, 0x2277), (0x82, 2), (0x68, 0xF080), (0x6C, 0xC000 | 1792)]), "length=1\n"));
    let (pcm, _) = decode(&p, 0.0, 48000);
    assert!(rms(&left(&pcm, 0.05, 0.2)) > 0.1);
    assert!(rms(&left(&pcm, 0.27, 0.9)) == 0.0);
    let p = temp("env.gsf", &rom_file(&writes_rom(&[(0x84, 0x80), (0x80, 0x1177), (0x82, 2), (0x62, 0xF180), (0x64, 0x8000 | 1792)]), "length=1\n"));
    let (pcm, _) = decode(&p, 0.0, 48000);
    let (a, b) = (rms(&left(&pcm, 0.0, 0.05)), rms(&left(&pcm, 0.15, 0.2)));
    assert!(a > 0.15 && b < a * 0.6 && b > 0.0, "{a} {b}");
    assert!(rms(&left(&pcm, 0.3, 0.9)) == 0.0);
}

#[test]
fn bias_resolution_quantizes() {
    // a volume-1 square at full mix volume swings ±8 around the bias: at 9 bits $208 / $1F8 pass as they are, at 6
    // bits (SOUNDBIAS bits 14-15 = 3) the low 4 bits go: $200 / $1F0, so 0 and -16
    let range = |res: u32| {
        let w = [(0x88, res << 14 | 0x200), (0x84, 0x80), (0x80, 0x1177), (0x82, 2), (0x62, 0x1080), (0x64, 0x8000 | 1792)];
        let p = temp(&format!("res{res}.gsf"), &rom_file(&writes_rom(&w), "length=0.5\n"));
        let (pcm, _) = decode(&p, 0.0, 24000);
        let x = left(&pcm, 0.1, 0.4);
        (x.iter().fold(f32::MAX, |m, &v| m.min(v)) * 512.0, x.iter().fold(f32::MIN, |m, &v| m.max(v)) * 512.0)
    };
    assert_eq!(range(0), (-8.0, 8.0));
    assert_eq!(range(3), (-16.0, 0.0));
}

// ---- files ----

#[test]
fn fade_volume_and_length() {
    let rom = direct_sound_rom();
    let p = temp("fade.gsf", &rom_file(&rom, "length=1\nfade=1\n"));
    let (pcm, _) = decode(&p, 0.0, usize::MAX / 4);
    assert_eq!(pcm.len(), 2 * 96000);
    let full = rms(&left(&pcm, 0.3, 0.9));
    let mid = rms(&left(&pcm, 1.45, 1.55));
    assert!((mid / full - 0.5).abs() < 0.05, "{mid} / {full}");
    assert!(rms(&left(&pcm, 1.98, 2.0)) < 0.02 * full);
    let p2 = temp("vol.gsf", &rom_file(&rom, "length=1\nvolume=0.5\n"));
    let (pcm2, _) = decode(&p2, 0.0, usize::MAX / 4);
    assert_eq!(pcm2.len(), 2 * 48000);
    for i in (0..pcm2.len()).step_by(97) { assert!((pcm2[i] - pcm[i] * 0.5).abs() < 1e-6); }
}

#[test]
fn seeks_match_continuous_decode() {
    let p = temp("seek.gsf", &rom_file(&psg_sequence_rom(), "length=3\nfade=1\n"));
    let (all, _) = decode(&p, 0.0, usize::MAX / 4);
    assert_eq!(all.len(), 2 * 48000 * 4);
    for at in [0.0, 0.001, 0.5, 1.2345, 2.9, 3.5, 3.99999] {
        let (part, first) = decode(&p, at, 30000);
        assert_eq!(first, (at * 48000.0f64).round() as u64);
        let off = first as usize * 2;
        assert_eq!(part.len(), (all.len() - off).min(60000));
        assert_eq!(&all[off..off + part.len()], &part[..], "seek to {at}");
    }
    let (rest, first) = decode(&p, 10.0, 10);
    assert_eq!((rest.len(), first), (0, 48000 * 4));
}

#[test]
fn tags_and_probe() {
    let tags = "title=Test Song\nartist=Some One\ngame=Test Game\nyear=2003\ngenre=Game\ncomment=line one\ncomment=line two\nlength=1:02.5\nfade=3\nreplaygain_track_gain=-3.5 dB\n";
    let p = temp("tags.gsf", &rom_file(&writes_rom(&[]), tags));
    let i = probe(&p).unwrap();
    assert_eq!((i.title.as_str(), i.artist.as_str(), i.album.as_str(), i.year.as_str(), i.genre.as_str()), ("Test Song", "Some One", "Test Game", "2003", "Game"));
    assert_eq!(i.secs, 65.5);
    assert_eq!(i.rg_track_gain, Some(-3.5));
    let t = psf::read_tags(&p).unwrap();
    assert_eq!(t.get("comment"), Some("line one\nline two"));
    // untagged: 2:30, titled by the file name
    let p = temp("Untagged Tune.gsf", &rom_file(&writes_rom(&[]), ""));
    let i = probe(&p).unwrap();
    assert_eq!((i.title.as_str(), i.secs), ("Untagged Tune", 150.0));
    // UTF-8 (flagged or not), Shift-JIS, Latin-1; "1,5" lengths; copyright as the year
    let p = temp("utf8.gsf", &rom_file(&writes_rom(&[]), "utf8=1\ntitle=Caf\u{e9} \u{30c6}\nlength=1,5\ncopyright=2001 Nintendo\n"));
    let i = probe(&p).unwrap();
    assert_eq!((i.title.as_str(), i.secs, i.year.as_str()), ("Caf\u{e9} \u{30c6}", 1.5, "2001"));
    let mut f = rom_file(&writes_rom(&[]), "");
    f.extend_from_slice(b"[TAG]title=\x83\x65\x83\x58\x83\x67\nartist=Andr\xe9\n");
    let p = temp("sjis.gsf", &f);
    let i = probe(&p).unwrap();
    assert_eq!((i.title.as_str(), i.artist.as_str()), ("\u{30c6}\u{30b9}\u{30c8}", "Andr\u{e9}"));
    assert_eq!(psf::parse_time("1:00:01.25"), Some(3601.25));
    assert_eq!(psf::parse_time("x"), None);
}

/// A library playing square 1 at the pitch the byte at $08100000 picks; minigsfs supply the byte.
#[test]
fn minigsf_and_libraries() {
    let mut a = Asm::new(0x0800_0000);
    let table = 0x0800_0200;
    a.a(mov(0, imm(0x0400_0000)));
    a.io16(0x84, 0x80).io16(0x80, 0x1177).io16(0x82, 2).io16(0x62, 0xF080);
    a.li(7, 0x0810_0000).a(ldrb(6, 7, 0)).a(dp(AND, false, 6, 6, imm(3)));
    a.li(7, table).a(ldr_r(1, 7, 6, 2)).a(dp(ORR, false, 1, 1, imm(0x8000))).a(strh(1, 0, 0x64));
    let lp = a.pc();
    a.a(swi(2));
    a.b(0xE, false, lp);
    while a.pc() < table { a.a(0); }
    for f in [1792u32, 1920, 1856, 1664] { a.word(f); }
    let dir = temp_dir();
    std::fs::create_dir_all(dir.join("lib")).unwrap();
    std::fs::write(dir.join("lib").join("music.gsflib"), rom_file(&a.b, "")).unwrap();
    std::fs::write(dir.join("lib").join("patch.gsflib"), gsf_file(0x0800_0000, 0x0810_0000, &[2], "")).unwrap();
    let mini = |n: u8, extra: &str| gsf_file(0x0800_0000, 0x0810_0000, &[n], &format!("_lib=lib/music.gsflib\n{extra}length=0.5\n"));
    let pitch = |name: &str, file: Vec<u8>| {
        let p = temp(name, &file);
        let (pcm, _) = decode(&p, 0.0, 24000);
        peak(&left(&pcm, 0.1, 0.45), 200, 1500)
    };
    assert!((pitch("one.minigsf", mini(0, "")) - 512.0).abs() < 1.5);
    assert!((pitch("two.minigsf", mini(1, "")) - 1024.0).abs() < 1.5);
    // _lib2 loads after the file's own data
    assert!((pitch("three.minigsf", mini(0, "_lib2=lib/patch.gsflib\n")) - 682.67).abs() < 1.5);
    // probe reads only the minigsf
    assert_eq!(probe(&dir.join("one.minigsf")).unwrap().secs, 0.5);
    // a missing library, a library naming itself
    assert!(open(&temp("lost.minigsf", &gsf_file(0, 0x0810_0000, &[0], "_lib=nowhere.gsflib\n")), 0.0).is_err());
    std::fs::write(dir.join("loop.gsflib"), gsf_file(0x0800_0000, 0x0800_0000, &[0; 4], "_lib=loop.gsflib\n")).unwrap();
    assert!(open(&temp("loop.minigsf", &gsf_file(0, 0x0810_0000, &[0], "_lib=loop.gsflib\n")), 0.0).is_err());
}

#[test]
fn multiboot_image_runs_from_ewram() {
    let mut a = Asm::new(0x0200_0000);
    a.a(mov(0, imm(0x0400_0000)));
    a.io16(0x84, 0x80).io16(0x80, 0x1177).io16(0x82, 2).io16(0x62, 0xF080).io16(0x64, 0x8000 | 1920);
    let lp = a.pc();
    a.a(swi(2));
    a.b(0xE, false, lp);
    let p = temp("mb.gsf", &gsf_file(0x0200_0000, 0x0200_0000, &a.b, "length=0.5\n"));
    let (pcm, _) = decode(&p, 0.0, 24000);
    assert!((peak(&left(&pcm, 0.1, 0.45), 200, 1500) - 1024.0).abs() < 1.5);
}

#[test]
fn broken_files_fail_or_play_without_hanging() {
    let mut seed = 0x2545_F491u32;
    let mut rnd = move || { seed ^= seed << 13; seed ^= seed >> 17; seed ^= seed << 5; seed };
    // not PSF, the wrong version, truncated, a program that isn't zlib, an empty file
    assert!(open(&temp("junk.gsf", b"hello there, not a gsf at all"), 0.0).is_err());
    let mut f = rom_file(&writes_rom(&[]), "");
    f[3] = 0x01;
    assert!(open(&temp("psf1.gsf", &f), 0.0).is_err());
    assert!(probe(&temp("psf1b.gsf", &f)).is_none());
    let f = rom_file(&writes_rom(&[]), "length=1\n");
    assert!(open(&temp("short.gsf", &f[..f.len() / 2]), 0.0).is_err());
    let mut f = rom_file(&writes_rom(&[]), "");
    f[16] = 0x55;
    assert!(open(&temp("nozlib.gsf", &f), 0.0).is_err());
    assert!(open(&temp("empty.gsf", b""), 0.0).is_err());
    // random code: plays (noise or silence) without panicking or hanging, in ARM and in Thumb
    for k in 0..6 {
        let code: Vec<u8> = (0..0x4000).map(|_| rnd() as u8).collect();
        let entry = if k % 2 == 0 { 0x0800_0000 } else { 0x0800_0000 };
        let mut c = code.clone();
        if k % 2 == 1 {
            // bx into Thumb at once
            let mut a = Asm::new(0x0800_0000);
            a.li(0, 0x0800_0101).a(bx(0));
            c[..a.b.len()].copy_from_slice(&a.b);
        }
        let p = temp(&format!("random{k}.gsf"), &gsf_file(entry, 0x0800_0000, &c, "length=2\n"));
        let (pcm, _) = decode(&p, 0.0, usize::MAX / 4);
        assert_eq!(pcm.len(), 2 * 96000);
        assert!(pcm.iter().all(|v| v.is_finite() && v.abs() <= 1.0));
    }
}

/// An m4a-like load: each frame, a Thumb loop mixes 8 channels × 304 samples (ROM sample data, volume multiply,
/// accumulate into IWRAM) while DMA 1 streams a buffer to FIFO A at 18 157 Hz.
fn heavy_rom() -> Vec<u8> {
    let mut a = Asm::new(0x0800_0000);
    let (handler, mix) = (0x0800_0200, 0x0800_0300);
    a.li(0, 0x0300_7FFC).li(1, handler).a(str_(1, 0, 0));
    a.a(mov(0, imm(0x0400_0000)));
    a.io16(0x84, 0x80).io16(0x82, 0x0B04);
    a.li(1, 0x0300_1000).a(str_(1, 0, 0xBC)).li(1, 0x0400_00A0).a(str_(1, 0, 0xC0)).io16(0xC6, 0xB640);
    a.io16(0x100, 0x10000 - 924).io16(0x102, 0x80);
    a.io16(4, 8).io16(0x200, 1).io16(0x208, 1);
    let lp = a.pc();
    a.a(swi(5));
    a.li(8, mix | 1).a(mov(14, sh(15, LSL, 0))).a(bx(8));
    a.b(0xE, false, lp);
    while a.pc() < handler { a.a(0); }
    a.a(mov(0, imm(0x0400_0000))).io16(0x202, 1);
    a.li(0, 0x0300_7FF8).a(ldrh(1, 0, 0)).a(dp(ORR, false, 1, 1, imm(1))).a(strh(1, 0, 0));
    // restart the stream at the buffer's start
    a.a(mov(0, imm(0x0400_0000))).io16(0xC6, 0).li(1, 0x0300_1000).a(str_(1, 0, 0xBC)).io16(0xC6, 0xB640);
    a.a(bx(14));
    while a.pc() < mix { a.a(0); }
    a.t(t_push(0b1111_0000, true));
    a.t(t_movi(3, 8));
    let ch = a.pc();
    a.t_li(0, 0x0300_1000).t_li(1, 0x0800_2000);
    a.t(t_movi(2, 152)).t(t_shift(0, 2, 2, 1));
    a.t(t_movi(7, 3)).t(t_movi(6, 0));
    let s = a.pc();
    a.t(t_mem_r(3, 4, 1, 6));        // ldsb r4, [r1, r6]
    a.t(t_addi(1, 1));
    a.t(t_alu(13, 4, 7));            // mul
    a.t(t_ldrh_i(5, 0, 0));
    a.t(t_add3(5, 5, 4));
    a.t(t_strh_i(5, 0, 0));
    a.t(t_addi(0, 2));
    a.t(t_subi(2, 1));
    a.t_bcond(NE as u16, s);
    a.t(t_subi(3, 1));
    a.t_bcond(NE as u16, ch);
    a.t(t_pop(0b1111_0000, false)).t(t_pop(0b1000, false)).t(t_bx(3));
    while a.pc() < 0x0800_2000 { a.t(0); }
    for i in 0..4096 { a.b.push((i * 37 % 251) as u8); }
    a.b
}

#[test]
fn speed() {
    let p = temp("heavy.gsf", &rom_file(&heavy_rom(), "length=60\n"));
    let t = std::time::Instant::now();
    let (pcm, _) = decode(&p, 0.0, usize::MAX / 4);
    let secs = t.elapsed().as_secs_f64();
    assert_eq!(pcm.len(), 2 * 48000 * 60);
    assert!(rms(&left(&pcm, 1.0, 2.0)) > 0.0);
    let p2 = temp("light.gsf", &rom_file(&psg_sequence_rom(), "length=60\n"));
    let t2 = std::time::Instant::now();
    let _ = decode(&p2, 0.0, usize::MAX / 4);
    let secs2 = t2.elapsed().as_secs_f64();
    eprintln!("GSF speed: m4a-like load {:.0}x real time, idle driver {:.0}x", 60.0 / secs, 60.0 / secs2);
    assert!(60.0 / secs > 10.0);
    // probe is cheap: no emulation
    let t3 = std::time::Instant::now();
    for _ in 0..100 { probe(&p).unwrap(); }
    assert!(t3.elapsed().as_secs_f64() < 0.5);
}

#[test]
#[ignore]
fn real_files() {
    let dir = std::env::var("GSF_DIR").unwrap_or_else(|_| format!(r"{}\Downloads\GrovrTestFiles\gsf", std::env::var("USERPROFILE").unwrap_or_default()));
    let Ok(rd) = std::fs::read_dir(&dir) else { eprintln!("no folder {dir}"); return };
    let mut files: Vec<_> = rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.extension().and_then(|e| e.to_str()).map_or(false, |e| EXTS.contains(&e.to_ascii_lowercase().as_str()))).collect();
    files.sort();
    for p in files {
        let i = probe(&p);
        let t = std::time::Instant::now();
        match open(&p, 0.0) {
            Ok((mut s, _)) => {
                let mut v = Vec::new();
                let mut out = Vec::new();
                while out.len() < 48000 * 2 * 20 && s.read(&mut v) { out.append(&mut v); }
                let el = t.elapsed().as_secs_f64();
                let x: Vec<f32> = out.iter().step_by(2).copied().collect();
                eprintln!("{}: {:?} / {:.1}s, rms {:.4}, peak {:.3}, {:.0}x", p.display(), i.as_ref().map(|i| (&i.title, &i.album)), i.as_ref().map_or(0.0, |i| i.secs), rms(&x), out.iter().fold(0f32, |m, &v| m.max(v.abs())), (out.len() / 2) as f64 / 48000.0 / el);
            }
            Err(e) => eprintln!("{}: {e}", p.display()),
        }
    }
}
