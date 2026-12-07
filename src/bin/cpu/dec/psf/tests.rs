//! PSF tests on synthetic programs (no game data): a small MIPS assembler below writes the CPU checks and little
//! drivers that program the SPU directly (ADPCM uploaded by DMA, voices keyed on, reverb set up), packed into PSF files
//! (stored zlib) in the temp folder. PSF_DECODE=<file>=<out.f32>;… and PSF_PROBE=<file>;… run the real thing on files
//! (`cargo test --release psf::tests::real_files -- --ignored --nocapture`).
use super::bios::EXIT_ADDR;
use super::cpu::CLOCK;
use super::*;

// ---------------------------------------------------------------- a MIPS assembler

const ZERO: u32 = 0;
const V0: u32 = 2;
const A0: u32 = 4;
const A1: u32 = 5;
const A2: u32 = 6;
const A3: u32 = 7;
const T0: u32 = 8;
const T1: u32 = 9;
const T2: u32 = 10;
const T3: u32 = 11;
const T4: u32 = 12;
const T5: u32 = 13;
const T6: u32 = 14;
const T7: u32 = 15;
const S0: u32 = 16;
const S1: u32 = 17;
const K0: u32 = 26;
const K1: u32 = 27;
const RA: u32 = 31;

fn rtype(f: u32, rs: u32, rt: u32, rd: u32, sa: u32) -> u32 { (rs << 21) | (rt << 16) | (rd << 11) | (sa << 6) | f }
fn itype(op: u32, rs: u32, rt: u32, imm: i32) -> u32 { (op << 26) | (rs << 21) | (rt << 16) | (imm as u32 & 0xFFFF) }

/// Code at an address, with labels resolved when the code is done.
struct Asm {
    base: u32,
    w: Vec<u32>,
    /// (word index, label, kind: 0 branch offset, 1 jump target)
    fix: Vec<(usize, &'static str, u8)>,
    labels: Vec<(&'static str, u32)>,
}

#[allow(dead_code)]
impl Asm {
    fn new(base: u32) -> Asm { Asm { base, w: Vec::new(), fix: Vec::new(), labels: Vec::new() } }
    fn pc(&self) -> u32 { self.base + self.w.len() as u32 * 4 }
    fn e(&mut self, w: u32) -> &mut Self {
        self.w.push(w);
        self
    }
    fn label(&mut self, l: &'static str) -> &mut Self {
        let pc = self.pc();
        self.labels.push((l, pc));
        self
    }
    fn addr(&self, l: &str) -> u32 { self.labels.iter().find(|x| x.0 == l).unwrap_or_else(|| panic!("label {l}")).1 }
    fn done(&mut self) -> Vec<u8> {
        for &(i, l, k) in &self.fix.clone() {
            let t = self.addr(l);
            if k == 0 {
                let off = (t as i64 - (self.base as i64 + i as i64 * 4 + 4)) / 4;
                self.w[i] |= off as u32 & 0xFFFF;
            } else {
                self.w[i] |= (t >> 2) & 0x3FF_FFFF;
            }
        }
        self.w.iter().flat_map(|w| w.to_le_bytes()).collect()
    }
    fn br(&mut self, w: u32, l: &'static str) -> &mut Self {
        self.fix.push((self.w.len(), l, 0));
        self.e(w)
    }
    fn nop(&mut self) -> &mut Self { self.e(0) }
    fn li(&mut self, r: u32, v: u32) -> &mut Self {
        self.e(itype(0x0F, 0, r, (v >> 16) as i32));
        self.e(itype(0x0D, r, r, (v & 0xFFFF) as i32))
    }
    fn addiu(&mut self, rt: u32, rs: u32, i: i32) -> &mut Self { self.e(itype(0x09, rs, rt, i)) }
    fn addi(&mut self, rt: u32, rs: u32, i: i32) -> &mut Self { self.e(itype(0x08, rs, rt, i)) }
    fn addu(&mut self, rd: u32, rs: u32, rt: u32) -> &mut Self { self.e(rtype(0x21, rs, rt, rd, 0)) }
    fn add(&mut self, rd: u32, rs: u32, rt: u32) -> &mut Self { self.e(rtype(0x20, rs, rt, rd, 0)) }
    fn sub(&mut self, rd: u32, rs: u32, rt: u32) -> &mut Self { self.e(rtype(0x22, rs, rt, rd, 0)) }
    fn mult(&mut self, rs: u32, rt: u32) -> &mut Self { self.e(rtype(0x18, rs, rt, 0, 0)) }
    fn multu(&mut self, rs: u32, rt: u32) -> &mut Self { self.e(rtype(0x19, rs, rt, 0, 0)) }
    fn div(&mut self, rs: u32, rt: u32) -> &mut Self { self.e(rtype(0x1A, rs, rt, 0, 0)) }
    fn divu(&mut self, rs: u32, rt: u32) -> &mut Self { self.e(rtype(0x1B, rs, rt, 0, 0)) }
    fn mfhi(&mut self, rd: u32) -> &mut Self { self.e(rtype(0x10, 0, 0, rd, 0)) }
    fn mflo(&mut self, rd: u32) -> &mut Self { self.e(rtype(0x12, 0, 0, rd, 0)) }
    fn lw(&mut self, rt: u32, off: i32, b: u32) -> &mut Self { self.e(itype(0x23, b, rt, off)) }
    fn lwl(&mut self, rt: u32, off: i32, b: u32) -> &mut Self { self.e(itype(0x22, b, rt, off)) }
    fn lwr(&mut self, rt: u32, off: i32, b: u32) -> &mut Self { self.e(itype(0x26, b, rt, off)) }
    fn lhu(&mut self, rt: u32, off: i32, b: u32) -> &mut Self { self.e(itype(0x25, b, rt, off)) }
    fn sw(&mut self, rt: u32, off: i32, b: u32) -> &mut Self { self.e(itype(0x2B, b, rt, off)) }
    fn sh(&mut self, rt: u32, off: i32, b: u32) -> &mut Self { self.e(itype(0x29, b, rt, off)) }
    fn swl(&mut self, rt: u32, off: i32, b: u32) -> &mut Self { self.e(itype(0x2A, b, rt, off)) }
    fn swr(&mut self, rt: u32, off: i32, b: u32) -> &mut Self { self.e(itype(0x2E, b, rt, off)) }
    fn beq(&mut self, rs: u32, rt: u32, l: &'static str) -> &mut Self { self.br(itype(0x04, rs, rt, 0), l) }
    fn bne(&mut self, rs: u32, rt: u32, l: &'static str) -> &mut Self { self.br(itype(0x05, rs, rt, 0), l) }
    fn j(&mut self, l: &'static str) -> &mut Self {
        self.fix.push((self.w.len(), l, 1));
        self.e(0x02 << 26)
    }
    fn jal(&mut self, l: &'static str) -> &mut Self {
        self.fix.push((self.w.len(), l, 1));
        self.e(0x03 << 26)
    }
    fn jr(&mut self, rs: u32) -> &mut Self { self.e(rtype(0x08, rs, 0, 0, 0)) }
    fn jalr(&mut self, rs: u32) -> &mut Self { self.e(rtype(0x09, rs, 0, RA, 0)) }
    fn syscall(&mut self) -> &mut Self { self.e(0x0C) }
    fn mfc0(&mut self, rt: u32, rd: u32) -> &mut Self { self.e((0x10 << 26) | (rt << 16) | (rd << 11)) }
    fn mtc0(&mut self, rt: u32, rd: u32) -> &mut Self { self.e((0x10 << 26) | (4 << 21) | (rt << 16) | (rd << 11)) }
    fn rfe(&mut self) -> &mut Self { self.e(0x4200_0010) }
    /// A BIOS call through gate A0h / B0h / C0h (`li t2, gate; jalr t2; li t1, n`).
    fn bios(&mut self, gate: u32, n: u32) -> &mut Self {
        self.addiu(T2, ZERO, gate as i32);
        self.jalr(T2);
        self.addiu(T1, ZERO, n as i32)
    }
    /// Stores `v` to the 16-bit register at `a` (uses t7).
    fn poke16(&mut self, a: u32, v: u32) -> &mut Self {
        self.li(T7, a);
        self.li(T6, v);
        self.sh(T6, 0, T7)
    }
    fn poke32(&mut self, a: u32, v: u32) -> &mut Self {
        self.li(T7, a);
        self.li(T6, v);
        self.sw(T6, 0, T7)
    }
    /// Spins forever.
    fn forever(&mut self) -> &mut Self {
        self.label("forever");
        self.beq(ZERO, ZERO, "forever");
        self.nop()
    }
}

// ---------------------------------------------------------------- running code

const CODE: u32 = 0x8001_0000;

/// A machine with `code` at CODE, started there.
fn machine_with(code: &[u8]) -> Box<Psx> {
    let mut m = Box::new(Psx::new(60));
    let a = (CODE & 0x1F_FFFF) as usize;
    m.ram[a..a + code.len()].copy_from_slice(code);
    m.boot(CODE, 0x801F_FF00, 0);
    m
}
fn r32(m: &mut Psx, a: u32) -> u32 { m.read32(a) }

/// Runs a program to its end (it returns to the exit trap) and gives the machine.
fn run_prog(a: &mut Asm) -> Box<Psx> {
    a.jr(RA).nop();
    let code = a.done();
    let mut m = machine_with(&code);
    for _ in 0..1000 {
        m.run(m.cycles + 10_000);
        if m.pc == EXIT_ADDR || m.cur == EXIT_ADDR { break; }
    }
    assert!(m.cur == EXIT_ADDR, "program didn't finish (pc {:08X})", m.pc);
    m
}

#[test]
fn delay_slots() {
    let mut a = Asm::new(CODE);
    a.li(T0, 0x8002_0000).li(T1, 0x1234_5678).sw(T1, 0, T0);
    a.addiu(T2, ZERO, 5).lw(T2, 0, T0).addu(T3, T2, ZERO).addu(T4, T2, ZERO);
    // the branch delay slot runs, the instruction after it doesn't
    a.beq(ZERO, ZERO, "over").addiu(T5, ZERO, 7).addiu(T5, ZERO, 9).label("over");
    // an instruction writing the register a load is in flight to wins over the load
    a.lw(T6, 0, T0).addiu(T6, ZERO, 3).nop();
    // two loads to the same register: the second's value
    a.addiu(T7, ZERO, 1).sw(T7, 4, T0).lw(S0, 0, T0).lw(S0, 4, T0).nop().nop();
    // a not-taken branch's slot runs too, and so does jal's link
    a.bne(ZERO, ZERO, "over").addiu(S1, ZERO, 11);
    let m = run_prog(&mut a);
    assert_eq!(m.r[T3 as usize], 5, "load delay: the next instruction sees the old value");
    assert_eq!(m.r[T4 as usize], 0x1234_5678);
    assert_eq!(m.r[T5 as usize], 7);
    assert_eq!(m.r[T6 as usize], 3);
    assert_eq!(m.r[S0 as usize], 1);
    assert_eq!(m.r[S1 as usize], 11);
}

#[test]
fn unaligned_word_access() {
    let mut a = Asm::new(CODE);
    a.li(T0, 0x8002_0000).li(T1, 0x4433_2211).sw(T1, 0, T0).li(T1, 0x8877_6655).sw(T1, 4, T0);
    // the word at +1: LWR then LWL right after (the LWL merges with the LWR still in flight)
    a.lwr(T2, 1, T0).lwl(T2, 4, T0).nop();
    a.lwl(T3, 3, T0).lwr(T3, 0, T0).nop();
    a.li(T4, 0xAABB_CCDD).swr(T4, 9, T0).swl(T4, 12, T0);
    a.li(T5, 0xDEAD_BEEF).lwl(T5, 1, T0).nop();
    let mut m = run_prog(&mut a);
    assert_eq!(m.r[T2 as usize], 0x5544_3322);
    assert_eq!(m.r[T3 as usize], 0x4433_2211);
    assert_eq!(m.r[T5 as usize], 0x2211_BEEF);
    let b: Vec<u8> = (0..8).map(|i| m.read8(0x8002_0008 + i)).collect();
    assert_eq!(b, [0, 0xDD, 0xCC, 0xBB, 0xAA, 0, 0, 0]);
}

#[test]
fn mult_div() {
    let mut a = Asm::new(CODE);
    let mut k = 0;
    let mut case = |a: &mut Asm, x: u32, y: u32, op: fn(&mut Asm, u32, u32) -> &mut Asm| {
        a.li(T0, x).li(T1, y);
        op(a, T0, T1);
        a.mfhi(T2).mflo(T3).li(T4, 0x8003_0000 + k * 8).sw(T2, 0, T4).sw(T3, 4, T4);
        k += 1;
    };
    case(&mut a, -3i32 as u32, 7, Asm::mult);
    case(&mut a, 0xFFFF_FFFF, 2, Asm::multu);
    case(&mut a, 7, -2i32 as u32, Asm::div);
    case(&mut a, 5, 0, Asm::div);
    case(&mut a, -5i32 as u32, 0, Asm::div);
    case(&mut a, 0x8000_0000, 0xFFFF_FFFF, Asm::div);
    case(&mut a, 5, 0, Asm::divu);
    case(&mut a, 100, 7, Asm::divu);
    let mut m = run_prog(&mut a);
    let want: [(u32, u32); 8] = [
        (0xFFFF_FFFF, -21i32 as u32),
        (1, 0xFFFF_FFFE),
        (1, -3i32 as u32),
        (5, 0xFFFF_FFFF),
        (-5i32 as u32, 1),
        (0, 0x8000_0000),
        (5, 0xFFFF_FFFF),
        (2, 14),
    ];
    for (i, w) in want.iter().enumerate() {
        let got = (r32(&mut m, 0x8003_0000 + i as u32 * 8), r32(&mut m, 0x8003_0004 + i as u32 * 8));
        assert_eq!(got, *w, "case {i}");
    }
}

/// A program's own exception handler (in place of the BIOS one): records Cause, EPC, BadVaddr at 80000100h… and
/// carries on at the address the program left at 8000010Ch.
fn handler(a: &mut Asm) {
    a.label("handler");
    a.mfc0(K0, 13).nop().sw(K0, 0x100, ZERO);
    a.mfc0(K0, 14).nop().sw(K0, 0x104, ZERO);
    a.mfc0(K0, 8).nop().sw(K0, 0x108, ZERO);
    a.lw(K1, 0x10C, ZERO).nop().jr(K1).rfe();
}

#[test]
fn exceptions() {
    let mut a = Asm::new(CODE);
    a.j("main").nop();
    handler(&mut a);
    a.label("main");
    // the vector: j handler
    let h = a.addr("handler");
    a.li(T0, 0x8000_0080).li(T1, (0x02 << 26) | ((h >> 2) & 0x3FF_FFFF)).sw(T1, 0, T0).sw(ZERO, 4, T0);
    // overflow: the destination keeps its value
    a.li(T0, 0x7FFF_FFFF).addiu(T1, ZERO, 77);
    let resume = |a: &mut Asm, l: &'static str| {
        a.fix.push((a.w.len(), l, 2));
        a.e(itype(0x0F, 0, T7, 0)).e(itype(0x0D, T7, T7, 0)).sw(T7, 0x10C, ZERO);
    };
    resume(&mut a, "after_ov");
    a.label("ov").addi(T1, T0, 1).label("after_ov");
    a.lw(S0, 0x100, ZERO).lw(S1, 0x104, ZERO).nop();
    a.li(T3, 0x8004_0000).sw(S0, 0, T3).sw(S1, 4, T3);
    // overflow in a branch delay slot: EPC is the branch, BD set
    resume(&mut a, "after_bd");
    a.label("bd").beq(ZERO, ZERO, "after_bd").add(T1, T0, T0).nop().label("after_bd");
    a.lw(S0, 0x100, ZERO).lw(S1, 0x104, ZERO).nop();
    a.sw(S0, 8, T3).sw(S1, 12, T3);
    // a misaligned load: address error, BadVaddr
    resume(&mut a, "after_ad");
    a.li(T4, 0x8002_0002).label("ad").lw(T5, 0, T4).label("after_ad").nop();
    a.lw(S0, 0x100, ZERO).lw(S1, 0x108, ZERO).nop();
    a.sw(S0, 16, T3).sw(S1, 20, T3);
    // SUB overflow
    resume(&mut a, "after_sub");
    a.li(T5, 0x8000_0000).addiu(T6, ZERO, 1).sub(T6, T5, T6).label("after_sub");
    a.lw(S0, 0x100, ZERO).nop().sw(S0, 24, T3).sw(T6, 28, T3);
    let mut code_fix = a.fix.clone();
    code_fix.retain(|f| f.2 == 2);
    a.fix.retain(|f| f.2 != 2);
    for (i, l, _) in code_fix {
        let t = a.addr(l);
        a.w[i] |= t >> 16;
        a.w[i + 1] |= t & 0xFFFF;
    }
    let (ov, bd, ad) = (a.addr("ov"), a.addr("bd"), a.addr("ad"));
    let mut m = run_prog(&mut a);
    let rd = |m: &mut Psx, i: u32| r32(m, 0x8004_0000 + i * 4);
    assert_eq!((rd(&mut m, 0) >> 2) & 31, 12, "overflow code");
    assert_eq!(rd(&mut m, 1), ov, "overflow EPC");
    assert_eq!(m.r[T1 as usize], 77, "an overflowing ADD/ADDI writes nothing");
    assert_eq!(rd(&mut m, 2) >> 31, 1, "BD set");
    assert_eq!(rd(&mut m, 3), bd, "EPC = the branch");
    assert_eq!((rd(&mut m, 4) >> 2) & 31, 4, "address error on load");
    assert_eq!(rd(&mut m, 5), 0x8002_0002);
    assert_eq!((rd(&mut m, 6) >> 2) & 31, 12);
    assert_eq!(rd(&mut m, 7), 1, "SUB overflow leaves rd");
    let _ = ad;
}

#[test]
fn hle_calls() {
    let mut a = Asm::new(CODE);
    // the calls' jalr overwrite ra: keep it in s1
    a.addu(S1, RA, ZERO).li(S0, 0x8005_0000);
    // memset, memcpy, strlen, strcmp, through the A0h gate
    a.or_args(S0, 0x41, 16).bios(0xA0, 0x2B);
    a.addiu(A0, S0, 32).addu(A1, S0, ZERO).addiu(A2, ZERO, 8).bios(0xA0, 0x2A);
    a.sw(ZERO, 40, S0).addiu(A0, S0, 32).bios(0xA0, 0x1B).sw(V0, 100, S0);
    a.addiu(A0, S0, 32).addu(A1, S0, ZERO).bios(0xA0, 0x17).sw(V0, 104, S0);
    // EnterCriticalSection twice (enabled, then not), ExitCriticalSection
    a.addiu(A0, ZERO, 1).syscall().sw(V0, 108, S0);
    a.addiu(A0, ZERO, 1).syscall().sw(V0, 112, S0);
    a.mfc0(T0, 12).nop().sw(T0, 116, S0);
    a.addiu(A0, ZERO, 2).syscall();
    a.mfc0(T0, 12).nop().sw(T0, 120, S0);
    // malloc from InitHeap
    a.li(A0, 0x8010_0000).li(A1, 0x1000).bios(0xA0, 0x39);
    a.addiu(A0, ZERO, 100).bios(0xA0, 0x33).sw(V0, 124, S0);
    a.addiu(A0, ZERO, 100).bios(0xA0, 0x33).sw(V0, 128, S0);
    a.addu(RA, S1, ZERO);
    let mut m = run_prog(&mut a);
    let rd = |m: &mut Psx, o: u32| r32(m, 0x8005_0000 + o);
    assert_eq!(rd(&mut m, 0), 0x4141_4141);
    assert_eq!(rd(&mut m, 32), 0x4141_4141);
    assert_eq!(rd(&mut m, 100), 8, "strlen");
    assert_eq!(rd(&mut m, 104), (-0x41i32) as u32, "strcmp");
    assert_eq!(rd(&mut m, 108), 1);
    assert_eq!(rd(&mut m, 112), 0);
    assert_eq!(rd(&mut m, 116) & 0x401, 0);
    assert_eq!(rd(&mut m, 120) & 0x401, 0x401);
    assert_eq!(rd(&mut m, 124), 0x8010_0000);
    assert_eq!(rd(&mut m, 128), 0x8010_0068);
}

#[allow(dead_code)]
impl Asm {
    /// a0 = base, a1 = byte, a2 = count
    fn or_args(&mut self, base: u32, byte: u32, n: u32) -> &mut Self {
        self.addu(A0, base, ZERO).addiu(A1, ZERO, byte as i32).addiu(A2, ZERO, n as i32)
    }
}

/// Counts root counter 2 interrupts delivered to an event callback (libsnd's way: SetRCnt(RCntCNT2, 44E8h,
/// RCntMdINTR) is 240 Hz), and VBlanks to a HookEntryInt handler acknowledging them itself (libetc's way).
#[test]
fn interrupts_events_and_hook() {
    let mut a = Asm::new(CODE);
    a.j("main").nop();
    // the event callback: count at 80060000h
    a.label("cb").li(T0, 0x8006_0000).lw(T1, 0, T0).nop().addiu(T1, T1, 1).sw(T1, 0, T0).jr(RA).nop();
    // the custom exit (runs after every interrupt): on a VBlank, count at 80060004h and acknowledge it; then
    // ReturnFromException
    a.label("hook").li(T0, 0x1F80_1070).lw(T1, 0, T0).nop().e(itype(0x0C, T1, T1, 1)).beq(T1, ZERO, "hook_out").nop();
    a.li(T1, !1).sw(T1, 0, T0);
    a.li(T0, 0x8006_0000).lw(T1, 4, T0).nop().addiu(T1, T1, 1).sw(T1, 4, T0);
    a.label("hook_out").bios(0xB0, 0x17);
    a.label("main");
    // OpenEvent(F2000002h, 2, 1000h, cb), EnableEvent
    a.li(A0, 0xF200_0002).addiu(A1, ZERO, 2).li(A2, 0x1000);
    let cb = a.addr("cb");
    a.li(A3, cb).bios(0xB0, 0x08).addu(A0, V0, ZERO).bios(0xB0, 0x0C);
    a.li(A0, 0xF200_0002).li(A1, 0x44E8).li(A2, 0x1000).bios(0xB0, 0x02);
    a.li(A0, 0xF200_0002).bios(0xB0, 0x04);
    // the hook's jmp_buf at 80061000h: ra = hook, sp
    let hook = a.addr("hook");
    a.li(T0, 0x8006_1000).li(T1, hook).sw(T1, 0, T0).li(T1, 0x8007_0000).sw(T1, 4, T0);
    a.addu(A0, T0, ZERO).bios(0xB0, 0x19);
    a.addiu(A0, ZERO, 3).addiu(A1, ZERO, 0).bios(0xC0, 0x0A);
    a.poke32(0x1F80_1074, 0x41);
    a.forever();
    let code = a.done();
    let mut m = machine_with(&code);
    m.run(CLOCK * 2);
    let (rc, vb) = (r32(&mut m, 0x8006_0000), r32(&mut m, 0x8006_0004));
    assert!((479..=481).contains(&rc), "root counter 2 callbacks in 2 s: {rc}");
    assert!((119..=120).contains(&vb), "VBlanks in 2 s: {vb}");
}

// ---------------------------------------------------------------- PSF files

fn zlib_stored(d: &[u8]) -> Vec<u8> {
    let mut o = vec![0x78, 0x01];
    let chunks: Vec<&[u8]> = if d.is_empty() { vec![&[][..]] } else { d.chunks(65535).collect() };
    for (i, c) in chunks.iter().enumerate() {
        o.push((i + 1 == chunks.len()) as u8);
        o.extend_from_slice(&(c.len() as u16).to_le_bytes());
        o.extend_from_slice(&(!(c.len() as u16)).to_le_bytes());
        o.extend_from_slice(c);
    }
    let (mut s1, mut s2) = (1u32, 0u32);
    for &b in d {
        s1 = (s1 + b as u32) % 65521;
        s2 = (s2 + s1) % 65521;
    }
    o.extend_from_slice(&((s2 << 16) | s1).to_be_bytes());
    o
}

/// A PS-X EXE: `text` loaded at `addr`, started at `pc`.
fn exe(addr: u32, pc: u32, text: &[u8], region: &str) -> Vec<u8> {
    let mut e = vec![0u8; 0x800];
    e[..8].copy_from_slice(b"PS-X EXE");
    e[0x10..0x14].copy_from_slice(&pc.to_le_bytes());
    e[0x18..0x1C].copy_from_slice(&addr.to_le_bytes());
    e[0x1C..0x20].copy_from_slice(&(text.len() as u32).to_le_bytes());
    e[0x30..0x34].copy_from_slice(&0x801F_FFF0u32.to_le_bytes());
    let r = format!("Sony Computer Entertainment Inc. for {region} area");
    e[0x4C..0x4C + r.len()].copy_from_slice(r.as_bytes());
    e.extend_from_slice(text);
    e
}

fn psf_file(exe: &[u8], tags: &str) -> Vec<u8> {
    let z = if exe.is_empty() { Vec::new() } else { zlib_stored(exe) };
    let mut f = b"PSF\x01".to_vec();
    f.extend_from_slice(&0u32.to_le_bytes());
    f.extend_from_slice(&(z.len() as u32).to_le_bytes());
    f.extend_from_slice(&crc32(&z).to_le_bytes());
    f.extend_from_slice(&z);
    if !tags.is_empty() {
        f.extend_from_slice(b"[TAG]");
        f.extend_from_slice(tags.as_bytes());
    }
    f
}

fn temp_dir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("grovr_psf_test_{}_{name}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}
fn temp(name: &str, bytes: &[u8]) -> std::path::PathBuf {
    let p = temp_dir("files").join(name);
    std::fs::write(&p, bytes).unwrap();
    p
}

/// ADPCM blocks (filter 0, shift 0) of `s` (16-bit samples, rounded to the 4096 steps that allows); the last block
/// gets `last_flags`, the first the loop-start flag.
fn adpcm(s: &[i32], last_flags: u8) -> Vec<u8> {
    let blocks = s.len().div_ceil(28);
    let mut o = Vec::new();
    for b in 0..blocks {
        o.push(0x00);
        let mut f = if b == 0 { 4 } else { 0 };
        if b + 1 == blocks { f |= last_flags; }
        o.push(f);
        for k in 0..14 {
            let nib = |i: usize| ((s.get(b * 28 + i).copied().unwrap_or(0) as f64 / 4096.0).round().clamp(-8.0, 7.0) as i32 & 15) as u8;
            o.push(nib(k * 2) | (nib(k * 2 + 1) << 4));
        }
    }
    o
}

/// One period of a sine over 28 samples, as a looping block.
fn sine_block() -> Vec<u8> {
    let s: Vec<i32> = (0..28).map(|i| ((i as f64 * std::f64::consts::TAU / 28.0).sin() * 28000.0) as i32).collect();
    adpcm(&s, 3)
}

const SAMPLE_RAM: u32 = 0x8002_0000;
const SPU: u32 = 0x1F80_1C00;

/// Uploads `len` bytes at SAMPLE_RAM to sound RAM 1000h by DMA (SPU transfer mode 2), the SPU on and unmuted.
fn upload_dma(a: &mut Asm, len: u32) {
    a.poke16(SPU + 0x1AA, 0xC020).poke16(SPU + 0x1A6, 0x1000 / 8);
    a.poke32(0x1F80_10C0, SAMPLE_RAM).poke32(0x1F80_10C4, ((len.div_ceil(64)) << 16) | 16).poke32(0x1F80_10C8, 0x0100_0201);
    a.poke16(SPU + 0x1AA, 0xC000).poke16(SPU + 0x180, 0x3FFF).poke16(SPU + 0x182, 0x3FFF);
}

/// Voice v: full volume, `pitch`, the sample at 1000h, ADSR (attack fast, sustain at full, release fast).
fn voice(a: &mut Asm, v: u32, pitch: u32) {
    let b = SPU + v * 16;
    a.poke16(b, 0x3FFF).poke16(b + 2, 0x3FFF).poke16(b + 4, pitch).poke16(b + 6, 0x1000 / 8);
    a.poke16(b + 8, 0x00FF).poke16(b + 10, 0x1FC2);
}

/// A PSF that plays a sine on voice 0 at `pitch` (the pitch read from 80030000h when `pitch` is None).
fn tone_psf(pitch: Option<u32>, tags: &str) -> Vec<u8> {
    let mut a = Asm::new(CODE);
    upload_dma(&mut a, 16);
    voice(&mut a, 0, pitch.unwrap_or(0));
    if pitch.is_none() { a.li(T0, 0x8003_0000).lw(T1, 0, T0).li(T7, SPU + 4).sh(T1, 0, T7); }
    a.poke16(SPU + 0x188, 1);
    a.forever();
    let mut text = a.done();
    text.resize((SAMPLE_RAM - CODE) as usize, 0);
    text.extend_from_slice(&sine_block());
    psf_file(&exe(CODE, CODE, &text, "North America"), tags)
}

fn decode(path: &Path, at: f64, frames: usize) -> (Vec<f32>, u64) {
    let (mut s, k) = open(path, at).unwrap();
    let mut out = Vec::new();
    while out.len() < frames * 2 && s.read(&mut out) {}
    out.truncate(frames * 2);
    (out, k)
}

/// The strongest frequency in a mono signal, by a DFT scan (coarse, then 1 Hz steps around the peak).
fn peak_hz(x: &[f32]) -> f64 {
    let mag = |f: f64| {
        let (mut re, mut im) = (0f64, 0f64);
        for (i, &v) in x.iter().enumerate() {
            let p = std::f64::consts::TAU * f * i as f64 / RATE as f64;
            re += v as f64 * p.cos();
            im += v as f64 * p.sin();
        }
        re * re + im * im
    };
    let coarse = (2..800).map(|k| k as f64 * 25.0).max_by(|a, b| mag(*a).total_cmp(&mag(*b))).unwrap();
    ((coarse - 30.0) as i64..=(coarse + 30.0) as i64).map(|f| f as f64).max_by(|a, b| mag(*a).total_cmp(&mag(*b))).unwrap()
}

fn left(s: &[f32]) -> Vec<f32> { s.chunks(2).map(|c| c[0]).collect() }
fn rms(s: &[f32]) -> f64 { (s.iter().map(|&v| (v as f64).powi(2)).sum::<f64>() / s.len().max(1) as f64).sqrt() }

#[test]
fn tone_pitch() {
    for (pitch, want) in [(0x1000u32, 1575.0), (0x0800, 787.5), (0x2000, 3150.0), (0x0400, 393.75)] {
        let p = temp(&format!("tone_{pitch:x}.psf"), &tone_psf(Some(pitch), ""));
        let (s, _) = decode(&p, 0.5, 8820);
        let f = peak_hz(&left(&s));
        assert!((f - want).abs() <= 2.0, "pitch {pitch:04X}: peak {f} Hz, want {want}");
        assert!(rms(&s) > 0.1, "the tone is loud");
    }
}

#[test]
fn adsr_shape() {
    let mut s = spu::Spu::new();
    s.ram[0x1000..0x1010].copy_from_slice(&sine_block());
    s.write(0x1AA, 0xC000);
    // attack linear, shift 10 step 0 (+14 a sample); decay shift 8 to sustain level 8 (4800h); sustain held;
    // release linear shift 12 (−8 every other sample)
    for (o, v) in [(0x0, 0x3FFF), (0x2, 0x3FFF), (0x4, 0x1000), (0x6, 0x200), (0x8, 0x2888), (0xA, 0x1FCC)] { s.write(o, v); }
    s.write(0x188, 1);
    let mut lv = Vec::new();
    for _ in 0..3000 {
        s.tick();
        lv.push(s.voices[0].level);
    }
    let top = lv.iter().position(|&l| l == 0x7FFF).expect("attack reaches the top");
    assert!((2339..=2342).contains(&top), "attack took {top} samples");
    assert!(lv[..top].windows(2).all(|w| w[1] == w[0] + 14), "linear attack");
    // the exponential decay stops at the first step at or below the sustain level
    let sus = *lv.last().unwrap();
    assert!((0x4800 - 40..=0x4800).contains(&sus), "sustain level {sus:X}");
    assert!(lv[top..].windows(2).all(|w| w[1] <= w[0]), "decay falls");
    assert_eq!(s.voices[0].phase, spu::Phase::Sustain);
    s.write(0x18C, 1);
    let mut n = 0usize;
    while s.voices[0].level > 0 && n < 100_000 {
        s.tick();
        n += 1;
    }
    let want = (sus as usize).div_ceil(8) * 2;
    assert!(n.abs_diff(want) <= 2, "release took {n} samples, want {want}");
    assert_eq!(s.voices[0].phase, spu::Phase::Off);
}

#[test]
fn noise_and_pitch_modulation() {
    let mut s = spu::Spu::new();
    s.ram[0x1000..0x1010].copy_from_slice(&sine_block());
    s.write(0x1AA, 0xC000 | (0xF << 10));
    s.write(0x180, 0x3FFF);
    s.write(0x182, 0x3FFF);
    let setup = |s: &mut spu::Spu, v: usize, pitch: u16, vol: u16| {
        for (o, x) in [(0x0, vol), (0x2, vol), (0x4, pitch), (0x6, 0x200), (0x8, 0x00FF), (0xA, 0x1FC2)] { s.write(v * 16 + o, x); }
    };
    // noise on voice 0: no tone, many sign changes
    s.write(0x194, 1);
    setup(&mut s, 0, 0x1000, 0x3FFF);
    s.write(0x188, 1);
    let out: Vec<i16> = (0..4410).map(|_| s.tick().0).collect();
    let flips = out.windows(2).filter(|w| (w[0] < 0) != (w[1] < 0)).count();
    assert!(flips > 500 && out.iter().any(|&x| x.abs() > 1000), "noise: {flips} sign changes");
    // pitch modulation: voice 1 bent by a slow voice 0 (silent at its volume 0) versus plain
    let run = |pmon: bool| {
        let mut s = spu::Spu::new();
        s.ram[0x1000..0x1010].copy_from_slice(&sine_block());
        s.write(0x1AA, 0xC000);
        s.write(0x180, 0x3FFF);
        s.write(0x182, 0x3FFF);
        setup(&mut s, 0, 0x0080, 0);
        setup(&mut s, 1, 0x1000, 0x3FFF);
        if pmon { s.write(0x190, 2); }
        s.write(0x188, 3);
        (0..44100).map(|_| s.tick().0 as f32 / 32768.0).collect::<Vec<f32>>()
    };
    let (plain, bent) = (run(false), run(true));
    assert!((peak_hz(&plain[4410..13230]) - 1575.0).abs() <= 2.0);
    // the modulator swings ±28000, so the carrier's pitch sweeps between ~0.15× and ~1.85× its own (31.5 crossings
    // per 10 ms unmodulated)
    let zc = |x: &[f32]| x.windows(2).filter(|w| (w[0] < 0.0) != (w[1] < 0.0)).count();
    let segs: Vec<usize> = bent.chunks(441).map(zc).collect();
    let (lo, hi) = (*segs.iter().min().unwrap(), *segs.iter().max().unwrap());
    assert!(lo < 18 && hi > 44, "modulated zero crossings per 10 ms: {lo}…{hi}");
}

/// A short note (voice 0 plays its sample once, no repeat) with reverb on or off; the RMS after the note.
fn reverb_tail(on: bool) -> f64 {
    let mut a = Asm::new(CODE);
    upload_dma(&mut a, 16 * 40);
    voice(&mut a, 0, 0x1000);
    if on {
        // a work area of 0x10000 bytes at 70000h, a made-up hall: long comb taps, two all-passes
        let regs: [u32; 32] = [
            0x00E3, 0x00A9, 0x6F60, 0x4FA8, 0xBCE0, 0x4510, 0xBEF0, 0xB4C0, 0x5280, 0x4EC0, 0x0904, 0x076B, 0x0824, 0x065F, 0x07A2,
            0x0616, 0x076C, 0x05ED, 0x05EC, 0x042E, 0x050F, 0x0305, 0x0462, 0x02B7, 0x042F, 0x0265, 0x0264, 0x01B2, 0x0100, 0x0080,
            0x5000, 0x5000,
        ];
        for (i, &v) in regs.iter().enumerate() { a.poke16(SPU + 0x1C0 + i as u32 * 2, v); }
        a.poke16(SPU + 0x1A2, 0xE000).poke16(SPU + 0x184, 0x4000).poke16(SPU + 0x186, 0x4000);
        a.poke16(SPU + 0x198, 1).poke16(SPU + 0x1AA, 0xC080);
    }
    a.poke16(SPU + 0x188, 1);
    a.forever();
    let mut text = a.done();
    text.resize((SAMPLE_RAM - CODE) as usize, 0);
    // 40 blocks of a decaying sine, ending without a repeat: the voice stops after ~25 ms
    let s: Vec<i32> = (0..28 * 40).map(|i| ((i as f64 * std::f64::consts::TAU / 28.0).sin() * 28000.0) as i32).collect();
    text.extend_from_slice(&adpcm(&s, 1));
    let p = temp(&format!("reverb_{on}.psf"), &psf_file(&exe(CODE, CODE, &text, "Japan"), "length=0:03"));
    let (out, _) = decode(&p, 0.0, 44100 * 2);
    let note = rms(&out[..2 * 1000]);
    assert!(note > 0.05, "the note plays");
    rms(&out[2 * 22050..2 * 66150])
}

#[test]
fn reverb_tail_rings() {
    let dry = reverb_tail(false);
    let wet = reverb_tail(true);
    assert_eq!(dry, 0.0, "without reverb the note is gone");
    assert!(wet > 1e-4, "reverb tail RMS {wet}");
}

#[test]
fn tags_probe_and_timing() {
    let tags = "title=Song One\nartist=Someone\ngame=A Game\nyear=1998\ngenre=Game\nlength=1:02.5\nfade=3\ncomment=line 1\ncomment=line 2\n";
    let p = temp("tags.psf", &tone_psf(Some(0x1000), tags));
    let i = probe(&p).unwrap();
    assert_eq!((i.title.as_str(), i.artist.as_str(), i.album.as_str(), i.year.as_str(), i.genre.as_str()), ("Song One", "Someone", "A Game", "1998", "Game"));
    assert!((i.secs - 65.5).abs() < 1e-9, "secs {}", i.secs);
    let t = parse_tags(tags.as_bytes());
    assert_eq!(tag(&t, "comment"), Some("line 1\nline 2"));
    assert_eq!(parse_time("1:02:03.5"), Some(3_723_500));
    assert_eq!(parse_time("4,25"), Some(4250));
    assert_eq!(parse_time("x"), None);
    // untagged: 2:50 + 10 s
    let p = temp("untagged.psf", &tone_psf(Some(0x1000), ""));
    assert!((probe(&p).unwrap().secs - 180.0).abs() < 1e-9);
    assert!(super::super::claims(&p));
    // not a PSF / damaged
    let bad = temp("bad.psf", b"PSF\x02 nope");
    assert!(open(&bad, 0.0).is_err());
    let mut f = tone_psf(Some(0x1000), "");
    f[0x20] ^= 1;
    assert!(open(&temp("crc.psf", &f), 0.0).is_err());
}

#[test]
fn fade_and_volume() {
    let p = temp("fade.psf", &tone_psf(Some(0x1000), "length=0:01\nfade=0:01\n"));
    let (mut s, _) = open(&p, 0.0).unwrap();
    let mut out = Vec::new();
    while s.read(&mut out) {}
    assert_eq!(out.len(), 2 * 88200, "length + fade");
    let l = left(&out);
    let (a, b, c) = (rms(&l[22050..44100]), rms(&l[55125..66150]), rms(&l[86000..88200]));
    assert!(a > 0.1 && (b / a - 0.625).abs() < 0.05 && c < a * 0.06, "fade: {a} {b} {c}");
    let p2 = temp("vol.psf", &tone_psf(Some(0x1000), "length=0:01\nfade=0\nvolume=0.5\n"));
    let (v, _) = decode(&p2, 0.0, 44100);
    assert!((rms(&left(&v)[22050..]) / a - 0.5).abs() < 0.01);
}

#[test]
fn minipsf_libraries() {
    let d = temp_dir("lib");
    // the library: the driver, reading its pitch from 80030000h
    std::fs::write(d.join("drv.psflib"), tone_psf(None, "")).unwrap();
    let data = |pitch: u32| exe(0x8003_0000, 0, &pitch.to_le_bytes(), "");
    std::fs::write(d.join("a.minipsf"), psf_file(&data(0x2000), "_lib=drv.psflib\ntitle=A")).unwrap();
    // _lib2 loads after the file's own program, so its pitch wins
    std::fs::write(d.join("over.psflib"), psf_file(&data(0x0800), "")).unwrap();
    std::fs::write(d.join("b.minipsf"), psf_file(&data(0x2000), "_lib=drv.psflib\n_lib2=over.psflib")).unwrap();
    // a minipsf with no program of its own; a library loop; a missing library
    std::fs::write(d.join("c.minipsf"), psf_file(&[], "_lib=drv.psflib")).unwrap();
    std::fs::write(d.join("loop.minipsf"), psf_file(&data(0x1000), "_lib=loop.minipsf")).unwrap();
    std::fs::write(d.join("missing.minipsf"), psf_file(&data(0x1000), "_lib=nope.psflib")).unwrap();
    let hz = |f: &str| peak_hz(&left(&decode(&d.join(f), 0.3, 4410).0));
    assert!((hz("a.minipsf") - 3150.0).abs() <= 2.0);
    assert!((hz("b.minipsf") - 787.5).abs() <= 2.0);
    assert!(rms(&decode(&d.join("c.minipsf"), 0.3, 4410).0) == 0.0, "pitch 0: silence");
    assert!(open(&d.join("loop.minipsf"), 0.0).is_err());
    assert!(open(&d.join("missing.minipsf"), 0.0).is_err());
    assert_eq!(probe(&d.join("a.minipsf")).unwrap().title, "A");
    assert!(!super::super::claims(&d.join("drv.psflib")), "a library isn't a track");
}

#[test]
fn refresh_rate_from_region_and_tag() {
    // a driver counting VBlanks (BIOS events for RCnt 3) at 80060000h
    let mk = |region: &str, tags: &str| {
        let mut a = Asm::new(CODE);
        a.j("main").nop();
        a.label("cb").li(T0, 0x8006_0000).lw(T1, 0, T0).nop().addiu(T1, T1, 1).sw(T1, 0, T0).jr(RA).nop();
        a.label("main").li(A0, 0xF200_0003).addiu(A1, ZERO, 2).li(A2, 0x1000);
        let cb = a.addr("cb");
        a.li(A3, cb).bios(0xB0, 0x08).addu(A0, V0, ZERO).bios(0xB0, 0x0C);
        a.li(A0, 0xF200_0003).bios(0xB0, 0x04);
        a.forever();
        psf_file(&exe(CODE, CODE, &a.done(), region), tags)
    };
    for (region, tags, want) in [("Europe", "", 50), ("Japan", "", 60), ("Europe", "_refresh=60", 60), ("North America", "_refresh=50", 50)] {
        let p = temp(&format!("rate_{region}_{}.psf", tags.len()), &mk(region, tags));
        let (mut m, _) = machine(&p).unwrap();
        m.run(CLOCK);
        let n = r32(&mut m, 0x8006_0000);
        assert!(n.abs_diff(want) <= 1, "{region} {tags}: {n} VBlanks");
    }
}

/// A little tune: a 240 Hz root counter callback that every 24 ticks keys on voice (tick / 24) % 4 at a rising pitch;
/// the main program waits in a loop.
fn tune_psf() -> Vec<u8> {
    let mut a = Asm::new(CODE);
    a.j("main").nop();
    a.label("cb");
    a.li(S0, 0x8006_0000).lw(T0, 0, S0).nop().addiu(T0, T0, 1).sw(T0, 0, S0);
    a.addiu(T1, ZERO, 24).divu(T0, T1).mfhi(T2).mflo(T3).bne(T2, ZERO, "cb_end").nop();
    // voice = tick/24 & 3, pitch = 0x400 + (tick/24 & 15) * 0x100
    a.e(itype(0x0C, T3, T4, 3)).e(itype(0x0C, T3, T5, 15)).e(rtype(0x00, 0, T5, T5, 8)).addiu(T5, T5, 0x400);
    a.e(rtype(0x00, 0, T4, T6, 4)).li(T7, SPU + 4).addu(T7, T7, T6).sh(T5, 0, T7);
    a.addiu(T6, ZERO, 1).e(rtype(0x04, T4, T6, T6, 0)).li(T7, SPU + 0x188).sh(T6, 0, T7);
    a.label("cb_end").jr(RA).nop();
    a.label("main");
    upload_dma(&mut a, 16);
    for v in 0..4 { voice(&mut a, v, 0x1000); }
    a.li(A0, 0xF200_0002).addiu(A1, ZERO, 2).li(A2, 0x1000);
    let cb = a.addr("cb");
    a.li(A3, cb).bios(0xB0, 0x08).addu(A0, V0, ZERO).bios(0xB0, 0x0C);
    a.li(A0, 0xF200_0002).li(A1, 0x44E8).li(A2, 0x1000).bios(0xB0, 0x02);
    a.li(A0, 0xF200_0002).bios(0xB0, 0x04);
    a.forever();
    let mut text = a.done();
    text.resize((SAMPLE_RAM - CODE) as usize, 0);
    text.extend_from_slice(&sine_block());
    psf_file(&exe(CODE, CODE, &text, "Japan"), "title=Tune\nlength=1:20\nfade=0:02\n")
}

#[test]
fn seek_lands_on_the_frame() {
    let p = temp("tune.psf", &tune_psf());
    let (full, _) = decode(&p, 0.0, 44100 * 4);
    assert!(rms(&full[2 * 44100..]) > 0.05);
    for at in [0.0, 0.5, 1.2345, 3.0] {
        let (s, k) = decode(&p, at, 20000);
        assert_eq!(k, (at * 44100f64).round() as u64);
        let from = k as usize * 2;
        assert!(s == full[from..from + s.len()], "seek to {at}");
    }
    // a long track: seeks after 30 s start from a snapshot, and land on the same frames
    let p = temp("tune_long.psf", &tune_psf());
    let (full, _) = decode(&p, 0.0, 44100 * 71);
    let (s, k) = decode(&p, 65.4321, 30000);
    assert!(s.len() == 60000 && s == full[k as usize * 2..k as usize * 2 + s.len()], "seek from a snapshot");
    let (s, k) = decode(&p, 31.0, 30000);
    assert!(s == full[k as usize * 2..k as usize * 2 + s.len()], "seek from a snapshot");
    // past the end: nothing left
    let (mut s, k) = open(&p, 1e9).unwrap();
    assert_eq!(k, 82 * 44100);
    assert!(!s.read(&mut Vec::new()));
}

#[test]
fn decodes_faster_than_real_time() {
    let p = temp("speed.psf", &tune_psf());
    let t = std::time::Instant::now();
    let (s, _) = decode(&p, 0.0, 44100 * 20);
    let secs = t.elapsed().as_secs_f64();
    assert!(rms(&s) > 0.01);
    eprintln!("PSF synthetic tune: 20 s decoded in {secs:.3} s ({:.0}× real time)", 20.0 / secs);
    // and a driver that never idles (a busy counting loop in main): the CPU emulated flat out
    let mut a = Asm::new(CODE);
    upload_dma(&mut a, 16);
    voice(&mut a, 0, 0x1000);
    a.poke16(SPU + 0x188, 1).label("busy").addiu(T0, T0, 1).beq(ZERO, ZERO, "busy").nop();
    let mut text = a.done();
    text.resize((SAMPLE_RAM - CODE) as usize, 0);
    text.extend_from_slice(&sine_block());
    let p = temp("busy.psf", &psf_file(&exe(CODE, CODE, &text, "Japan"), ""));
    let t = std::time::Instant::now();
    decode(&p, 0.0, 44100 * 5);
    let busy = t.elapsed().as_secs_f64();
    eprintln!("PSF busy-looping driver: 5 s decoded in {busy:.3} s ({:.0}× real time)", 5.0 / busy);
    assert!(secs < 20.0 / 4.0 && busy < 5.0 / 2.0);
}

/// Real rips: PSF_DECODE="<file>=<out.f32>;…" writes the decoded float samples, PSF_PROBE="<file>;…" prints tags.
#[test]
#[ignore]
fn real_files() {
    for item in std::env::var("PSF_PROBE").unwrap_or_default().split(';').filter(|s| !s.is_empty()) {
        eprintln!("{item}: {:?}", probe(Path::new(item)));
    }
    for item in std::env::var("PSF_DECODE").unwrap_or_default().split(';').filter(|s| !s.is_empty()) {
        let (file, out) = item.split_once('=').expect("<file>=<out>");
        let t = std::time::Instant::now();
        let (mut s, _) = open(Path::new(file), 0.0).unwrap();
        let mut v = Vec::new();
        while s.read(&mut v) {}
        let secs = v.len() as f64 / 2.0 / RATE as f64;
        eprintln!("{file}: {secs:.1} s in {:.2} s, RMS {:.4}", t.elapsed().as_secs_f64(), rms(&v));
        std::fs::write(out, v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>()).unwrap();
    }
}
