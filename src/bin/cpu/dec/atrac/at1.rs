//! ATRAC1 (MiniDisc). Each channel's 212-byte sound unit codes 512 samples: a QMF tree splits them into
//! low (0–5.5 kHz, 128 samples), mid (5.5–11 kHz, 128) and high (11–22 kHz, 256) bands, each an MDCT of one long
//! block or 4 / 4 / 8 short ones, with 52 block floating units of word length + scale factor.
use super::dsp::{fmul_window, iqmf_in, iqmf_out, sf_table, sine_window, Bits, Imdct};
use super::Codec;

pub const SU: usize = 212;
const BFU_AMOUNT1: [usize; 8] = [20, 28, 32, 36, 40, 44, 48, 52];
const BFU_AMOUNT2: [usize; 4] = [0, 112, 176, 208];
const BFU_AMOUNT3: [usize; 8] = [0, 24, 36, 48, 72, 108, 132, 156];
const BFU_BANDS: [usize; 4] = [0, 20, 36, 52];
const SPECS_PER_BFU: [usize; 52] = [
    8, 8, 8, 8, 4, 4, 4, 4, 8, 8, 8, 8, 6, 6, 6, 6, 6, 6, 6, 6,
    6, 6, 6, 6, 7, 7, 7, 7, 9, 9, 9, 9, 10, 10, 10, 10,
    12, 12, 12, 12, 12, 12, 12, 12, 20, 20, 20, 20, 20, 20, 20, 20,
];
const BFU_START_LONG: [usize; 52] = [
    0, 8, 16, 24, 32, 36, 40, 44, 48, 56, 64, 72, 80, 86, 92, 98, 104, 110, 116, 122,
    128, 134, 140, 146, 152, 159, 166, 173, 180, 189, 198, 207, 216, 226, 236, 246,
    256, 268, 280, 292, 304, 316, 328, 340, 352, 372, 392, 412, 432, 452, 472, 492,
];
const BFU_START_SHORT: [usize; 52] = [
    0, 32, 64, 96, 8, 40, 72, 104, 12, 44, 76, 108, 20, 52, 84, 116, 26, 58, 90, 122,
    128, 160, 192, 224, 134, 166, 198, 230, 141, 173, 205, 237, 150, 182, 214, 246,
    256, 288, 320, 352, 384, 416, 448, 480, 268, 300, 332, 364, 396, 428, 460, 492,
];
const BAND_SAMPLES: [usize; 3] = [128, 128, 256];

struct Chan {
    /// this and the previous unit's IMDCT outputs (the previous one's tails overlap this one)
    spec: [[f32; 512]; 2],
    fst: [f32; 46],
    snd: [f32; 46],
    /// the high band, 39 samples late to line up with the QMF'd low + mid
    last: [f32; 256 + 39],
}

pub struct At1 { ch: Vec<Chan>, mdct: [Imdct; 3], win: Vec<f32>, coef: [f32; 512], bands: [[f32; 256]; 3], tmp: Vec<f32>, lm: [f32; 256], blk: [f32; 256] }

impl At1 {
    pub fn new(channels: usize) -> At1 {
        let s = -1.0 / 32768.0;
        At1 {
            ch: (0..channels).map(|_| Chan { spec: [[0.0; 512]; 2], fst: [0.0; 46], snd: [0.0; 46], last: [0.0; 295] }).collect(),
            mdct: [Imdct::new(32, s), Imdct::new(128, s), Imdct::new(256, s)],
            win: sine_window(32), coef: [0.0; 512], bands: [[0.0; 256]; 3], tmp: Vec::new(), lm: [0.0; 256], blk: [0.0; 256],
        }
    }

    /// One sound unit into `out` (512 samples); false when it doesn't parse.
    fn unit(&mut self, c: usize, su: &[u8], out: &mut [f32]) -> bool {
        let mut b = Bits::new(su);
        // block size modes
        let mut log2 = [0usize; 3];
        for l in log2.iter_mut().take(2) {
            let v = b.get(2);
            if v & 1 != 0 { return false; }
            *l = 2 - v as usize;
        }
        let v = b.get(2);
        if v != 0 && v != 3 { return false; }
        log2[2] = 3 - v as usize;
        b.skip(2);
        // word lengths and scale factors
        let nbfu = BFU_AMOUNT1[b.get(3) as usize];
        let mut used = nbfu * 10 + 32 + BFU_AMOUNT2[b.get(2) as usize] + (BFU_AMOUNT3[b.get(3) as usize] << 1);
        let mut idwl = [0usize; 52];
        let mut idsf = [0usize; 52];
        for w in idwl.iter_mut().take(nbfu) { *w = b.get(4) as usize; }
        for s in idsf.iter_mut().take(nbfu) { *s = b.get(6) as usize; }
        let sft = sf_table();
        for band in 0..3 {
            for bfu in BFU_BANDS[band]..BFU_BANDS[band + 1] {
                let n = SPECS_PER_BFU[bfu];
                let wl = idwl[bfu] + (idwl[bfu] != 0) as usize;
                used += wl * n;
                if used > SU * 8 { return false; }
                let pos = if log2[band] != 0 { BFU_START_SHORT[bfu] } else { BFU_START_LONG[bfu] };
                if wl != 0 {
                    let q = sft[idsf[bfu]] / ((1i32 << (wl - 1)) - 1) as f32;
                    for i in 0..n { self.coef[pos + i] = b.sget(wl as u32) as f32 * q; }
                } else {
                    self.coef[pos..pos + n].fill(0.0);
                }
            }
        }
        // IMDCT of each band's blocks, overlapped with 16-sample sine slopes
        let ch = &mut self.ch[c];
        let [cur, prev] = &mut ch.spec;
        let (mut ref_pos, mut pos) = (0usize, 0usize);
        for band in 0..3 {
            let bs = BAND_SAMPLES[band];
            let blocks = 1usize << log2[band];
            let (size, which) = if blocks == 1 { (bs, if band == 2 { 2 } else { 1 }) } else { (32, 0) };
            let mut start = 0usize;
            let mut pv: [f32; 16] = prev[ref_pos + bs - 16..ref_pos + bs].try_into().unwrap();
            for _ in 0..blocks {
                let x = &mut self.coef[pos..pos + size];
                if band != 0 { x.reverse(); }
                self.mdct[which].half(x, &mut self.blk[..size]);
                cur[ref_pos + start..ref_pos + start + size].copy_from_slice(&self.blk[..size]);
                fmul_window(&mut self.bands[band][start..start + 32], &pv, &self.blk[..16], &self.win, 16);
                pv.copy_from_slice(&self.blk[16..32]);
                start += size;
                pos += size;
            }
            if blocks == 1 { self.bands[band][32..bs].copy_from_slice(&cur[ref_pos + 16..ref_pos + bs - 16]); }
            ref_pos += bs;
        }
        ch.spec.swap(0, 1);
        // QMF synthesis: low + mid, then that + the delayed high band
        iqmf_in(&self.bands[0][..128], &self.bands[1][..128], 128, &mut ch.fst, &mut self.tmp);
        iqmf_out(&self.tmp, 128, &mut self.lm);
        ch.last.copy_within(256..295, 0);
        ch.last[39..].copy_from_slice(&self.bands[2]);
        iqmf_in(&self.lm, &ch.last[..256], 256, &mut ch.snd, &mut self.tmp);
        iqmf_out(&self.tmp, 256, out);
        !b.over()
    }
}

impl Codec for At1 {
    fn decode(&mut self, pkt: &[u8], out: &mut [Vec<f32>]) -> bool {
        let mut ok = pkt.len() >= SU * self.ch.len();
        for c in 0..self.ch.len() {
            let su = pkt.get(SU * c..SU * (c + 1)).unwrap_or(&[]);
            if !ok || !self.unit(c, su, &mut out[c][..512]) { out[c][..512].fill(0.0); ok = false; }
        }
        ok
    }
}
