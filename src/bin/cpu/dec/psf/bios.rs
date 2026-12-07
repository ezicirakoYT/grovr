//! The BIOS, emulated at the level of its calls (HLE, as PCSX's HLE BIOS and Audio Overload do it): no Sony code runs.
//! The kernel's low RAM gets what programs look at: trap words at the exception vector (80h) and at the A0h / B0h /
//! C0h call gates, and the three function tables (at 200h, 874h and 674h, as on the real BIOS) pointing at one trap
//! word per function. A call through a gate looks its function up in the table, so a program that patched an entry
//! (some libraries hook B0h functions that way) gets its own code.
//!
//! Handled:
//!   A0h  setjmp/longjmp (13h 14h), the string and memory functions (0Eh–11h abs labs atoi atol, 15h–1Fh, 25h–2Eh:
//!        strcat … strrchr, toupper tolower, bcopy bzero bcmp memcpy memset memmove memcmp memchr), rand/srand
//!        (2Fh 30h), the heap (33h malloc, 34h free, 37h calloc, 38h realloc, 39h InitHeap), exit (06h 3Ah);
//!        file and console calls return −1 / 0; FlushCache, CD, GPU and config calls do nothing.
//!   B0h  alloc/free_kernel_memory (00h 01h), the root counters (02h–06h: SetRCnt GetRCnt StartRCnt StopRCnt
//!        ResetRCnt), events (07h DeliverEvent, 08h OpenEvent, 09h CloseEvent, 0Ah WaitEvent, 0Bh TestEvent,
//!        0Ch EnableEvent, 0Dh DisableEvent, 20h UnDeliverEvent), threads (0Eh OpenThread, 0Fh CloseThread,
//!        10h ChangeThread), the pads (12h InitPad, 13h StartPad, 14h StopPad, 5Bh ChangeClearPad: no buttons),
//!        17h ReturnFromException, 18h ResetEntryInt, 19h HookEntryInt, 56h/57h GetC0Table/GetB0Table;
//!        file, memory card and console calls return −1 / 0.
//!   C0h  02h SysEnqIntRP, 03h SysDeqIntRP, 0Ah ChangeClearRCnt; the kernel set-up calls do nothing.
//!   SYSCALL  0 (nothing), 1 EnterCriticalSection, 2 ExitCriticalSection.
//! Anything else returns 0.
//!
//! Interrupts go as on the real kernel: the interrupted registers are saved in the current thread; root counter and
//! VBlank interrupts deliver their events (class F2000000h + counter, spec 2: callbacks run, or the event turns
//! ready) and are acknowledged unless ChangeClearRCnt / ChangeClearPad said not to; then the SysEnqIntRP handler
//! chains (priority 0 first: each element's first function, and its second when the first returned nonzero); then the
//! custom exit set by HookEntryInt (a longjmp, which is how PSY-Q's libetc takes over) or a return from the exception.
//! Callbacks run on the program's code: Rust sets up the call with a return address at a trap word, and picks up
//! where it left off when the trap is reached. Exceptions other than interrupts and syscalls skip the instruction.
use super::cpu::{Psx, TRAP};

/// The trap words' places in low RAM, and the kernel's stack and heap.
const A0_TABLE: u32 = 0x200;
const B0_TABLE: u32 = 0x874;
const C0_TABLE: u32 = 0x674;
const TABLE_LEN: [u32; 3] = [0xC0, 0x60, 0x20];
const STUBS: u32 = 0xE000;
pub const RET_ADDR: u32 = 0x8000_0F00;
pub const EXIT_ADDR: u32 = 0x8000_0F04;
const EXC_STACK: u32 = 0x8000_9FF0;
const KHEAP: (u32, u32) = (0xA000, 0xE000);
/// Trap codes (the low 26 bits of the trap word).
const T_FUNC: u32 = 0;
const T_GATE: u32 = 1 << 16;
const T_EXC: u32 = 2 << 16;
const T_RET: u32 = (2 << 16) | 1;
const T_EXIT: u32 = (2 << 16) | 2;

const TABLES: [u32; 3] = [A0_TABLE, B0_TABLE, C0_TABLE];

/// An event control block (status: 0 free, 1000h disabled, 2000h enabled, 4000h ready).
#[derive(Clone, Copy, Default)]
struct Event {
    class: u32,
    spec: u32,
    mode: u32,
    func: u32,
    status: u32,
}

/// A thread: its registers as saved (SR as an exception leaves it, so restoring pops it).
#[derive(Clone, Copy)]
struct Thread {
    used: bool,
    r: [u32; 32],
    hi: u32,
    lo: u32,
    pc: u32,
    sr: u32,
}

/// What to do when a callback returns to the trap.
#[derive(Clone)]
enum Cont {
    /// the interrupt handler: functions to call in turn ((function, second function to call with its result when
    /// nonzero)), the next one, and the second function waiting for the current call's result
    Irq { calls: Vec<(u32, u32)>, next: usize, then: u32 },
    /// DeliverEvent called by the program: the callbacks left, then back to `ra`
    Deliver { funcs: Vec<u32>, next: usize, ra: u32 },
}

#[derive(Clone)]
pub struct Bios {
    events: [Event; 32],
    threads: [Thread; 8],
    cur: usize,
    in_exc: bool,
    /// the callback stack's depth when the exception came in
    exc_depth: usize,
    conts: Vec<Cont>,
    /// HookEntryInt's jmp_buf (0: none)
    hook: u32,
    clear_rcnt: [bool; 4],
    clear_pad: bool,
    pad: bool,
    chains: [u32; 4],
    /// the heap: blocks (address, size, in use)
    heap: Vec<(u32, u32, bool)>,
    kheap: u32,
    seed: u32,
}

impl Bios {
    pub fn new() -> Bios {
        let t = Thread { used: false, r: [0; 32], hi: 0, lo: 0, pc: 0, sr: 0 };
        let mut threads = [t; 8];
        threads[0].used = true;
        Bios {
            events: [Event::default(); 32],
            threads,
            cur: 0,
            in_exc: false,
            exc_depth: 0,
            conts: Vec::new(),
            hook: 0,
            clear_rcnt: [true; 4],
            clear_pad: true,
            pad: false,
            chains: [0; 4],
            heap: Vec::new(),
            kheap: KHEAP.0,
            seed: 0x2404_0001,
        }
    }
}

fn stub(t: u32, n: u32) -> u32 { 0x8000_0000 | (STUBS + t * 0x400 + n * 4) }

impl Psx {
    /// Writes the kernel's traps and tables, then starts the program at `pc` with its stack and global pointer, and
    /// interrupts enabled (with nothing unmasked yet).
    pub fn boot(&mut self, pc: u32, sp: u32, gp: u32) {
        let w = |ram: &mut [u8], a: u32, v: u32| ram[a as usize..a as usize + 4].copy_from_slice(&v.to_le_bytes());
        w(&mut self.ram[..], 0x80, TRAP | T_EXC);
        for t in 0..3u32 {
            w(&mut self.ram[..], 0xA0 + t * 0x10, TRAP | T_GATE | t);
            for n in 0..TABLE_LEN[t as usize] {
                w(&mut self.ram[..], TABLES[t as usize] + n * 4, stub(t, n));
                w(&mut self.ram[..], stub(t, n) & 0xFFFF, TRAP | T_FUNC | (t << 8) | n);
            }
        }
        w(&mut self.ram[..], RET_ADDR & 0xFFFF, TRAP | T_RET);
        w(&mut self.ram[..], EXIT_ADDR & 0xFFFF, TRAP | T_EXIT);
        self.r = [0; 32];
        self.r[28] = gp;
        self.r[29] = sp;
        self.r[30] = sp;
        self.r[31] = EXIT_ADDR;
        self.pc = pc;
        self.npc = pc.wrapping_add(4);
        self.sr = 0x401;
    }

    fn ret(&mut self, v: u32) {
        self.r[2] = v;
        self.jump(self.r[31]);
    }
    fn jump(&mut self, to: u32) {
        self.pc = to;
        self.npc = to.wrapping_add(4);
        self.delay = false;
    }
    /// Calls the program's function `f` (a0 = `a0`), coming back to the return trap.
    fn guest_call(&mut self, f: u32, a0: u32, sp: u32) {
        self.r[4] = a0;
        self.r[29] = sp;
        self.r[31] = RET_ADDR;
        self.jump(f);
    }
    /// Stays on this call (it blocks), and lets time run to the next event.
    fn block(&mut self) {
        self.jump(self.cur);
        self.cycles = self.cycles.max(self.stop);
    }

    /// A trap word executed.
    pub fn trap(&mut self, code: u32) {
        self.flush_load();
        self.wrote = true;
        match code & 0xFFFF_0000 {
            T_FUNC => self.call((code >> 8) & 3, code & 0xFF),
            T_GATE => {
                let t = code & 3;
                let n = self.r[9];
                if t > 2 || n >= TABLE_LEN[t as usize] { return self.ret(0); }
                let entry = self.read32(TABLES[t as usize] + n * 4);
                if entry & 0x1FFF_FFFF == stub(t, n) & 0x1FFF_FFFF { self.call(t, n) } else { self.jump(entry) }
            }
            _ => match code {
                T_EXC => self.exc(),
                T_RET => self.resume(),
                T_EXIT => self.block(),
                _ => self.exception(10),
            },
        }
    }

    // ---------------------------------------------------------------- guest memory helpers

    fn cstr_len(&mut self, a: u32) -> u32 {
        let mut n = 0;
        while n < 0x10_0000 && self.read8(a.wrapping_add(n)) != 0 { n += 1; }
        n
    }
    fn copy(&mut self, dst: u32, src: u32, n: u32) {
        let n = n.min(RAM_LIMIT);
        if dst > src && dst < src.wrapping_add(n) {
            for i in (0..n).rev() { let b = self.read8(src.wrapping_add(i)); self.write8(dst.wrapping_add(i), b as u32); }
        } else {
            for i in 0..n { let b = self.read8(src.wrapping_add(i)); self.write8(dst.wrapping_add(i), b as u32); }
        }
    }
    fn cmp(&mut self, a: u32, b: u32, n: u32, stop_at_nul: bool) -> u32 {
        for i in 0..n.min(RAM_LIMIT) {
            let (x, y) = (self.read8(a.wrapping_add(i)), self.read8(b.wrapping_add(i)));
            if x != y { return (x as i32 - y as i32) as u32; }
            if stop_at_nul && x == 0 { break; }
        }
        0
    }
    fn atoi(&mut self, a: u32) -> u32 {
        let mut p = a;
        while matches!(self.read8(p), b' ' | b'\t' | b'\n') { p = p.wrapping_add(1); }
        let neg = self.read8(p) == b'-';
        if matches!(self.read8(p), b'-' | b'+') { p = p.wrapping_add(1); }
        let mut v = 0u32;
        for _ in 0..32 {
            let c = self.read8(p);
            if !c.is_ascii_digit() { break; }
            v = v.wrapping_mul(10).wrapping_add((c - b'0') as u32);
            p = p.wrapping_add(1);
        }
        if neg { v.wrapping_neg() } else { v }
    }

    // ---------------------------------------------------------------- the heap

    fn malloc(&mut self, n: u32) -> u32 {
        let n = (n.max(1).saturating_add(7)) & !7;
        let Some(i) = self.bios.heap.iter().position(|b| !b.2 && b.1 >= n) else { return 0 };
        let (a, size, _) = self.bios.heap[i];
        self.bios.heap[i] = (a, n, true);
        if size > n { self.bios.heap.insert(i + 1, (a + n, size - n, false)); }
        a
    }
    fn free(&mut self, a: u32) {
        let h = &mut self.bios.heap;
        let Some(i) = h.iter().position(|b| b.0 == a && b.2) else { return };
        h[i].2 = false;
        if i + 1 < h.len() && !h[i + 1].2 {
            h[i].1 += h[i + 1].1;
            h.remove(i + 1);
        }
        if i > 0 && !h[i - 1].2 {
            h[i - 1].1 += h[i].1;
            h.remove(i);
        }
    }

    // ---------------------------------------------------------------- events

    /// Delivers (class, spec): ready for the waiting kind, and the callbacks of the calling kind into `funcs`.
    fn deliver(&mut self, class: u32, spec: u32, funcs: &mut Vec<u32>) {
        for e in self.bios.events.iter_mut().filter(|e| e.status == 0x2000 && e.class == class && e.spec == spec) {
            if e.mode == 0x2000 {
                e.status = 0x4000;
            } else if e.mode == 0x1000 && e.func != 0 {
                funcs.push(e.func);
            }
        }
    }
    fn event(&mut self, h: u32) -> Option<&mut Event> { self.bios.events.get_mut((h & 0xFFFF) as usize).filter(|e| e.status != 0) }

    // ---------------------------------------------------------------- exceptions

    fn exc(&mut self) {
        match (self.cause >> 2) & 31 {
            0 => {
                let b = &mut self.bios;
                b.threads[b.cur] = Thread { used: true, r: self.r, hi: self.hi, lo: self.lo, pc: self.epc, sr: self.sr };
                b.in_exc = true;
                b.exc_depth = b.conts.len();
                let pending = self.i_stat & self.i_mask;
                let mut funcs = Vec::new();
                for (n, bit) in [(3usize, 1u32), (0, 0x10), (1, 0x20), (2, 0x40)] {
                    if pending & bit == 0 { continue; }
                    self.deliver(0xF200_0000 + n as u32, 2, &mut funcs);
                    if self.bios.clear_rcnt[n] || (n == 3 && self.bios.pad && self.bios.clear_pad) { self.i_stat &= !bit; }
                }
                let mut calls: Vec<(u32, u32)> = funcs.into_iter().map(|f| (f, 0)).collect();
                for prio in 0..4 {
                    let mut e = self.bios.chains[prio];
                    for _ in 0..64 {
                        if e == 0 { break; }
                        let (f2, f1) = (self.read32(e.wrapping_add(4)), self.read32(e.wrapping_add(8)));
                        calls.push((f1, f2));
                        e = self.read32(e);
                    }
                }
                self.bios.conts.push(Cont::Irq { calls, next: 0, then: 0 });
                self.irq_next(0);
            }
            8 => {
                match self.r[4] {
                    1 => {
                        self.r[2] = (self.sr & 0x404 == 0x404) as u32;
                        self.sr &= !0x404;
                    }
                    2 => self.sr |= 0x404,
                    _ => {}
                }
                self.leave(self.epc.wrapping_add(4));
            }
            _ => {
                // anything else: skip the instruction (in a delay slot, the branch with it)
                let skip = if self.cause & 0x8000_0000 != 0 { 8 } else { 4 };
                self.leave(self.epc.wrapping_add(skip));
            }
        }
    }

    /// Back from an exception to `to`: the SR mode stack popped (RFE).
    fn leave(&mut self, to: u32) {
        self.sr = (self.sr & !0xF) | ((self.sr >> 2) & 0xF);
        self.jump(to);
        self.stop = 0;
    }

    /// The interrupt handler's next callback, given the last one's result; at the end, the way out.
    fn irq_next(&mut self, v: u32) {
        let Some(Cont::Irq { calls, mut next, then }) = self.bios.conts.pop() else { return };
        if then != 0 && v != 0 {
            self.bios.conts.push(Cont::Irq { calls, next, then: 0 });
            return self.guest_call(then, v, EXC_STACK);
        }
        while next < calls.len() {
            let (f, f2) = calls[next];
            next += 1;
            if f == 0 { continue; }
            self.bios.conts.push(Cont::Irq { calls, next, then: f2 });
            return self.guest_call(f, 0, EXC_STACK);
        }
        let b = self.bios.hook;
        if b != 0 {
            // the custom exit: longjmp(hook, 1), still in the exception (interrupts off) until ReturnFromException
            self.longjmp(b, 1);
        } else {
            self.return_from_exception();
        }
    }

    fn return_from_exception(&mut self) {
        if !self.bios.in_exc { return self.ret(0); }
        let th = self.bios.threads[self.bios.cur];
        self.r = th.r;
        self.hi = th.hi;
        self.lo = th.lo;
        self.sr = th.sr;
        self.bios.in_exc = false;
        let d = self.bios.exc_depth;
        self.bios.conts.truncate(d);
        self.leave(th.pc);
    }

    /// A callback came back to the return trap.
    fn resume(&mut self) {
        let v = self.r[2];
        match self.bios.conts.last_mut() {
            Some(Cont::Irq { .. }) => self.irq_next(v),
            Some(Cont::Deliver { funcs, next, ra }) => {
                if *next < funcs.len() {
                    let f = funcs[*next];
                    *next += 1;
                    let sp = self.r[29];
                    self.guest_call(f, 0, sp);
                } else {
                    let ra = *ra;
                    self.bios.conts.pop();
                    self.r[31] = ra;
                    self.ret(0);
                }
            }
            None => self.block(),
        }
    }

    fn setjmp(&mut self, b: u32) {
        let regs = [31, 29, 30, 16, 17, 18, 19, 20, 21, 22, 23, 28];
        for (i, &r) in regs.iter().enumerate() { self.write32(b.wrapping_add(i as u32 * 4), self.r[r]); }
    }
    fn longjmp(&mut self, b: u32, v: u32) {
        let regs = [31, 29, 30, 16, 17, 18, 19, 20, 21, 22, 23, 28];
        for (i, &r) in regs.iter().enumerate() { self.r[r] = self.read32(b.wrapping_add(i as u32 * 4)); }
        self.ret(v);
    }

    // ---------------------------------------------------------------- the functions

    fn call(&mut self, t: u32, n: u32) {
        let [a0, a1, a2, a3] = [self.r[4], self.r[5], self.r[6], self.r[7]];
        match (t, n) {
            // ------------------------------------------------ A0h
            (0, 0x00..=0x05) | (0, 0x08) | (0, 0x09) => self.ret(u32::MAX), // open … ioctl, getc, putc
            (0, 0x06) | (0, 0x3A) => self.block(),                          // exit
            (0, 0x0E) | (0, 0x0F) => self.ret((a0 as i32).unsigned_abs()),
            (0, 0x10) | (0, 0x11) => {
                let v = self.atoi(a0);
                self.ret(v)
            }
            (0, 0x13) => {
                self.setjmp(a0);
                self.ret(0)
            }
            (0, 0x14) => self.longjmp(a0, a1),
            (0, 0x15) | (0, 0x16) => {
                // strcat / strncat
                let (d, s) = (self.cstr_len(a0), self.cstr_len(a1));
                let s = if n == 0x16 { s.min(a2) } else { s };
                self.copy(a0.wrapping_add(d), a1, s);
                self.write8(a0.wrapping_add(d + s), 0);
                self.ret(a0)
            }
            (0, 0x17) => {
                let v = self.cmp(a0, a1, u32::MAX, true);
                self.ret(v)
            }
            (0, 0x18) => {
                let v = self.cmp(a0, a1, a2, true);
                self.ret(v)
            }
            (0, 0x19) => {
                let s = self.cstr_len(a1);
                self.copy(a0, a1, s + 1);
                self.ret(a0)
            }
            (0, 0x1A) => {
                // strncpy: pads with zeros
                let s = self.cstr_len(a1).min(a2);
                self.copy(a0, a1, s);
                for i in s..a2.min(RAM_LIMIT) { self.write8(a0.wrapping_add(i), 0); }
                self.ret(a0)
            }
            (0, 0x1B) => {
                let v = self.cstr_len(a0);
                self.ret(v)
            }
            (0, 0x1C..=0x1F) => {
                // index / rindex / strchr / strrchr
                let len = self.cstr_len(a0);
                let c = a1 as u8;
                let mut found = 0;
                for i in 0..=len {
                    if self.read8(a0.wrapping_add(i)) == c {
                        found = a0.wrapping_add(i);
                        if n == 0x1C || n == 0x1E { break; }
                    }
                }
                self.ret(found)
            }
            (0, 0x25) => self.ret((a0 as u8).to_ascii_uppercase() as u32),
            (0, 0x26) => self.ret((a0 as u8).to_ascii_lowercase() as u32),
            (0, 0x27) => {
                // bcopy(src, dst, n)
                self.copy(a1, a0, a2);
                self.ret(0)
            }
            (0, 0x28) => {
                for i in 0..a1.min(RAM_LIMIT) { self.write8(a0.wrapping_add(i), 0); }
                self.ret(0)
            }
            (0, 0x29) | (0, 0x2D) => {
                let v = self.cmp(a0, a1, a2, false);
                self.ret(v)
            }
            (0, 0x2A) | (0, 0x2C) => {
                self.copy(a0, a1, a2);
                self.ret(a0)
            }
            (0, 0x2B) => {
                for i in 0..a2.min(RAM_LIMIT) { self.write8(a0.wrapping_add(i), a1 & 0xFF); }
                self.ret(a0)
            }
            (0, 0x2E) => {
                let mut found = 0;
                for i in 0..a2.min(RAM_LIMIT) {
                    if self.read8(a0.wrapping_add(i)) == a1 as u8 {
                        found = a0.wrapping_add(i);
                        break;
                    }
                }
                self.ret(found)
            }
            (0, 0x2F) => {
                self.bios.seed = self.bios.seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                self.ret((self.bios.seed >> 16) & 0x7FFF)
            }
            (0, 0x30) => {
                self.bios.seed = a0;
                self.ret(0)
            }
            (0, 0x33) => {
                let v = self.malloc(a0);
                self.ret(v)
            }
            (0, 0x34) => {
                self.free(a0);
                self.ret(0)
            }
            (0, 0x37) => {
                let size = a0.saturating_mul(a1);
                let p = self.malloc(size);
                if p != 0 { for i in 0..size.min(RAM_LIMIT) { self.write8(p.wrapping_add(i), 0); } }
                self.ret(p)
            }
            (0, 0x38) => {
                // realloc: a new block with the old contents
                let old = self.bios.heap.iter().find(|b| b.0 == a0 && b.2).map(|b| b.1);
                let p = self.malloc(a1);
                if let (Some(len), true) = (old, p != 0) {
                    self.copy(p, a0, len.min(a1));
                    self.free(a0);
                }
                self.ret(p)
            }
            (0, 0x39) => {
                self.bios.heap = vec![(a0, a1 & !7, false)];
                self.ret(0)
            }
            // ------------------------------------------------ B0h
            (1, 0x00) => {
                let size = (a0.saturating_add(3)) & !3;
                let a = self.bios.kheap;
                if size <= KHEAP.1 - a {
                    self.bios.kheap += size;
                    self.ret(0x8000_0000 | a)
                } else {
                    self.ret(0)
                }
            }
            (1, 0x01) => self.ret(1),
            (1, 0x02) => {
                // SetRCnt(counter, target, flags), the way the real kernel sets the mode register
                let c = (a0 & 3) as usize;
                if c == 3 { return self.ret(0); }
                let mut mode = 0x48 | (a2 >> 4) & 1;
                if a2 & 1 == 0 { mode |= if c == 2 { 0x200 } else { 0x100 }; }
                if a2 & 0x1000 != 0 { mode |= 0x10; }
                self.timer_write(c, 1, 0);
                self.timer_write(c, 2, a1);
                self.timer_write(c, 1, mode);
                self.ret(1)
            }
            (1, 0x03) => {
                let c = (a0 & 3) as usize;
                let v = if c < 3 { self.timer_count(c) } else { 0 };
                self.ret(v)
            }
            (1, 0x04) | (1, 0x05) => {
                let bit = if a0 & 3 == 3 { 1 } else { 0x10 << (a0 & 3) };
                if n == 4 { self.i_mask |= bit } else { self.i_mask &= !bit }
                self.stop = 0;
                self.ret(1)
            }
            (1, 0x06) => {
                if a0 & 3 < 3 { self.timer_write((a0 & 3) as usize, 0, 0); }
                self.ret(1)
            }
            (1, 0x07) => {
                let mut funcs = Vec::new();
                self.deliver(a0, a1, &mut funcs);
                if funcs.is_empty() { return self.ret(0); }
                let f = funcs[0];
                let (ra, sp) = (self.r[31], self.r[29]);
                self.bios.conts.push(Cont::Deliver { funcs, next: 1, ra });
                self.guest_call(f, 0, sp);
            }
            (1, 0x08) => {
                // OpenEvent(class, spec, mode, func)
                match self.bios.events.iter().position(|e| e.status == 0) {
                    Some(i) => {
                        self.bios.events[i] = Event { class: a0, spec: a1, mode: a2, func: a3, status: 0x1000 };
                        self.ret(0xF100_0000 | i as u32)
                    }
                    None => self.ret(u32::MAX),
                }
            }
            (1, 0x09) => {
                if let Some(e) = self.event(a0) { e.status = 0; }
                self.ret(1)
            }
            (1, 0x0A) => {
                // WaitEvent: blocks while the event is enabled but not ready
                match self.event(a0).map(|e| e.status) {
                    Some(0x4000) => {
                        if let Some(e) = self.event(a0) { e.status = 0x2000; }
                        self.ret(1)
                    }
                    Some(0x2000) => {
                        self.wrote = false;
                        self.block()
                    }
                    _ => self.ret(0),
                }
            }
            (1, 0x0B) => {
                let ready = self.event(a0).map_or(false, |e| e.status == 0x4000);
                if ready {
                    if let Some(e) = self.event(a0) { e.status = 0x2000; }
                } else {
                    // a pure question: a loop asking it can still be skipped ahead
                    self.wrote = false;
                }
                self.ret(ready as u32)
            }
            (1, 0x0C) | (1, 0x0D) => {
                if let Some(e) = self.event(a0) { e.status = if n == 0x0C { 0x2000 } else { 0x1000 }; }
                self.ret(1)
            }
            (1, 0x0E) => {
                // OpenThread(pc, sp, gp)
                match self.bios.threads.iter().position(|t| !t.used) {
                    Some(i) => {
                        let mut r = [0u32; 32];
                        r[28] = a2;
                        r[29] = a1;
                        r[30] = a1;
                        self.bios.threads[i] = Thread { used: true, r, hi: 0, lo: 0, pc: a0, sr: 0x404 };
                        self.ret(0xFF00_0000 | i as u32)
                    }
                    None => self.ret(u32::MAX),
                }
            }
            (1, 0x0F) => {
                let i = (a0 & 0xFFFF) as usize;
                if i > 0 && i < self.bios.threads.len() { self.bios.threads[i].used = false; }
                self.ret(1)
            }
            (1, 0x10) => {
                // ChangeThread: the caller resumes later with 1, from its return address
                let i = (a0 & 0xFFFF) as usize;
                if i >= self.bios.threads.len() || !self.bios.threads[i].used || i == self.bios.cur { return self.ret(1); }
                let mut r = self.r;
                r[2] = 1;
                let sr = (self.sr & !0x3F) | ((self.sr << 2) & 0x3F);
                let cur = self.bios.cur;
                self.bios.threads[cur] = Thread { used: true, r, hi: self.hi, lo: self.lo, pc: self.r[31], sr };
                self.bios.cur = i;
                let th = self.bios.threads[i];
                self.r = th.r;
                self.hi = th.hi;
                self.lo = th.lo;
                self.sr = th.sr;
                self.leave(th.pc);
            }
            (1, 0x12) => self.ret(2),
            (1, 0x13) => {
                self.bios.pad = true;
                self.i_mask |= 1;
                self.sr |= 0x401;
                self.stop = 0;
                self.ret(1)
            }
            (1, 0x14) => {
                self.bios.pad = false;
                self.i_mask &= !1;
                self.ret(1)
            }
            (1, 0x17) => self.return_from_exception(),
            (1, 0x18) => {
                self.bios.hook = 0;
                self.ret(0)
            }
            (1, 0x19) => {
                self.bios.hook = a0;
                self.ret(0)
            }
            (1, 0x20) => {
                for e in self.bios.events.iter_mut().filter(|e| e.class == a0 && e.spec == a1 && e.mode == 0x2000 && e.status == 0x4000) { e.status = 0x2000; }
                self.ret(0)
            }
            (1, 0x32..=0x45) => self.ret(u32::MAX), // file functions
            (1, 0x56) => self.ret(C0_TABLE),
            (1, 0x57) => self.ret(B0_TABLE),
            (1, 0x5B) => {
                self.bios.clear_pad = a0 != 0;
                self.ret(1)
            }
            // ------------------------------------------------ C0h
            (2, 0x02) => {
                // SysEnqIntRP(priority, element): in front of the chain (once)
                let p = (a0 & 3) as usize;
                let mut e = self.bios.chains[p];
                for _ in 0..64 {
                    if e == 0 || e == a1 { break; }
                    e = self.read32(e);
                }
                if e != a1 && a1 != 0 {
                    let head = self.bios.chains[p];
                    self.write32(a1, head);
                    self.bios.chains[p] = a1;
                }
                self.ret(1)
            }
            (2, 0x03) => {
                let p = (a0 & 3) as usize;
                if self.bios.chains[p] == a1 {
                    self.bios.chains[p] = self.read32(a1);
                } else {
                    let mut e = self.bios.chains[p];
                    for _ in 0..64 {
                        if e == 0 { break; }
                        let next = self.read32(e);
                        if next == a1 {
                            let after = self.read32(a1);
                            self.write32(e, after);
                            break;
                        }
                        e = next;
                    }
                }
                self.ret(1)
            }
            (2, 0x0A) => {
                let c = (a0 & 3) as usize;
                let old = self.bios.clear_rcnt[c] as u32;
                self.bios.clear_rcnt[c] = a1 != 0;
                self.ret(old)
            }
            _ => self.ret(0),
        }
    }
}

/// The most bytes one string / memory call touches (a garbage length doesn't hang the decoder).
const RAM_LIMIT: u32 = 0x40_0000;
