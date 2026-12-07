//! The GBA's memory map and the hardware a sound driver uses: BIOS (16 KiB), EWRAM (256 KiB), IWRAM (32 KiB), I/O,
//! palette / VRAM / OAM (plain memory here), the cartridge ROM (32 MiB window, mirrored three times) and SRAM; the
//! interrupt controller (IE / IF / IME, HALTCNT), timers 0-3 (prescalers, cascade, IRQs), DMA 0-3 (immediate,
//! VBlank, HBlank and the sound-FIFO mode on timer overflow) and the display timing that drives VBlank / HBlank /
//! VCount (228 lines of 1232 cycles: 59.73 Hz). The sound registers belong to audio.rs.
//!
//! Time is CPU cycles (16 777 216 a second) in `now`. Every access costs its region's wait states (the timings with
//! WAITCNT as games set it, 3/1 ROM waits, the prefetcher making sequential ROM code fetches cheap); events (timer
//! overflows, display lines, mixer ticks) are handled in time order between instructions.
use super::audio::Audio;

/// Data access cycles by region (address bits 24-27), 8/16-bit and 32-bit.
const W16: [u64; 16] = [1, 1, 3, 1, 1, 1, 1, 1, 4, 4, 4, 4, 4, 4, 5, 5];
const W32: [u64; 16] = [1, 1, 6, 1, 1, 2, 2, 1, 6, 6, 6, 6, 6, 6, 5, 5];
/// Code fetch cycles (sequential: ROM through the prefetch buffer).
const F16: [u64; 16] = [1, 1, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 5, 5];
const F32: [u64; 16] = [1, 1, 6, 1, 1, 2, 2, 1, 2, 2, 2, 2, 2, 2, 5, 5];

pub const LINE: u64 = 1232;
const HDRAW: u64 = 1006;
/// The fastest a timer is scheduled to overflow (a guard: real ones feeding sound are hundreds of cycles).
const MIN_TIMER_PERIOD: u64 = 16;

#[inline]
fn region(a: u32) -> usize { if a >> 28 != 0 { 1 } else { (a >> 24) as usize } }

#[inline]
fn rd16(m: &[u8], i: usize) -> u16 { u16::from_le_bytes([m[i], m[i + 1]]) }
#[inline]
fn rd32(m: &[u8], i: usize) -> u32 { u32::from_le_bytes([m[i], m[i + 1], m[i + 2], m[i + 3]]) }
#[inline]
fn wr16(m: &mut [u8], i: usize, v: u16) { m[i..i + 2].copy_from_slice(&v.to_le_bytes()); }
#[inline]
fn wr32(m: &mut [u8], i: usize, v: u32) { m[i..i + 4].copy_from_slice(&v.to_le_bytes()); }
#[inline]
fn vram_index(a: u32) -> usize { let i = (a & 0x1FFFF) as usize; if i >= 0x18000 { i - 0x8000 } else { i } }

#[derive(Clone, Copy, Default)]
struct Timer {
    reload: u16,
    ctl: u16,
    /// The count at `start` (counting on from there when free-running).
    count: u16,
    start: u64,
    /// The next overflow (u64::MAX: none scheduled: stopped or counting up).
    next: u64,
}

const PRESCALE: [u32; 4] = [0, 6, 8, 10];

impl Timer {
    fn free(&self, i: usize) -> bool { self.ctl & 0x80 != 0 && (i == 0 || self.ctl & 4 == 0) }
    fn shift(&self) -> u32 { PRESCALE[(self.ctl & 3) as usize] }
    fn value(&self, i: usize, now: u64) -> u16 {
        if self.free(i) && now > self.start { (self.count as u64 + ((now - self.start) >> self.shift())) as u16 } else { self.count }
    }
    fn schedule(&mut self, i: usize, from: u64) {
        self.next = if self.free(i) { from + (((0x10000 - self.count as u64) << self.shift()).max(MIN_TIMER_PERIOD)) } else { u64::MAX };
    }
}

#[derive(Clone, Copy, Default)]
struct Dma {
    sad: u32,
    dad: u32,
    cnt: u16,
    ctl: u16,
    src: u32,
    dst: u32,
}

const DMA_SRC: [u32; 4] = [0x07FF_FFFF, 0x0FFF_FFFF, 0x0FFF_FFFF, 0x0FFF_FFFF];
const DMA_DST: [u32; 4] = [0x07FF_FFFF, 0x07FF_FFFF, 0x07FF_FFFF, 0x0FFF_FFFF];

pub struct Bus {
    pub bios: Vec<u8>,
    pub ewram: Vec<u8>,
    pub iwram: Vec<u8>,
    pal: Vec<u8>,
    vram: Vec<u8>,
    oam: Vec<u8>,
    pub rom: Vec<u8>,
    sram: Vec<u8>,
    /// I/O registers kept as written (the ones without behaviour here).
    io: Vec<u16>,
    pub now: u64,
    /// The earliest pending event: `events` runs once `now` reaches it.
    pub next_event: u64,
    pub ie: u16,
    pub iflags: u16,
    pub ime: bool,
    pub halted: bool,
    waitcnt: u16,
    postflg: u8,
    dispstat: u16,
    line: u32,
    hblank: bool,
    video_next: u64,
    tm: [Timer; 4],
    dma: [Dma; 4],
    dma_depth: u32,
    pub audio: Audio,
    /// The last BIOS word fetched, what BIOS reads return from outside the BIOS.
    pub bios_latch: u32,
    in_bios: bool,
}

impl Bus {
    pub fn new(bios: Vec<u8>, mut rom: Vec<u8>) -> Bus {
        // whole words, so a word read of the last bytes finds them
        rom.resize((rom.len() + 3) & !3, 0);
        let mut b = Bus {
            bios,
            ewram: vec![0; 0x40000],
            iwram: vec![0; 0x8000],
            pal: vec![0; 0x400],
            vram: vec![0; 0x18000],
            oam: vec![0; 0x400],
            rom,
            sram: vec![0xFF; 0x10000],
            io: vec![0; 0x200],
            now: 0,
            next_event: 0,
            ie: 0,
            iflags: 0,
            ime: false,
            halted: false,
            waitcnt: 0,
            postflg: 1,
            dispstat: 0,
            line: 0,
            hblank: false,
            video_next: HDRAW,
            tm: [Timer { next: u64::MAX, ..Timer::default() }; 4],
            dma: [Dma::default(); 4],
            dma_depth: 0,
            audio: Audio::new(),
            bios_latch: 0xE129_F000,
            in_bios: false,
        };
        b.next_event = b.video_next.min(b.audio.next_tick);
        b
    }

    #[inline]
    pub fn irq(&mut self, n: u32) { self.iflags |= 1 << n; }

    /// An enabled interrupt is waiting to be taken (IME on).
    #[inline]
    pub fn irq_pending(&self) -> bool { self.ime && self.ie & self.iflags != 0 }

    // ---- code fetches ----

    #[inline]
    pub fn fetch32(&mut self, a: u32) -> u32 {
        let r = region(a);
        self.now += F32[r];
        match r {
            3 => rd32(&self.iwram, (a & 0x7FFC) as usize),
            8..=13 => self.rom32(a),
            2 => rd32(&self.ewram, (a & 0x3FFFC) as usize),
            0 if a < 0x4000 => {
                self.in_bios = true;
                self.bios_latch = rd32(&self.bios, (a & 0x3FFC) as usize);
                self.bios_latch
            }
            _ => { self.in_bios = false; let v = self.read32_slow(a); self.now -= W32[r]; v }
        }
    }

    #[inline]
    pub fn fetch16(&mut self, a: u32) -> u16 {
        let r = region(a);
        self.now += F16[r];
        match r {
            3 => rd16(&self.iwram, (a & 0x7FFE) as usize),
            8..=13 => self.rom16(a),
            2 => rd16(&self.ewram, (a & 0x3FFFE) as usize),
            0 if a < 0x4000 => {
                self.in_bios = true;
                let v = rd16(&self.bios, (a & 0x3FFE) as usize);
                self.bios_latch = rd32(&self.bios, (a & 0x3FFC) as usize);
                v
            }
            _ => { self.in_bios = false; let v = self.read16_slow(a); self.now -= W16[r]; v }
        }
    }

    /// The pipeline refill after a jump to `a`: two more fetches.
    #[inline]
    pub fn refill(&mut self, a: u32, thumb: bool) {
        let r = region(a);
        self.now += 2 * if thumb { F16[r] } else { F32[r] };
        if r != 0 { self.in_bios = false; }
    }

    #[inline]
    fn rom16(&self, a: u32) -> u16 {
        let i = (a & 0x1FF_FFFE) as usize;
        if i + 2 <= self.rom.len() { rd16(&self.rom, i) } else { (i >> 1) as u16 }
    }

    #[inline]
    fn rom32(&self, a: u32) -> u32 {
        let i = (a & 0x1FF_FFFC) as usize;
        if i + 4 <= self.rom.len() { rd32(&self.rom, i) } else { (i >> 1) as u32 & 0xFFFF | (((i >> 1) + 1) as u32 & 0xFFFF) << 16 }
    }

    fn bios32(&self, a: u32) -> u32 {
        if a >= 0x4000 { return 0; }
        if self.in_bios { rd32(&self.bios, (a & 0x3FFC) as usize) } else { self.bios_latch }
    }

    // ---- data accesses: IWRAM, EWRAM and ROM inline, the rest out of line ----

    #[inline]
    pub fn read8(&mut self, a: u32) -> u8 {
        match a >> 24 {
            3 => { self.now += 1; self.iwram[(a & 0x7FFF) as usize] }
            2 => { self.now += 3; self.ewram[(a & 0x3FFFF) as usize] }
            8..=13 if ((a & 0x1FF_FFFF) as usize) < self.rom.len() => { self.now += 4; self.rom[(a & 0x1FF_FFFF) as usize] }
            _ => self.read8_slow(a),
        }
    }

    #[inline]
    pub fn read16(&mut self, a: u32) -> u16 {
        match a >> 24 {
            3 => { self.now += 1; rd16(&self.iwram, (a & 0x7FFE) as usize) }
            2 => { self.now += 3; rd16(&self.ewram, (a & 0x3FFFE) as usize) }
            8..=13 if ((a & 0x1FF_FFFE) as usize) < self.rom.len() => { self.now += 4; rd16(&self.rom, (a & 0x1FF_FFFE) as usize) }
            _ => self.read16_slow(a),
        }
    }

    #[inline]
    pub fn read32(&mut self, a: u32) -> u32 {
        match a >> 24 {
            3 => { self.now += 1; rd32(&self.iwram, (a & 0x7FFC) as usize) }
            2 => { self.now += 6; rd32(&self.ewram, (a & 0x3FFFC) as usize) }
            8..=13 if ((a & 0x1FF_FFFC) as usize) < self.rom.len() => { self.now += 6; rd32(&self.rom, (a & 0x1FF_FFFC) as usize) }
            _ => self.read32_slow(a),
        }
    }

    #[inline]
    pub fn write8(&mut self, a: u32, v: u8) {
        match a >> 24 {
            3 => { self.now += 1; self.iwram[(a & 0x7FFF) as usize] = v; }
            2 => { self.now += 3; self.ewram[(a & 0x3FFFF) as usize] = v; }
            _ => self.write8_slow(a, v),
        }
    }

    #[inline]
    pub fn write16(&mut self, a: u32, v: u16) {
        match a >> 24 {
            3 => { self.now += 1; wr16(&mut self.iwram, (a & 0x7FFE) as usize, v); }
            2 => { self.now += 3; wr16(&mut self.ewram, (a & 0x3FFFE) as usize, v); }
            _ => self.write16_slow(a, v),
        }
    }

    #[inline]
    pub fn write32(&mut self, a: u32, v: u32) {
        match a >> 24 {
            3 => { self.now += 1; wr32(&mut self.iwram, (a & 0x7FFC) as usize, v); }
            2 => { self.now += 6; wr32(&mut self.ewram, (a & 0x3FFFC) as usize, v); }
            _ => self.write32_slow(a, v),
        }
    }

    #[inline(never)]
    fn read8_slow(&mut self, a: u32) -> u8 {
        let r = region(a);
        self.now += W16[r];
        match r {
            0 => (self.bios32(a) >> ((a & 3) * 8)) as u8,
            2 => self.ewram[(a & 0x3FFFF) as usize],
            3 => self.iwram[(a & 0x7FFF) as usize],
            4 => (self.io_read16(a & !1) >> ((a & 1) * 8)) as u8,
            5 => self.pal[(a & 0x3FF) as usize],
            6 => self.vram[vram_index(a)],
            7 => self.oam[(a & 0x3FF) as usize],
            8..=13 => (self.rom16(a) >> ((a & 1) * 8)) as u8,
            14 | 15 => self.sram[(a & 0xFFFF) as usize],
            _ => 0,
        }
    }

    #[inline(never)]
    fn read16_slow(&mut self, a: u32) -> u16 {
        let a = a & !1;
        let r = region(a);
        self.now += W16[r];
        match r {
            0 => (self.bios32(a) >> ((a & 2) * 8)) as u16,
            2 => rd16(&self.ewram, (a & 0x3FFFE) as usize),
            3 => rd16(&self.iwram, (a & 0x7FFE) as usize),
            4 => self.io_read16(a),
            5 => rd16(&self.pal, (a & 0x3FE) as usize),
            6 => rd16(&self.vram, vram_index(a)),
            7 => rd16(&self.oam, (a & 0x3FE) as usize),
            8..=13 => self.rom16(a),
            14 | 15 => self.sram[(a & 0xFFFF) as usize] as u16 * 0x101,
            _ => 0,
        }
    }

    #[inline(never)]
    fn read32_slow(&mut self, a: u32) -> u32 {
        let a = a & !3;
        let r = region(a);
        self.now += W32[r];
        match r {
            0 => self.bios32(a),
            2 => rd32(&self.ewram, (a & 0x3FFFC) as usize),
            3 => rd32(&self.iwram, (a & 0x7FFC) as usize),
            4 => self.io_read16(a) as u32 | (self.io_read16(a + 2) as u32) << 16,
            5 => rd32(&self.pal, (a & 0x3FC) as usize),
            6 => rd32(&self.vram, vram_index(a)),
            7 => rd32(&self.oam, (a & 0x3FC) as usize),
            8..=13 => self.rom32(a),
            14 | 15 => self.sram[(a & 0xFFFF) as usize] as u32 * 0x0101_0101,
            _ => 0,
        }
    }

    #[inline(never)]
    fn write8_slow(&mut self, a: u32, v: u8) {
        let r = region(a);
        self.now += W16[r];
        match r {
            2 => self.ewram[(a & 0x3FFFF) as usize] = v,
            3 => self.iwram[(a & 0x7FFF) as usize] = v,
            4 => self.io_write8(a & 0xFF_FFFF, v),
            5 => wr16(&mut self.pal, (a & 0x3FE) as usize, v as u16 * 0x101),
            6 => self.vram[vram_index(a)] = v,
            14 | 15 => self.sram[(a & 0xFFFF) as usize] = v,
            _ => {}
        }
    }

    #[inline(never)]
    fn write16_slow(&mut self, a: u32, v: u16) {
        let a = a & !1;
        let r = region(a);
        self.now += W16[r];
        match r {
            2 => wr16(&mut self.ewram, (a & 0x3FFFE) as usize, v),
            3 => wr16(&mut self.iwram, (a & 0x7FFE) as usize, v),
            4 => self.io_write16(a & 0xFF_FFFF, v),
            5 => wr16(&mut self.pal, (a & 0x3FE) as usize, v),
            6 => wr16(&mut self.vram, vram_index(a), v),
            7 => wr16(&mut self.oam, (a & 0x3FE) as usize, v),
            14 | 15 => self.sram[(a & 0xFFFF) as usize] = v as u8,
            _ => {}
        }
    }

    #[inline(never)]
    fn write32_slow(&mut self, a: u32, v: u32) {
        let a = a & !3;
        let r = region(a);
        self.now += W32[r];
        match r {
            2 => wr32(&mut self.ewram, (a & 0x3FFFC) as usize, v),
            3 => wr32(&mut self.iwram, (a & 0x7FFC) as usize, v),
            4 => { self.io_write16(a & 0xFF_FFFF, v as u16); self.io_write16((a & 0xFF_FFFF) + 2, (v >> 16) as u16); }
            5 => wr32(&mut self.pal, (a & 0x3FC) as usize, v),
            6 => wr32(&mut self.vram, vram_index(a), v),
            7 => wr32(&mut self.oam, (a & 0x3FC) as usize, v),
            14 | 15 => self.sram[(a & 0xFFFF) as usize] = v as u8,
            _ => {}
        }
    }

    // ---- I/O ----

    fn dispstat(&self) -> u16 {
        let lyc = (self.dispstat >> 8) as u32;
        (self.dispstat & 0xFF38) | ((160..227).contains(&self.line) as u16) | (self.hblank as u16) << 1 | ((self.line == lyc) as u16) << 2
    }

    fn io_read16(&mut self, a: u32) -> u16 {
        let off = a & 0xFF_FFFE;
        match off {
            0x004 => self.dispstat(),
            0x006 => self.line as u16,
            0x060..=0x0A7 => { let now = self.now; self.audio.read16(now, off) }
            0x0B0..=0x0DF => { let (i, r) = (((off - 0xB0) / 12) as usize, (off - 0xB0) % 12); if r == 10 { self.dma[i].ctl } else { 0 } }
            0x100..=0x10F => { let i = ((off - 0x100) / 4) as usize; if off & 2 == 0 { self.tm[i].value(i, self.now) } else { self.tm[i].ctl } }
            0x130 => 0x3FF,
            0x200 => self.ie,
            0x202 => self.iflags,
            0x204 => self.waitcnt,
            0x208 => self.ime as u16,
            0x300 => self.postflg as u16,
            _ if off < 0x400 => self.io[(off / 2) as usize],
            _ => 0,
        }
    }

    /// A register as last written (the base of a byte write).
    fn io_raw(&self, off: u32) -> u16 {
        match off {
            0x004 => self.dispstat,
            0x0B0..=0x0DF => {
                let (i, r) = (((off - 0xB0) / 12) as usize, (off - 0xB0) % 12);
                let d = &self.dma[i];
                match r { 0 => d.sad as u16, 2 => (d.sad >> 16) as u16, 4 => d.dad as u16, 6 => (d.dad >> 16) as u16, 8 => d.cnt, _ => d.ctl }
            }
            0x100..=0x10F => { let i = ((off - 0x100) / 4) as usize; if off & 2 == 0 { self.tm[i].reload } else { self.tm[i].ctl } }
            0x200 => self.ie,
            0x204 => self.waitcnt,
            0x208 => self.ime as u16,
            _ if off < 0x400 => self.io[(off / 2) as usize],
            _ => 0,
        }
    }

    fn io_write8(&mut self, off: u32, v: u8) {
        match off {
            0x060..=0x0A7 => { let now = self.now; self.audio.write8(now, off, v); }
            0x202 => self.iflags &= !(v as u16),
            0x203 => self.iflags &= !((v as u16) << 8),
            0x300 => self.postflg = v,
            0x301 => self.halted = true,
            _ if off < 0x400 => {
                let base = off & !1;
                let old = self.io_raw(base);
                let new = if off & 1 == 0 { (old & 0xFF00) | v as u16 } else { (old & 0xFF) | (v as u16) << 8 };
                self.io_write16(base, new);
            }
            _ => {}
        }
    }

    fn io_write16(&mut self, off: u32, v: u16) {
        match off {
            0x004 => self.dispstat = v & 0xFF38,
            0x006 => {}
            0x060..=0x0A7 => {
                let now = self.now;
                self.audio.write8(now, off, v as u8);
                self.audio.write8(now, off + 1, (v >> 8) as u8);
            }
            0x0B0..=0x0DF => {
                let (i, r) = (((off - 0xB0) / 12) as usize, (off - 0xB0) % 12);
                let d = &mut self.dma[i];
                match r {
                    0 => d.sad = (d.sad & 0xFFFF_0000) | v as u32,
                    2 => d.sad = (d.sad & 0xFFFF) | (v as u32) << 16,
                    4 => d.dad = (d.dad & 0xFFFF_0000) | v as u32,
                    6 => d.dad = (d.dad & 0xFFFF) | (v as u32) << 16,
                    8 => d.cnt = v,
                    _ => self.dma_control(i, v),
                }
            }
            0x100..=0x10F => {
                let i = ((off - 0x100) / 4) as usize;
                if off & 2 == 0 { self.tm[i].reload = v; } else { self.timer_control(i, v); }
            }
            0x200 => self.ie = v & 0x3FFF,
            0x202 => self.iflags &= !v,
            0x204 => self.waitcnt = v,
            0x208 => self.ime = v & 1 != 0,
            0x300 => { self.postflg = v as u8; self.halted = true; }
            _ if off < 0x400 => self.io[(off / 2) as usize] = v,
            _ => {}
        }
    }

    // ---- timers ----

    fn timer_control(&mut self, i: usize, v: u16) {
        let now = self.now;
        let t = &mut self.tm[i];
        let was = t.ctl & 0x80 != 0;
        t.count = t.value(i, now);
        t.start = now;
        t.ctl = v & 0xC7;
        if !was && v & 0x80 != 0 { t.count = t.reload; }
        t.schedule(i, now);
        self.next_event = self.next_event.min(t.next);
    }

    fn timer_overflow(&mut self, i: usize, at: u64) {
        let t = &mut self.tm[i];
        t.count = t.reload;
        t.start = at;
        t.schedule(i, at);
        if t.ctl & 0x40 != 0 { self.irq(3 + i as u32); }
        if i < 2 {
            for f in 0..2 {
                if self.audio.timer_of(f) == i && self.audio.pop(f) { self.dma_fifo(f); }
            }
        }
        if i < 3 {
            let n = &mut self.tm[i + 1];
            if n.ctl & 0x84 == 0x84 {
                n.count = n.count.wrapping_add(1);
                if n.count == 0 { self.timer_overflow(i + 1, at); }
            }
        }
    }

    // ---- DMA ----

    fn dma_control(&mut self, i: usize, v: u16) {
        let d = &mut self.dma[i];
        let was = d.ctl & 0x8000 != 0;
        d.ctl = v & if i == 3 { 0xFFE0 } else { 0xF7E0 };
        if !was && v & 0x8000 != 0 {
            d.src = d.sad & DMA_SRC[i];
            d.dst = d.dad & DMA_DST[i];
            if (v >> 12) & 3 == 0 { self.dma_run(i); }
        }
    }

    /// The DMAs started by an event: 1 VBlank, 2 HBlank.
    fn dma_timing(&mut self, timing: u16) {
        for i in 0..4 {
            let c = self.dma[i].ctl;
            if c & 0x8000 != 0 && (c >> 12) & 3 == timing { self.dma_run(i); }
        }
    }

    /// FIFO A (0) or B (1) wants 16 bytes: the sound DMA (1 or 2, special timing) aimed at it runs.
    fn dma_fifo(&mut self, f: usize) {
        let to = 0x0400_00A0 + 4 * f as u32;
        for i in 1..3 {
            let d = self.dma[i];
            if d.ctl & 0xB000 == 0xB000 && d.dst == to { self.dma_run(i); return; }
        }
    }

    fn dma_run(&mut self, i: usize) {
        // a DMA writing DMA registers can start another: only so deep
        if self.dma_depth > 2 { return; }
        self.dma_depth += 1;
        let d = self.dma[i];
        let timing = (d.ctl >> 12) & 3;
        let sound = (i == 1 || i == 2) && timing == 3;
        let word = sound || d.ctl & 0x400 != 0;
        let count = if sound { 4 } else {
            let max = if i == 3 { 0x10000 } else { 0x4000 };
            let n = d.cnt as u32 & (max - 1);
            if n == 0 { max } else { n }
        };
        let size: u32 = if word { 4 } else { 2 };
        let sstep = match (d.ctl >> 7) & 3 { 1 => size.wrapping_neg(), 2 => 0, _ => size };
        let dstep = if sound { 0 } else { match (d.ctl >> 5) & 3 { 1 => size.wrapping_neg(), 2 => 0, _ => size } };
        let (mut s, mut t) = (d.src, d.dst);
        self.now += 2;
        for _ in 0..count {
            if word {
                let v = self.read32(s);
                self.write32(t, v);
            } else {
                let v = self.read16(s);
                self.write16(t, v);
            }
            s = s.wrapping_add(sstep);
            t = t.wrapping_add(dstep);
        }
        let d = &mut self.dma[i];
        d.src = s & DMA_SRC[i];
        d.dst = t & DMA_DST[i];
        if d.ctl & 0x200 != 0 && timing != 0 {
            if (d.ctl >> 5) & 3 == 3 { d.dst = d.dad & DMA_DST[i]; }
        } else {
            d.ctl &= !0x8000;
        }
        if d.ctl & 0x4000 != 0 { self.irq(8 + i as u32); }
        self.dma_depth -= 1;
    }

    // ---- events ----

    fn video_event(&mut self) {
        let at = self.video_next;
        // display DMAs that cost more than the time between them would keep the events behind for good: skipped
        // while more than a frame behind
        let dma = self.now < at + 228 * LINE;
        if !self.hblank {
            self.hblank = true;
            self.video_next = at + (LINE - HDRAW);
            if self.dispstat & 0x10 != 0 { self.irq(1); }
            if self.line < 160 && dma { self.dma_timing(2); }
        } else {
            self.hblank = false;
            self.video_next = at + HDRAW;
            self.line = (self.line + 1) % 228;
            if self.line == 160 {
                if self.dispstat & 8 != 0 { self.irq(0); }
                if dma { self.dma_timing(1); }
            }
            if self.line == (self.dispstat >> 8) as u32 && self.dispstat & 0x20 != 0 { self.irq(2); }
        }
    }

    /// Handles every event due by `now`, in time order, and sets `next_event`.
    #[inline(never)]
    pub fn events(&mut self) {
        // bounded: a pathological setup (DMAs costing more than their period) can't keep this loop going
        for _ in 0..4096 {
            let mut at = self.video_next;
            let mut what = 4;
            for i in 0..4 {
                if self.tm[i].next < at { at = self.tm[i].next; what = i; }
            }
            if self.audio.next_tick < at { at = self.audio.next_tick; what = 5; }
            if at > self.now {
                self.next_event = at;
                return;
            }
            match what {
                0..=3 => self.timer_overflow(what, at),
                4 => self.video_event(),
                _ => self.audio.tick(at),
            }
        }
        self.next_event = self.now;
    }

    /// IWRAM / EWRAM read and written without cycles (the BIOS HLE's own variables).
    pub fn peek16(&self, a: u32) -> u16 {
        match region(a) { 3 => rd16(&self.iwram, (a & 0x7FFE) as usize), 2 => rd16(&self.ewram, (a & 0x3FFFE) as usize), _ => 0 }
    }

    pub fn poke16(&mut self, a: u32, v: u16) {
        match region(a) { 3 => wr16(&mut self.iwram, (a & 0x7FFE) as usize, v), 2 => wr16(&mut self.ewram, (a & 0x3FFFE) as usize, v), _ => {} }
    }

    /// RegisterRamReset's clears (flags as the SWI's r0).
    pub fn ram_reset(&mut self, flags: u32) {
        if flags & 1 != 0 { self.ewram.fill(0); }
        if flags & 2 != 0 { self.iwram[..0x7E00].fill(0); }
        if flags & 4 != 0 { self.pal.fill(0); }
        if flags & 8 != 0 { self.vram.fill(0); }
        if flags & 16 != 0 { self.oam.fill(0); }
        if flags & 0x40 != 0 { let now = self.now; self.audio.reset_regs(now); }
        if flags & 0x80 != 0 {
            for i in 0..4 {
                self.dma[i] = Dma::default();
                self.tm[i] = Timer { next: u64::MAX, ..Timer::default() };
            }
            self.ie = 0;
            self.iflags = 0;
            self.ime = false;
            self.dispstat = 0;
            self.waitcnt = 0;
        }
    }
}
