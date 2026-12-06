//! The S-DSP, computed a whole 32 kHz sample at a time (the way Game_Music_Emu's SPC core does it, so the output
//! matches libgme's sample for sample): 8 voices of BRR samples with Gaussian interpolation (the chip's 512-entry
//! table), ADSR / GAIN envelopes on the shared rate counters, pitch modulation, noise, an 8-tap FIR echo with
//! feedback, and the main / echo volumes. KON and KOFF are latched every other sample and a keyed-on voice spends
//! 5 samples starting up before it sounds.
//!
//! The DSP doesn't run alongside the CPU: the CPU brings it up to date whenever it touches a DSP register (and at the
//! end of every block of output), so a register write lands in the sample that would have read it.

/// The Gaussian interpolation table, interleaved: entry 2i is gauss[255 − i], 2i + 1 is gauss[511 − i].
#[rustfmt::skip]
static GAUSS: [i16; 512] = [
 370,1305, 366,1305, 362,1304, 358,1304, 354,1304, 351,1304, 347,1304, 343,1303,
 339,1303, 336,1303, 332,1302, 328,1302, 325,1301, 321,1300, 318,1300, 314,1299,
 311,1298, 307,1297, 304,1297, 300,1296, 297,1295, 293,1294, 290,1293, 286,1292,
 283,1291, 280,1290, 276,1288, 273,1287, 270,1286, 267,1284, 263,1283, 260,1282,
 257,1280, 254,1279, 251,1277, 248,1275, 245,1274, 242,1272, 239,1270, 236,1269,
 233,1267, 230,1265, 227,1263, 224,1261, 221,1259, 218,1257, 215,1255, 212,1253,
 210,1251, 207,1248, 204,1246, 201,1244, 199,1241, 196,1239, 193,1237, 191,1234,
 188,1232, 186,1229, 183,1227, 180,1224, 178,1221, 175,1219, 173,1216, 171,1213,
 168,1210, 166,1207, 163,1205, 161,1202, 159,1199, 156,1196, 154,1193, 152,1190,
 150,1186, 147,1183, 145,1180, 143,1177, 141,1174, 139,1170, 137,1167, 134,1164,
 132,1160, 130,1157, 128,1153, 126,1150, 124,1146, 122,1143, 120,1139, 118,1136,
 117,1132, 115,1128, 113,1125, 111,1121, 109,1117, 107,1113, 106,1109, 104,1106,
 102,1102, 100,1098,  99,1094,  97,1090,  95,1086,  94,1082,  92,1078,  90,1074,
  89,1070,  87,1066,  86,1061,  84,1057,  83,1053,  81,1049,  80,1045,  78,1040,
  77,1036,  76,1032,  74,1027,  73,1023,  71,1019,  70,1014,  69,1010,  67,1005,
  66,1001,  65, 997,  64, 992,  62, 988,  61, 983,  60, 978,  59, 974,  58, 969,
  56, 965,  55, 960,  54, 955,  53, 951,  52, 946,  51, 941,  50, 937,  49, 932,
  48, 927,  47, 923,  46, 918,  45, 913,  44, 908,  43, 904,  42, 899,  41, 894,
  40, 889,  39, 884,  38, 880,  37, 875,  36, 870,  36, 865,  35, 860,  34, 855,
  33, 851,  32, 846,  32, 841,  31, 836,  30, 831,  29, 826,  29, 821,  28, 816,
  27, 811,  27, 806,  26, 802,  25, 797,  24, 792,  24, 787,  23, 782,  23, 777,
  22, 772,  21, 767,  21, 762,  20, 757,  20, 752,  19, 747,  19, 742,  18, 737,
  17, 732,  17, 728,  16, 723,  16, 718,  15, 713,  15, 708,  15, 703,  14, 698,
  14, 693,  13, 688,  13, 683,  12, 678,  12, 674,  11, 669,  11, 664,  11, 659,
  10, 654,  10, 649,  10, 644,   9, 640,   9, 635,   9, 630,   8, 625,   8, 620,
   8, 615,   7, 611,   7, 606,   7, 601,   6, 596,   6, 592,   6, 587,   6, 582,
   5, 577,   5, 573,   5, 568,   5, 563,   4, 559,   4, 554,   4, 550,   4, 545,
   4, 540,   3, 536,   3, 531,   3, 527,   3, 522,   3, 517,   2, 513,   2, 508,
   2, 504,   2, 499,   2, 495,   2, 491,   2, 486,   1, 482,   1, 477,   1, 473,
   1, 469,   1, 464,   1, 460,   1, 456,   1, 451,   1, 447,   1, 443,   1, 439,
   0, 434,   0, 430,   0, 426,   0, 422,   0, 418,   0, 414,   0, 410,   0, 405,
   0, 401,   0, 397,   0, 393,   0, 389,   0, 385,   0, 381,   0, 378,   0, 374,
];

/// The envelope / noise rates: which of the three running counters a rate reads, and the mask that makes it fire
/// every 2048, 1536, 1280 … 1 samples (rate 0 never fires).
const SELECT: [usize; 32] = {
    let mut s = [0usize; 32];
    let mut i = 1;
    while i < 32 {
        s[i] = match i % 3 { 1 => 2, 2 => 1, _ => 3 };
        i += 1;
    }
    s[30] = 2;
    s
};
const MASK: [u32; 32] = {
    const RATES: [(u32, u32); 32] = [
        (2, 2), (2048, 4), (1536, 3), (1280, 5), (1024, 4), (768, 3), (640, 5), (512, 4), (384, 3), (320, 5), (256, 4),
        (192, 3), (160, 5), (128, 4), (96, 3), (80, 5), (64, 4), (48, 3), (40, 5), (32, 4), (24, 3), (20, 5), (16, 4),
        (12, 3), (10, 5), (8, 4), (6, 3), (5, 5), (4, 4), (3, 3), (2, 4), (1, 4),
    ];
    let mut m = [0u32; 32];
    let mut i = 0;
    while i < 32 {
        let (rate, div) = RATES[i];
        m[i] = if rate >= div { rate / div * 8 - 1 } else { rate - 1 };
        i += 1;
    }
    m
};

// global registers
const R_MVOLL: usize = 0x0C;
const R_MVOLR: usize = 0x1C;
const R_EVOLL: usize = 0x2C;
const R_EVOLR: usize = 0x3C;
pub const R_KON: usize = 0x4C;
const R_KOFF: usize = 0x5C;
pub const R_FLG: usize = 0x6C;
const R_ENDX: usize = 0x7C;
const R_EFB: usize = 0x0D;
const R_PMON: usize = 0x2D;
const R_NON: usize = 0x3D;
const R_EON: usize = 0x4D;
const R_DIR: usize = 0x5D;
pub const R_ESA: usize = 0x6D;
pub const R_EDL: usize = 0x7D;
const R_FIR: usize = 0x0F;

const RELEASE: u8 = 0;
const ATTACK: u8 = 1;
const DECAY: u8 = 2;
const SUSTAIN: u8 = 3;

/// 16-bit saturation.
#[inline(always)]
fn clamp16(v: i32) -> i32 { if v as i16 as i32 != v { (v >> 31) ^ 0x7FFF } else { v } }

#[derive(Clone)]
struct Voice {
    /// the last 12 decoded samples, twice over (so 4 in a row never wrap)
    buf: [i32; 24],
    /// where the next 4 decoded samples go (0, 4 or 8)
    buf_pos: usize,
    /// position between samples, 0x1000 = one sample
    interp_pos: i32,
    brr_addr: i32,
    brr_offset: i32,
    /// samples left in the key-on start-up
    kon_delay: i32,
    env_mode: u8,
    env: i32,
    /// the envelope before clamping (GAIN mode 7's bend reads it)
    hidden_env: i32,
    /// the voice's left / right volumes
    volume: [i32; 2],
}

impl Voice {
    const NEW: Voice = Voice { buf: [0; 24], buf_pos: 0, interp_pos: 0, brr_addr: 0, brr_offset: 1, kon_delay: 0, env_mode: RELEASE, env: 0, hidden_env: 0, volume: [0; 2] };
}

#[derive(Clone)]
pub struct Dsp {
    pub regs: [u8; 128],
    /// the last 8 echo samples read, twice over
    echo_hist: [[i32; 2]; 16],
    echo_hist_pos: usize,
    every_other_sample: i32,
    kon: i32,
    noise: i32,
    echo_offset: i32,
    echo_length: i32,
    counters: [u32; 4],
    new_kon: i32,
    t_koff: i32,
    voices: [Voice; 8],
}

impl Dsp {
    /// The DSP as an SPC file's register snapshot leaves it.
    pub fn load(regs: &[u8]) -> Dsp {
        let mut r = [0u8; 128];
        r.copy_from_slice(&regs[..128]);
        let mut d = Dsp {
            regs: r,
            echo_hist: [[0; 2]; 16],
            echo_hist_pos: 0,
            every_other_sample: 1,
            kon: 0,
            noise: 0x4000,
            echo_offset: 0,
            echo_length: 0,
            // the counters start out with this synchronization
            counters: [1, 0, 0u32.wrapping_sub(0x20), 0x0B],
            new_kon: r[R_KON] as i32,
            t_koff: 0,
            voices: [Voice::NEW; 8],
        };
        for i in 0..8 { d.update_volume(i); }
        d
    }

    fn update_volume(&mut self, v: usize) {
        let mut l = self.regs[v * 0x10] as i8 as i32;
        let mut r = self.regs[v * 0x10 + 1] as i8 as i32;
        // "surround" (opposite signs): unreachable with 8-bit volumes, kept for fidelity
        if l * r < -0x4000 {
            l ^= l >> 7;
            r ^= r >> 7;
        }
        self.voices[v].volume = [l, r];
    }

    #[inline]
    pub fn read(&self, addr: usize) -> i32 { self.regs[addr & 0x7F] as i32 }

    pub fn write(&mut self, addr: usize, data: i32) {
        let addr = addr & 0x7F;
        self.regs[addr] = data as u8;
        let low = addr & 0x0F;
        if low < 2 {
            self.update_volume(addr >> 4);
        } else if low == 0x0C {
            if addr == R_KON { self.new_kon = data as u8 as i32; }
            // ENDX is cleared by any write
            if addr == R_ENDX { self.regs[R_ENDX] = 0; }
        }
    }

    #[inline(always)]
    fn run_counter(&mut self, i: usize) {
        let n = self.counters[i];
        let mut m = n.wrapping_sub(1);
        if n & 7 == 0 { m = m.wrapping_sub(6 - i as u32); }
        self.counters[i] = m;
    }

    #[inline(always)]
    fn counter(&self, rate: usize) -> u32 { self.counters[SELECT[rate]] & MASK[rate] }

    /// Computes `count` samples, appending them (left, right) to `out`.
    pub fn run(&mut self, ram: &mut [u8; 0x10000], count: usize, out: &mut Vec<i16>) {
        let regs_now = self.regs;
        let slow_gaussian = (regs_now[R_PMON] as i32 >> 1) | regs_now[R_NON] as i32;
        let noise_rate = (regs_now[R_FLG] & 0x1F) as usize;
        let mut mvoll = regs_now[R_MVOLL] as i8 as i32;
        let mvolr = regs_now[R_MVOLR] as i8 as i32;
        let evoll = regs_now[R_EVOLL] as i8 as i32;
        let evolr = regs_now[R_EVOLR] as i8 as i32;
        if mvoll * mvolr < -0x4000 { mvoll = -mvoll; }

        for _ in 0..count {
            // KON / KOFF are read every other sample
            self.every_other_sample ^= 1;
            if self.every_other_sample != 0 {
                self.new_kon &= !self.kon;
                self.kon = self.new_kon;
                self.t_koff = self.regs[R_KOFF] as i32;
            }
            self.run_counter(1);
            self.run_counter(2);
            self.run_counter(3);
            if self.counter(noise_rate) == 0 {
                let feedback = (self.noise << 13) ^ (self.noise << 14);
                self.noise = (feedback & 0x4000) ^ (self.noise >> 1);
            }

            let mut pmon_input = 0i32;
            let (mut main_l, mut main_r, mut echo_l, mut echo_r) = (0i32, 0i32, 0i32, 0i32);
            for vi in 0..8 {
                let vbit = 1i32 << vi;
                let vr = vi * 0x10;
                let mut table = ((self.regs[R_DIR] as usize * 0x100 + self.regs[vr + 4] as usize * 4) & 0xFFFF) as usize;
                if table >= 0xFFFD { table -= 0xFFFD; }
                let sample_ptr = |ram: &[u8; 0x10000], i: usize| ram[table + i * 2] as i32 | (ram[table + i * 2 + 1] as i32) << 8;
                let v = &mut self.voices[vi];
                let mut brr_header = ram[v.brr_addr as usize & 0xFFFF] as i32;
                let mut kon_delay = v.kon_delay;

                // pitch
                let mut pitch = (self.regs[vr + 2] as i32 | (self.regs[vr + 3] as i32) << 8) & 0x3FFF;
                if self.regs[R_PMON] as i32 & vbit != 0 { pitch += ((pmon_input >> 5) * pitch) >> 10; }

                // key-on start-up
                kon_delay -= 1;
                if kon_delay >= 0 {
                    v.kon_delay = kon_delay;
                    if kon_delay == 4 {
                        v.brr_addr = sample_ptr(ram, 0);
                        v.brr_offset = 1;
                        v.buf_pos = 0;
                        brr_header = 0; // the header is ignored on this sample
                    }
                    v.env = 0;
                    v.hidden_env = 0;
                    // no BRR decoding until the last three samples
                    v.interp_pos = if kon_delay & 3 != 0 { 0x4000 } else { 0 };
                    pitch = 0;
                }

                let mut env = v.env;

                // Gaussian interpolation
                {
                    let mut output = 0i32;
                    self.regs[vr + 8] = (env >> 4) as u8;
                    if env != 0 {
                        let offset = ((v.interp_pos as u32 >> 3) & 0x1FE) as usize;
                        let (f0, f1) = (GAUSS[offset] as i32, GAUSS[offset + 1] as i32);
                        let (r0, r1) = (GAUSS[510 - offset] as i32, GAUSS[511 - offset] as i32);
                        // (interp_pos stays within 0…0x7FFF; the mask only guards the index)
                        let i0 = v.buf_pos + ((v.interp_pos as u32 >> 12) & 7) as usize;
                        let inp = &v.buf[i0..i0 + 4];
                        if slow_gaussian & vbit == 0 {
                            // the fast approximation, when no other voice reads this one's exact output
                            output = (f0.wrapping_mul(inp[0])
                                .wrapping_add(f1.wrapping_mul(inp[1]))
                                .wrapping_add(r1.wrapping_mul(inp[2]))
                                .wrapping_add(r0.wrapping_mul(inp[3])))
                                >> 11;
                            output = output.wrapping_mul(env) >> 11;
                        } else {
                            output = (self.noise * 2) as i16 as i32;
                            if self.regs[R_NON] as i32 & vbit == 0 {
                                output = (f0 * inp[0]) >> 11;
                                output += (f1 * inp[1]) >> 11;
                                output += (r1 * inp[2]) >> 11;
                                output = output as i16 as i32;
                                output += (r0 * inp[3]) >> 11;
                                output = clamp16(output) & !1;
                            }
                            output = (output.wrapping_mul(env) >> 11) & !1;
                        }
                        let l = output.wrapping_mul(v.volume[0]);
                        let r = output.wrapping_mul(v.volume[1]);
                        main_l = main_l.wrapping_add(l);
                        main_r = main_r.wrapping_add(r);
                        if self.regs[R_EON] as i32 & vbit != 0 {
                            echo_l = echo_l.wrapping_add(l);
                            echo_r = echo_r.wrapping_add(r);
                        }
                    }
                    pmon_input = output;
                    self.regs[vr + 9] = (output >> 8) as u8;
                }

                // soft reset or end of sample
                if self.regs[R_FLG] & 0x80 != 0 || brr_header & 3 == 1 {
                    v.env_mode = RELEASE;
                    env = 0;
                }

                if self.every_other_sample != 0 {
                    if self.t_koff & vbit != 0 { v.env_mode = RELEASE; }
                    if self.kon & vbit != 0 {
                        v.kon_delay = 5;
                        v.env_mode = ATTACK;
                        self.regs[R_ENDX] &= !(vbit as u8);
                    }
                }

                // envelope
                if v.kon_delay == 0 {
                    if v.env_mode == RELEASE {
                        env -= 0x8;
                        v.env = env;
                        if env <= 0 {
                            v.env = 0;
                            continue; // no BRR decoding (nor pitch) for a silent voice
                        }
                    } else {
                        let adsr0 = self.regs[vr + 5] as i32;
                        let mut env_data = self.regs[vr + 6] as i32;
                        let rate: usize;
                        if adsr0 >= 0x80 && v.env_mode > DECAY {
                            // ADSR sustain
                            env -= 1;
                            env -= env >> 8;
                            let rate = (env_data & 0x1F) as usize;
                            v.hidden_env = env;
                            if self.counters[SELECT[rate]] & MASK[rate] == 0 { v.env = env; }
                        } else {
                        if adsr0 >= 0x80 {
                            if v.env_mode == DECAY {
                                env -= 1;
                                env -= env >> 8;
                                rate = ((adsr0 >> 3 & 0x0E) + 0x10) as usize;
                            } else {
                                rate = ((adsr0 & 0x0F) * 2 + 1) as usize;
                                env += if rate < 31 { 0x20 } else { 0x400 };
                            }
                        } else {
                            env_data = self.regs[vr + 7] as i32;
                            let mode = env_data >> 5;
                            if mode < 4 {
                                env = env_data * 0x10;
                                rate = 31;
                            } else {
                                rate = (env_data & 0x1F) as usize;
                                if mode == 4 {
                                    env -= 0x20;
                                } else if mode < 6 {
                                    env -= 1;
                                    env -= env >> 8;
                                } else {
                                    env += 0x20;
                                    if mode > 6 && v.hidden_env as u32 >= 0x600 { env += 0x8 - 0x20; }
                                }
                            }
                        }
                        // sustain level
                        if env >> 8 == env_data >> 5 && v.env_mode == DECAY { v.env_mode = SUSTAIN; }
                        v.hidden_env = env;
                        // (a linear decrease going negative also lands here)
                        if env as u32 > 0x7FF {
                            env = if env < 0 { 0 } else { 0x7FF };
                            if v.env_mode == ATTACK { v.env_mode = DECAY; }
                        }
                        if self.counters[SELECT[rate]] & MASK[rate] == 0 { v.env = env; }
                        }
                    }
                }

                // pitch, then BRR decoding when the position passed the buffered samples
                let old_pos = v.interp_pos;
                let mut interp_pos = (old_pos & 0x3FFF) + pitch;
                if interp_pos > 0x7FFF { interp_pos = 0x7FFF; }
                v.interp_pos = interp_pos;
                if old_pos >= 0x4000 {
                    let at = v.brr_addr + v.brr_offset;
                    let mut nybbles = (ram[at as usize & 0xFFFF] as i32) << 8 | ram[(at + 1) as usize & 0xFFFF] as i32;
                    let mut brr_offset = v.brr_offset + 2;
                    if brr_offset >= 9 {
                        let mut brr_addr = (v.brr_addr + 9) & 0xFFFF;
                        if brr_header & 1 != 0 {
                            brr_addr = sample_ptr(ram, 1);
                            if v.kon_delay == 0 { self.regs[R_ENDX] |= vbit as u8; }
                        }
                        v.brr_addr = brr_addr;
                        brr_offset = 1;
                    }
                    v.brr_offset = brr_offset;

                    // 0: >>1, 1…12: <<0…11, 13…15: the sign alone, <<11
                    const SHIFTS: [u32; 32] = [13, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 16, 16, 16, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 11, 11, 11];
                    let scale = (brr_header >> 4) as usize;
                    let (rs, ls) = (SHIFTS[scale], SHIFTS[scale + 16]);
                    let filter = brr_header & 0x0C;
                    let pos0 = v.buf_pos;
                    for p in pos0..pos0 + 4 {
                        let mut s = ((((nybbles as i16 as i32) >> rs) as u16 as i32) << ls) as i16 as i32;
                        let p1 = v.buf[p + 11];
                        let p2 = v.buf[p + 10] >> 1;
                        if filter >= 8 {
                            s += p1;
                            s -= p2;
                            if filter == 8 {
                                s += p2 >> 4;
                                s += (p1 * -3) >> 6;
                            } else {
                                s += (p1 * -13) >> 7;
                                s += (p2 * 3) >> 4;
                            }
                        } else if filter != 0 {
                            s += p1 >> 1;
                            s += (-p1) >> 5;
                        }
                        s = (clamp16(s) * 2) as i16 as i32;
                        v.buf[p] = s;
                        v.buf[p + 12] = s;
                        nybbles <<= 4;
                    }
                    v.buf_pos = if pos0 + 4 >= 12 { 0 } else { pos0 + 4 };
                }
            }

            // echo: read this sample's slot, then the FIR over the last 8
            let echo_offset = self.echo_offset;
            let e = ((self.regs[R_ESA] as i32 * 0x100 + echo_offset) & 0xFFFF) as usize;
            if echo_offset == 0 { self.echo_length = (self.regs[R_EDL] as i32 & 0x0F) * 0x800; }
            let mut next = echo_offset + 4;
            if next >= self.echo_length { next = 0; }
            self.echo_offset = next;

            let mut in_l = (ram[e] as i32 | (ram[e + 1] as i32) << 8) as i16 as i32;
            let mut in_r = (ram[e + 2] as i32 | (ram[e + 3] as i32) << 8) as i16 as i32;
            self.echo_hist_pos += 1;
            if self.echo_hist_pos >= 8 { self.echo_hist_pos = 0; }
            let hp = self.echo_hist_pos;
            self.echo_hist[hp] = [in_l, in_r];
            self.echo_hist[hp + 8] = [in_l, in_r];
            let fir = |i: usize| self.regs[R_FIR + i * 0x10] as i8 as i32;
            in_l = in_l.wrapping_mul(fir(7));
            in_r = in_r.wrapping_mul(fir(7));
            for i in 0..7 {
                let c = fir(i);
                in_l = in_l.wrapping_add(self.echo_hist[hp + i + 1][0].wrapping_mul(c));
                in_r = in_r.wrapping_add(self.echo_hist[hp + i + 1][1].wrapping_mul(c));
            }

            if self.regs[R_FLG] & 0x20 == 0 {
                let efb = self.regs[R_EFB] as i8 as i32;
                let l = clamp16((echo_l >> 7).wrapping_add(in_l.wrapping_mul(efb) >> 14));
                let r = clamp16((echo_r >> 7).wrapping_add(in_r.wrapping_mul(efb) >> 14));
                ram[e] = l as u8;
                ram[e + 1] = (l >> 8) as u8;
                ram[e + 2] = r as u8;
                ram[e + 3] = (r >> 8) as u8;
            }

            let mut l = clamp16(main_l.wrapping_mul(mvoll).wrapping_add(in_l.wrapping_mul(evoll)) >> 14);
            let mut r = clamp16(main_r.wrapping_mul(mvolr).wrapping_add(in_r.wrapping_mul(evolr)) >> 14);
            if self.regs[R_FLG] & 0x40 != 0 {
                l = 0;
                r = 0;
            }
            out.push(l as i16);
            out.push(r as i16);
        }
    }
}
