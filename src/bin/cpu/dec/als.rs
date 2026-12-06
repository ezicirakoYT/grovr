//! MPEG-4 ALS (Audio Lossless Coding, ISO/IEC 14496-3 subpart 11): raw .als files (the ALSSpecificConfig with its
//! 'ALS\0' signature, then the frames) and ALS inside MP4 (an 'mp4a' sample entry whose AudioSpecificConfig has
//! audio object type 36). Written from the standard's syntax, with FFmpeg's alsdec.c / bgmc.c / mlz.c as the
//! behavioural reference: the output matches FFmpeg's sample for sample, including its handling of the conformance
//! files' odd corners (overdetermined block structures in the last frame, the floating-point mantissa rules). For
//! floating point it follows current FFmpeg (master), which fixed two bugs FFmpeg 8.0 still has: samples whose
//! integer part is zero carry their whole 32-bit word (8.0 keeps only 23 bits), and MLZ-coded words are taken in
//! order (8.0 repeats the first one).
//! Damage: a bad frame ends its unit; decoding resumes at the next MP4 sample or the next random access unit (raw
//! files that record RA unit sizes), with silence standing in for the frames lost, else the stream ends.
//!
//! Implemented: frames and random access units (sizes in the frames, in the header, or none), block switching,
//! short-term prediction with adaptive order and PARCOR coefficients (all four coefficient tables), progressive
//! prediction at random access blocks, long-term prediction, Rice and BGMC entropy coding with sub-blocks, LSB
//! shifting, joint stereo (difference coding), multi-channel coding (inter-channel weighting with time
//! differences), channel sorting, 8-32-bit integer and 32-bit floating point (MLZ-coded mantissas).
//! Not implemented: RLS-LMS prediction (open returns Err).
use super::{tags, Info, Stream};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

pub const EXTS: &[&str] = &["als"];

/// At most this many frames per read.
const CHUNK: usize = 16384;

// ---------------------------------------------------------------- bit reader

/// MSB-first bit reader over a byte slice. Reads past the end return zero bits; `left()` goes negative.
struct Bits<'a> { d: &'a [u8], pos: usize, len: usize }
impl<'a> Bits<'a> {
    fn new(d: &'a [u8]) -> Self { Bits { d, pos: 0, len: d.len() * 8 } }
    #[inline(always)]
    fn peek64(&self) -> u64 {
        let i = self.pos >> 3;
        let w = if i + 8 <= self.d.len() {
            u64::from_be_bytes(self.d[i..i + 8].try_into().unwrap())
        } else {
            let mut b = [0u8; 8];
            if i < self.d.len() { let n = self.d.len() - i; b[..n].copy_from_slice(&self.d[i..]); }
            u64::from_be_bytes(b)
        };
        w << (self.pos & 7)
    }
    /// n bits (0..=32) as unsigned
    #[inline(always)]
    fn get(&mut self, n: u32) -> u32 {
        if n == 0 { return 0; }
        let v = (self.peek64() >> (64 - n)) as u32;
        self.pos += n as usize;
        v
    }
    #[inline(always)]
    fn bit(&mut self) -> u32 { self.get(1) }
    /// n bits (0..=32) sign-extended
    fn sget(&mut self, n: u32) -> i32 {
        if n == 0 { return 0; }
        ((self.get(n) << (32 - n)) as i32) >> (32 - n)
    }
    fn left(&self) -> i64 { self.len as i64 - self.pos as i64 }
    fn skip(&mut self, n: usize) { self.pos += n; }
    fn align(&mut self) { self.pos = (self.pos + 7) & !7; }
    /// Counts 1 bits up to a 0 (consumed) or `max` bits.
    #[inline(always)]
    fn unary(&mut self, max: u32) -> u32 {
        let mut q = 0u32;
        while q < max {
            let valid = 64 - (self.pos & 7) as u32;
            let ones = (!self.peek64()).leading_zeros().min(valid);
            let room = max - q;
            if ones >= room { self.pos += room as usize; return max; }
            if ones < valid { self.pos += ones as usize + 1; return q + ones; }
            self.pos += ones as usize;
            q += ones;
        }
        q
    }
    /// A Rice codeword with parameter k (0..=32), ALS's signed mapping.
    #[inline(always)]
    fn rice(&mut self, k: u32) -> i32 {
        let max = (self.left() - k as i64).clamp(0, u32::MAX as i64) as u32;
        let mut q = self.unary(max);
        let r = if k > 0 { self.bit() } else { (q & 1 == 0) as u32 };
        if k > 1 { q = (q << (k - 1)).wrapping_add(self.get(k - 1)); } else if k == 0 { q >>= 1; }
        if r != 0 { q as i32 } else { !(q as i32) }
    }
}

fn ceil_log2(x: u64) -> u32 { if x <= 1 { 0 } else { 64 - (x - 1).leading_zeros() } }

// ---------------------------------------------------------------- tables

const PARCOR_RICE: [[(i32, u32); 20]; 3] = [
    [(-52, 4), (-29, 5), (-31, 4), (19, 4), (-16, 4), (12, 3), (-7, 3), (9, 3), (-5, 3), (6, 3),
     (-4, 3), (3, 3), (-3, 2), (3, 2), (-2, 2), (3, 2), (-1, 2), (2, 2), (-1, 2), (2, 2)],
    [(-58, 3), (-42, 4), (-46, 4), (37, 5), (-36, 4), (29, 4), (-29, 4), (25, 4), (-23, 4), (20, 4),
     (-17, 4), (16, 4), (-12, 4), (12, 3), (-10, 4), (7, 3), (-4, 4), (3, 3), (-1, 3), (1, 3)],
    [(-59, 3), (-45, 5), (-50, 4), (38, 4), (-39, 4), (32, 4), (-30, 4), (25, 3), (-23, 3), (20, 3),
     (-20, 3), (16, 3), (-13, 3), (10, 3), (-7, 3), (3, 3), (0, 3), (-1, 3), (2, 3), (-1, 2)],
];
/// The scaled PARCOR value for the first two coefficients' index i (0..128).
fn parcor_scaled(i: i32) -> i32 { 32 + ((i * (i + 1)) << 7) - (1 << 20) }
const LTP_GAIN: [[i32; 4]; 4] = [[0, 8, 16, 24], [32, 40, 48, 56], [64, 70, 76, 82], [88, 92, 96, 100]];
const MCC_WEIGHT: [i32; 32] = [
    204, 192, 179, 166, 153, 140, 128, 115, 102, 89, 76, 64, 51, 38, 25, 12,
    0, -12, -25, -38, -51, -64, -76, -89, -102, -115, -128, -140, -153, -166, -179, -192,
];
const TAIL_CODE: [[i32; 6]; 16] = [
    [74, 44, 25, 13, 7, 3], [68, 42, 24, 13, 7, 3], [58, 39, 23, 13, 7, 3], [126, 70, 37, 19, 10, 5],
    [132, 70, 37, 20, 10, 5], [124, 70, 38, 20, 10, 5], [120, 69, 37, 20, 11, 5], [116, 67, 37, 20, 11, 5],
    [108, 66, 36, 20, 10, 5], [102, 62, 36, 20, 10, 5], [88, 58, 34, 19, 10, 5], [162, 89, 49, 25, 13, 7],
    [156, 87, 49, 26, 14, 7], [150, 86, 47, 26, 14, 7], [142, 84, 47, 26, 14, 7], [131, 79, 46, 26, 14, 7],
];

// BGMC cumulative frequency tables (ISO/IEC 14496-3 Table 11.x)
const CF_TABLES_1: [[u16; 129]; 3] = [
    [
        16384, 16066, 15748, 15431, 15114, 14799, 14485, 14173, 13861, 13552, 13243, 12939, 12635, 12336, 12038, 11745, 11452, 11161, 10870, 10586, 10303, 10027, 9751, 9483,
        9215, 8953, 8692, 8440, 8189, 7946, 7704, 7472, 7240, 7008, 6776, 6554, 6333, 6122, 5912, 5711, 5512, 5320, 5128, 4947, 4766, 4595, 4425, 4264,
        4104, 3946, 3788, 3640, 3493, 3355, 3218, 3090, 2963, 2842, 2721, 2609, 2498, 2395, 2292, 2196, 2100, 2004, 1908, 1820, 1732, 1651, 1570, 1497,
        1424, 1355, 1287, 1223, 1161, 1100, 1044, 988, 938, 888, 839, 790, 746, 702, 662, 623, 588, 553, 520, 488, 459, 431, 405, 380,
        357, 334, 311, 288, 268, 248, 230, 213, 197, 182, 168, 154, 142, 130, 119, 108, 99, 90, 81, 72, 64, 56, 49, 42,
        36, 30, 25, 20, 15, 11, 7, 3, 0,
    ],
    [
        16384, 16080, 15776, 15473, 15170, 14868, 14567, 14268, 13970, 13674, 13378, 13086, 12794, 12505, 12218, 11936, 11654, 11373, 11092, 10818, 10544, 10276, 10008, 9749,
        9490, 9236, 8982, 8737, 8492, 8256, 8020, 7792, 7564, 7336, 7108, 6888, 6669, 6459, 6249, 6050, 5852, 5660, 5468, 5286, 5104, 4931, 4760, 4598,
        4436, 4275, 4115, 3965, 3816, 3674, 3534, 3403, 3272, 3147, 3023, 2907, 2792, 2684, 2577, 2476, 2375, 2274, 2173, 2079, 1986, 1897, 1810, 1724,
        1645, 1567, 1493, 1419, 1351, 1284, 1222, 1161, 1105, 1050, 995, 941, 891, 842, 797, 753, 713, 673, 636, 599, 566, 533, 503, 473,
        446, 419, 392, 365, 340, 316, 294, 272, 253, 234, 216, 199, 184, 169, 155, 142, 130, 118, 106, 95, 85, 75, 66, 57,
        49, 41, 34, 27, 21, 15, 10, 5, 0,
    ],
    [
        16384, 16092, 15801, 15510, 15219, 14930, 14641, 14355, 14069, 13785, 13501, 13219, 12938, 12661, 12384, 12112, 11841, 11571, 11301, 11037, 10773, 10514, 10256, 10005,
        9754, 9508, 9263, 9025, 8787, 8557, 8327, 8103, 7879, 7655, 7431, 7215, 7000, 6792, 6585, 6387, 6190, 5998, 5807, 5625, 5445, 5272, 5100, 4937,
        4774, 4613, 4452, 4301, 4150, 4007, 3865, 3731, 3597, 3469, 3341, 3218, 3099, 2981, 2869, 2758, 2652, 2546, 2440, 2334, 2234, 2134, 2041, 1949,
        1864, 1779, 1699, 1620, 1547, 1474, 1407, 1340, 1278, 1217, 1157, 1097, 1043, 989, 940, 891, 846, 801, 759, 718, 680, 643, 609, 575,
        543, 511, 479, 447, 418, 389, 363, 337, 314, 291, 270, 249, 230, 212, 195, 179, 164, 149, 135, 121, 108, 96, 85, 74,
        64, 54, 45, 36, 28, 20, 13, 6, 0,
    ],
];
const CF_TABLES_2: [[u16; 193]; 8] = [
    [
        16384, 16104, 15825, 15546, 15268, 14991, 14714, 14439, 14164, 13891, 13620, 13350, 13081, 12815, 12549, 12287, 12025, 11765, 11505, 11250, 10996, 10746, 10497, 10254,
        10011, 9772, 9534, 9303, 9072, 8848, 8624, 8406, 8188, 7970, 7752, 7539, 7327, 7123, 6919, 6724, 6529, 6339, 6150, 5970, 5790, 5618, 5446, 5282,
        5119, 4957, 4795, 4642, 4490, 4345, 4201, 4065, 3929, 3798, 3669, 3547, 3425, 3310, 3196, 3086, 2976, 2866, 2756, 2650, 2545, 2447, 2350, 2260,
        2170, 2085, 2000, 1921, 1843, 1770, 1698, 1632, 1566, 1501, 1436, 1376, 1316, 1261, 1207, 1157, 1108, 1061, 1015, 973, 931, 893, 855, 819,
        783, 747, 711, 677, 644, 614, 584, 557, 530, 505, 480, 458, 436, 416, 396, 378, 360, 343, 326, 310, 295, 281, 267, 255,
        243, 232, 221, 211, 201, 192, 183, 174, 166, 158, 150, 142, 134, 126, 119, 112, 106, 100, 95, 90, 85, 80, 76, 72,
        69, 66, 63, 60, 57, 54, 51, 48, 46, 44, 42, 40, 38, 36, 34, 33, 32, 31, 30, 29, 28, 27, 26, 25,
        24, 23, 22, 21, 20, 19, 18, 17, 16, 15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1,
        0,
    ],
    [
        16384, 16116, 15849, 15582, 15316, 15050, 14785, 14521, 14257, 13995, 13734, 13476, 13218, 12963, 12708, 12457, 12206, 11956, 11706, 11460, 11215, 10975, 10735, 10500,
        10265, 10034, 9803, 9579, 9355, 9136, 8917, 8703, 8489, 8275, 8061, 7853, 7645, 7444, 7244, 7051, 6858, 6671, 6484, 6305, 6127, 5956, 5785, 5622,
        5459, 5298, 5137, 4983, 4830, 4684, 4539, 4401, 4263, 4131, 3999, 3874, 3750, 3632, 3515, 3401, 3287, 3173, 3059, 2949, 2840, 2737, 2635, 2539,
        2444, 2354, 2264, 2181, 2098, 2020, 1943, 1872, 1801, 1731, 1661, 1596, 1532, 1472, 1412, 1357, 1303, 1251, 1200, 1153, 1106, 1063, 1020, 979,
        938, 897, 856, 818, 780, 746, 712, 681, 650, 621, 592, 566, 540, 517, 494, 473, 452, 431, 410, 391, 373, 356, 340, 325,
        310, 296, 282, 270, 258, 247, 236, 225, 214, 203, 192, 182, 172, 162, 153, 144, 136, 128, 121, 114, 108, 102, 97, 92,
        87, 82, 77, 73, 69, 65, 62, 59, 56, 53, 50, 47, 45, 43, 41, 39, 37, 35, 33, 31, 29, 27, 26, 25,
        24, 23, 22, 21, 20, 19, 18, 17, 16, 15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1,
        0,
    ],
    [
        16384, 16128, 15872, 15617, 15362, 15107, 14853, 14600, 14347, 14096, 13846, 13597, 13350, 13105, 12860, 12618, 12376, 12135, 11894, 11657, 11421, 11189, 10957, 10730,
        10503, 10279, 10056, 9838, 9620, 9407, 9195, 8987, 8779, 8571, 8363, 8159, 7955, 7758, 7561, 7371, 7182, 6997, 6812, 6635, 6459, 6289, 6120, 5957,
        5795, 5634, 5473, 5319, 5165, 5018, 4871, 4732, 4593, 4458, 4324, 4197, 4071, 3951, 3831, 3714, 3597, 3480, 3363, 3250, 3138, 3032, 2927, 2828,
        2729, 2635, 2541, 2453, 2366, 2284, 2202, 2126, 2050, 1975, 1900, 1830, 1761, 1697, 1633, 1574, 1515, 1459, 1403, 1351, 1300, 1252, 1205, 1160,
        1115, 1070, 1025, 982, 939, 899, 860, 824, 789, 756, 723, 693, 663, 636, 609, 584, 559, 535, 511, 489, 467, 447, 427, 409,
        391, 374, 358, 343, 328, 313, 300, 287, 274, 261, 248, 235, 223, 211, 200, 189, 179, 169, 160, 151, 143, 135, 128, 121,
        115, 109, 103, 97, 92, 87, 82, 77, 73, 69, 65, 61, 58, 55, 52, 49, 46, 43, 40, 37, 35, 33, 31, 29,
        27, 25, 23, 21, 20, 19, 18, 17, 16, 15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1,
        0,
    ],
    [
        16384, 16139, 15894, 15649, 15405, 15162, 14919, 14677, 14435, 14195, 13955, 13717, 13479, 13243, 13008, 12775, 12542, 12310, 12079, 11851, 11623, 11399, 11176, 10956,
        10737, 10521, 10305, 10094, 9883, 9677, 9471, 9268, 9065, 8862, 8659, 8459, 8260, 8067, 7874, 7688, 7502, 7321, 7140, 6965, 6790, 6621, 6452, 6290,
        6128, 5968, 5808, 5655, 5503, 5356, 5209, 5069, 4929, 4794, 4660, 4532, 4404, 4282, 4160, 4041, 3922, 3803, 3684, 3568, 3452, 3343, 3234, 3131,
        3029, 2931, 2833, 2741, 2649, 2563, 2477, 2396, 2316, 2236, 2157, 2083, 2009, 1940, 1871, 1807, 1743, 1683, 1623, 1567, 1511, 1459, 1407, 1357,
        1307, 1257, 1207, 1159, 1111, 1067, 1023, 983, 943, 905, 868, 834, 800, 769, 738, 709, 681, 653, 625, 600, 575, 552, 529, 508,
        487, 466, 447, 428, 410, 392, 376, 360, 344, 328, 313, 298, 283, 268, 255, 242, 230, 218, 207, 196, 186, 176, 167, 158,
        150, 142, 135, 128, 121, 114, 108, 102, 97, 92, 87, 82, 78, 74, 70, 66, 62, 58, 54, 50, 47, 44, 41, 38,
        35, 32, 30, 28, 26, 24, 22, 20, 18, 16, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1,
        0,
    ],
    [
        16384, 16149, 15915, 15681, 15447, 15214, 14981, 14749, 14517, 14286, 14055, 13827, 13599, 13373, 13147, 12923, 12699, 12476, 12253, 12034, 11815, 11599, 11383, 11171,
        10959, 10750, 10541, 10337, 10133, 9933, 9733, 9536, 9339, 9142, 8945, 8751, 8557, 8369, 8181, 7998, 7816, 7638, 7460, 7288, 7116, 6950, 6785, 6625,
        6465, 6306, 6147, 5995, 5843, 5697, 5551, 5411, 5271, 5135, 5000, 4871, 4742, 4618, 4495, 4374, 4253, 4132, 4011, 3893, 3775, 3663, 3552, 3446,
        3340, 3239, 3138, 3043, 2948, 2858, 2768, 2684, 2600, 2516, 2433, 2355, 2278, 2205, 2133, 2065, 1997, 1932, 1867, 1807, 1747, 1690, 1634, 1580,
        1526, 1472, 1418, 1366, 1314, 1266, 1218, 1174, 1130, 1088, 1047, 1009, 971, 936, 901, 868, 836, 804, 772, 743, 714, 685, 658, 631,
        606, 582, 559, 536, 515, 494, 475, 456, 437, 418, 399, 380, 362, 344, 328, 312, 297, 283, 270, 257, 245, 233, 222, 211,
        201, 191, 181, 172, 163, 155, 147, 139, 132, 125, 119, 113, 107, 101, 96, 91, 86, 81, 76, 71, 66, 62, 58, 54,
        50, 46, 43, 40, 37, 34, 31, 28, 26, 24, 22, 20, 18, 16, 14, 12, 10, 8, 6, 5, 4, 3, 2, 1,
        0,
    ],
    [
        16384, 16159, 15934, 15709, 15485, 15261, 15038, 14816, 14594, 14373, 14152, 13933, 13714, 13497, 13280, 13065, 12850, 12636, 12422, 12211, 12000, 11791, 11583, 11378,
        11173, 10971, 10769, 10571, 10373, 10179, 9985, 9793, 9601, 9409, 9217, 9029, 8842, 8658, 8475, 8297, 8120, 7946, 7773, 7604, 7435, 7271, 7108, 6950,
        6792, 6634, 6477, 6326, 6175, 6029, 5883, 5742, 5602, 5466, 5330, 5199, 5068, 4943, 4818, 4696, 4574, 4452, 4330, 4211, 4093, 3979, 3866, 3759,
        3652, 3549, 3446, 3348, 3250, 3157, 3065, 2977, 2889, 2802, 2716, 2634, 2553, 2476, 2399, 2326, 2254, 2185, 2117, 2052, 1987, 1926, 1866, 1808,
        1750, 1692, 1634, 1578, 1522, 1470, 1418, 1369, 1321, 1275, 1229, 1187, 1145, 1105, 1066, 1027, 991, 955, 919, 883, 850, 817, 786, 756,
        728, 700, 674, 648, 624, 600, 578, 556, 534, 512, 490, 468, 447, 426, 407, 388, 371, 354, 338, 322, 307, 293, 280, 267,
        255, 243, 231, 219, 209, 199, 189, 179, 170, 161, 153, 145, 138, 131, 124, 117, 111, 105, 99, 93, 87, 81, 76, 71,
        66, 61, 57, 53, 49, 45, 42, 39, 36, 33, 30, 27, 24, 21, 19, 17, 15, 13, 11, 9, 7, 5, 3, 1,
        0,
    ],
    [
        16384, 16169, 15954, 15739, 15524, 15310, 15096, 14883, 14670, 14458, 14246, 14035, 13824, 13614, 13405, 13198, 12991, 12785, 12579, 12376, 12173, 11972, 11772, 11574,
        11377, 11182, 10987, 10795, 10603, 10414, 10226, 10040, 9854, 9668, 9482, 9299, 9116, 8937, 8759, 8585, 8411, 8241, 8071, 7906, 7741, 7580, 7419, 7263,
        7107, 6952, 6797, 6647, 6497, 6353, 6209, 6070, 5931, 5796, 5661, 5531, 5401, 5275, 5150, 5027, 4904, 4781, 4658, 4538, 4419, 4304, 4190, 4081,
        3972, 3867, 3762, 3662, 3562, 3467, 3372, 3281, 3191, 3101, 3012, 2928, 2844, 2764, 2684, 2608, 2533, 2460, 2387, 2318, 2250, 2185, 2121, 2059,
        1997, 1935, 1873, 1813, 1754, 1698, 1642, 1588, 1535, 1483, 1433, 1384, 1338, 1292, 1249, 1206, 1165, 1125, 1085, 1045, 1008, 971, 937, 903,
        871, 840, 810, 780, 752, 724, 698, 672, 647, 622, 597, 572, 548, 524, 502, 480, 460, 440, 421, 403, 386, 369, 353, 337,
        323, 309, 295, 281, 268, 255, 243, 231, 220, 209, 199, 189, 180, 171, 163, 155, 147, 139, 131, 123, 116, 109, 102, 95,
        89, 83, 77, 72, 67, 62, 57, 52, 48, 44, 40, 36, 32, 28, 25, 22, 19, 16, 13, 10, 8, 6, 4, 2,
        0,
    ],
    [
        16384, 16177, 15970, 15764, 15558, 15353, 15148, 14944, 14740, 14537, 14334, 14132, 13930, 13729, 13529, 13330, 13131, 12933, 12735, 12539, 12343, 12150, 11957, 11766,
        11576, 11388, 11200, 11015, 10830, 10647, 10465, 10285, 10105, 9925, 9745, 9568, 9391, 9218, 9045, 8876, 8707, 8541, 8375, 8213, 8051, 7894, 7737, 7583,
        7429, 7277, 7125, 6977, 6830, 6687, 6544, 6406, 6268, 6133, 5998, 5868, 5738, 5612, 5487, 5364, 5241, 5118, 4995, 4875, 4755, 4640, 4525, 4414,
        4304, 4198, 4092, 3990, 3888, 3790, 3693, 3600, 3507, 3415, 3323, 3235, 3147, 3064, 2981, 2902, 2823, 2746, 2670, 2594, 2522, 2450, 2382, 2314,
        2248, 2182, 2116, 2050, 1987, 1924, 1864, 1804, 1748, 1692, 1638, 1585, 1534, 1484, 1437, 1390, 1346, 1302, 1258, 1215, 1174, 1133, 1095, 1057,
        1021, 986, 952, 918, 887, 856, 827, 798, 770, 742, 714, 686, 659, 632, 607, 582, 559, 536, 514, 492, 472, 452, 433, 415,
        398, 381, 364, 348, 333, 318, 304, 290, 277, 264, 252, 240, 229, 218, 208, 198, 188, 178, 168, 158, 149, 140, 132, 124,
        116, 108, 101, 94, 87, 81, 75, 69, 64, 59, 54, 49, 44, 39, 35, 31, 27, 23, 19, 15, 12, 9, 6, 3,
        0,
    ],
];
const CF_TABLES_3: [[u16; 257]; 5] = [
    [
        16384, 16187, 15990, 15793, 15597, 15401, 15205, 15009, 14813, 14618, 14423, 14230, 14037, 13845, 13653, 13463, 13273, 13083, 12894, 12706, 12518, 12332, 12146, 11962,
        11778, 11597, 11416, 11237, 11059, 10882, 10706, 10532, 10358, 10184, 10010, 9838, 9666, 9497, 9328, 9163, 8999, 8837, 8675, 8517, 8359, 8205, 8051, 7901,
        7751, 7602, 7453, 7308, 7163, 7022, 6882, 6745, 6609, 6476, 6343, 6214, 6085, 5960, 5835, 5712, 5589, 5466, 5343, 5223, 5103, 4987, 4872, 4761,
        4650, 4542, 4435, 4332, 4229, 4130, 4031, 3936, 3841, 3747, 3653, 3563, 3473, 3387, 3302, 3220, 3138, 3059, 2980, 2905, 2830, 2759, 2688, 2619,
        2550, 2481, 2412, 2345, 2278, 2215, 2152, 2092, 2032, 1974, 1917, 1863, 1809, 1758, 1707, 1659, 1611, 1564, 1517, 1473, 1429, 1387, 1346, 1307,
        1268, 1230, 1193, 1158, 1123, 1090, 1058, 1026, 994, 962, 930, 899, 869, 841, 813, 786, 760, 735, 710, 687, 664, 643, 622, 602,
        582, 562, 543, 525, 507, 490, 473, 457, 442, 427, 412, 398, 385, 373, 361, 349, 337, 325, 313, 301, 290, 279, 269, 259,
        249, 240, 231, 222, 214, 206, 199, 192, 185, 178, 171, 165, 159, 153, 148, 143, 138, 133, 128, 123, 119, 115, 111, 107,
        103, 99, 95, 91, 87, 83, 80, 77, 74, 71, 68, 65, 63, 61, 59, 57, 55, 53, 51, 49, 47, 45, 43, 41,
        40, 39, 38, 37, 36, 35, 34, 33, 32, 31, 30, 29, 28, 27, 26, 25, 24, 23, 22, 21, 20, 19, 18, 17,
        16, 15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0,
    ],
    [
        16384, 16195, 16006, 15817, 15629, 15441, 15253, 15065, 14878, 14692, 14506, 14321, 14136, 13952, 13768, 13585, 13402, 13219, 13037, 12857, 12677, 12499, 12321, 12144,
        11967, 11792, 11617, 11444, 11271, 11100, 10930, 10762, 10594, 10426, 10258, 10091, 9925, 9761, 9598, 9438, 9278, 9120, 8963, 8809, 8655, 8504, 8354, 8207,
        8060, 7914, 7769, 7627, 7485, 7347, 7209, 7074, 6939, 6807, 6676, 6548, 6420, 6296, 6172, 6050, 5928, 5806, 5684, 5564, 5444, 5328, 5212, 5100,
        4988, 4879, 4771, 4667, 4563, 4462, 4362, 4265, 4169, 4073, 3978, 3886, 3795, 3707, 3619, 3535, 3451, 3369, 3288, 3210, 3133, 3059, 2985, 2913,
        2841, 2769, 2697, 2627, 2557, 2490, 2424, 2360, 2297, 2237, 2177, 2119, 2062, 2007, 1953, 1901, 1849, 1798, 1748, 1700, 1652, 1607, 1562, 1519,
        1476, 1435, 1394, 1355, 1317, 1281, 1245, 1210, 1175, 1140, 1105, 1071, 1037, 1005, 973, 943, 913, 885, 857, 830, 804, 779, 754, 731,
        708, 685, 663, 642, 621, 601, 581, 563, 545, 528, 511, 495, 479, 463, 448, 433, 419, 405, 391, 377, 364, 351, 338, 326,
        314, 302, 291, 280, 270, 260, 251, 242, 234, 226, 218, 210, 202, 195, 188, 181, 174, 168, 162, 156, 150, 144, 139, 134,
        129, 124, 119, 114, 109, 104, 100, 96, 92, 88, 84, 80, 77, 74, 71, 68, 65, 62, 59, 56, 54, 52, 50, 48,
        46, 44, 42, 40, 38, 36, 34, 33, 32, 31, 30, 29, 28, 27, 26, 25, 24, 23, 22, 21, 20, 19, 18, 17,
        16, 15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0,
    ],
    [
        16384, 16203, 16022, 15842, 15662, 15482, 15302, 15122, 14942, 14763, 14584, 14406, 14228, 14051, 13874, 13698, 13522, 13347, 13172, 12998, 12824, 12652, 12480, 12310,
        12140, 11971, 11803, 11637, 11471, 11307, 11143, 10980, 10817, 10654, 10491, 10330, 10169, 10011, 9853, 9697, 9542, 9389, 9236, 9086, 8936, 8789, 8642, 8498,
        8355, 8212, 8070, 7931, 7792, 7656, 7520, 7388, 7256, 7126, 6996, 6870, 6744, 6621, 6498, 6377, 6256, 6135, 6014, 5895, 5776, 5660, 5545, 5433,
        5321, 5212, 5104, 4999, 4895, 4793, 4692, 4594, 4496, 4400, 4304, 4211, 4118, 4028, 3939, 3853, 3767, 3684, 3601, 3521, 3441, 3364, 3287, 3212,
        3137, 3062, 2987, 2915, 2843, 2773, 2704, 2638, 2572, 2508, 2445, 2384, 2324, 2266, 2208, 2153, 2098, 2044, 1990, 1939, 1888, 1839, 1791, 1745,
        1699, 1655, 1611, 1569, 1527, 1487, 1448, 1409, 1370, 1331, 1292, 1255, 1218, 1183, 1148, 1115, 1082, 1051, 1020, 990, 960, 932, 904, 878,
        852, 826, 801, 777, 753, 731, 709, 687, 666, 645, 625, 605, 586, 567, 550, 533, 516, 499, 482, 465, 449, 433, 418, 403,
        389, 375, 362, 349, 337, 325, 314, 303, 293, 283, 273, 263, 254, 245, 236, 227, 219, 211, 204, 197, 190, 183, 177, 171,
        165, 159, 153, 147, 141, 135, 130, 125, 120, 115, 110, 105, 101, 97, 93, 89, 85, 81, 77, 74, 71, 68, 65, 62,
        59, 56, 53, 51, 49, 47, 45, 43, 41, 39, 37, 35, 33, 31, 29, 27, 25, 23, 22, 21, 20, 19, 18, 17,
        16, 15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0,
    ],
    [
        16384, 16210, 16036, 15863, 15690, 15517, 15344, 15172, 15000, 14828, 14656, 14485, 14314, 14145, 13976, 13808, 13640, 13472, 13304, 13137, 12970, 12804, 12639, 12475,
        12312, 12149, 11987, 11827, 11667, 11508, 11349, 11192, 11035, 10878, 10721, 10565, 10410, 10257, 10104, 9953, 9802, 9654, 9506, 9359, 9213, 9070, 8927, 8787,
        8647, 8508, 8369, 8233, 8097, 7964, 7831, 7700, 7570, 7442, 7315, 7190, 7065, 6943, 6821, 6701, 6581, 6461, 6341, 6223, 6105, 5990, 5876, 5764,
        5653, 5545, 5437, 5331, 5226, 5124, 5022, 4924, 4826, 4729, 4632, 4538, 4444, 4353, 4262, 4174, 4087, 4002, 3917, 3835, 3753, 3674, 3595, 3518,
        3441, 3364, 3287, 3212, 3138, 3066, 2995, 2926, 2858, 2792, 2726, 2662, 2599, 2538, 2478, 2420, 2362, 2305, 2249, 2195, 2141, 2089, 2037, 1988,
        1939, 1891, 1844, 1799, 1754, 1711, 1668, 1626, 1584, 1542, 1500, 1459, 1418, 1380, 1342, 1305, 1269, 1234, 1199, 1166, 1133, 1102, 1071, 1041,
        1012, 983, 954, 926, 899, 872, 847, 822, 798, 774, 751, 728, 707, 686, 666, 646, 627, 608, 589, 570, 552, 534, 517, 500,
        484, 468, 453, 438, 424, 410, 397, 384, 372, 360, 348, 336, 325, 314, 303, 293, 283, 273, 264, 255, 246, 237, 229, 221,
        213, 205, 197, 189, 181, 174, 167, 160, 154, 148, 142, 136, 131, 126, 121, 116, 111, 106, 101, 97, 93, 89, 85, 81,
        77, 73, 70, 67, 64, 61, 58, 55, 52, 49, 46, 43, 40, 37, 35, 33, 31, 29, 27, 25, 23, 21, 19, 17,
        16, 15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0,
    ],
    [
        16384, 16218, 16052, 15886, 15720, 15554, 15389, 15224, 15059, 14895, 14731, 14567, 14403, 14240, 14077, 13915, 13753, 13591, 13429, 13269, 13109, 12950, 12791, 12633,
        12476, 12320, 12164, 12009, 11854, 11701, 11548, 11396, 11244, 11092, 10940, 10790, 10640, 10492, 10344, 10198, 10052, 9908, 9764, 9622, 9481, 9342, 9203, 9066,
        8929, 8793, 8657, 8524, 8391, 8261, 8131, 8003, 7875, 7749, 7624, 7502, 7380, 7260, 7140, 7022, 6904, 6786, 6668, 6551, 6435, 6322, 6209, 6099,
        5989, 5881, 5773, 5668, 5563, 5461, 5359, 5260, 5161, 5063, 4965, 4871, 4777, 4686, 4595, 4506, 4417, 4331, 4245, 4162, 4079, 3999, 3919, 3841,
        3763, 3685, 3607, 3530, 3454, 3380, 3307, 3236, 3166, 3097, 3029, 2963, 2897, 2834, 2771, 2710, 2650, 2591, 2532, 2475, 2418, 2363, 2309, 2257,
        2205, 2155, 2105, 2057, 2009, 1963, 1918, 1873, 1828, 1783, 1738, 1694, 1650, 1607, 1565, 1524, 1484, 1445, 1407, 1369, 1333, 1297, 1263, 1229,
        1197, 1165, 1134, 1103, 1073, 1043, 1015, 987, 960, 933, 907, 882, 858, 834, 811, 788, 766, 744, 722, 700, 679, 658, 638, 618,
        599, 581, 563, 545, 528, 511, 495, 480, 465, 451, 437, 423, 410, 397, 384, 372, 360, 348, 337, 326, 315, 305, 295, 285,
        275, 265, 255, 245, 236, 227, 219, 211, 203, 195, 188, 181, 174, 167, 161, 155, 149, 143, 137, 131, 126, 121, 116, 111,
        106, 101, 97, 93, 89, 85, 81, 77, 73, 69, 65, 61, 58, 55, 52, 49, 46, 43, 40, 37, 34, 32, 30, 28,
        26, 24, 22, 20, 18, 16, 14, 12, 10, 8, 6, 5, 4, 3, 2, 1, 0,
    ],
];

fn cf_table(sx: usize) -> &'static [u16] {
    match sx { 0..=2 => &CF_TABLES_1[sx], 3..=10 => &CF_TABLES_2[sx - 3], _ => &CF_TABLES_3[sx - 11] }
}

// ---------------------------------------------------------------- the configuration

#[derive(Clone)]
struct Cfg {
    rate: u32,
    samples: u32, // 0xFFFFFFFF: unknown
    ch: usize,
    res: u32,
    floating: bool,
    flen: usize,
    ra: u32,
    ra_flag: u32,
    adapt: bool,
    coef_table: usize,
    ltp: bool,
    max_order: usize,
    bs: u32,
    bgmc: bool,
    sb_part: bool,
    js: bool,
    mcc: bool,
    chan_pos: Option<Vec<usize>>,
    /// RA unit sizes from the header (ra_flag 2, raw files)
    ra_sizes: Vec<u32>,
    /// bytes the configuration takes (in a raw file the frames start here)
    len: usize,
}
impl Cfg {
    fn known(&self) -> bool { self.samples != u32::MAX }
    fn frames(&self) -> u64 { (self.samples as u64 + self.flen as u64 - 1) / self.flen as u64 }
    fn raus(&self) -> u64 { if self.ra == 0 { 0 } else { (self.frames() + self.ra as u64 - 1) / self.ra as u64 } }
    fn bits(&self) -> u32 { if self.floating { 32 } else { (self.res + 1) * 8 } }
}

enum CfgErr { Need(usize), Bad(String) }

/// Parses an ALSSpecificConfig starting at its 'ALS\0'. `full`: also the header/trailer, CRC, RA unit sizes and
/// aux data (raw files, to know where the frames start).
fn parse_cfg(b: &[u8], full: bool) -> Result<Cfg, CfgErr> {
    let need = |bits: usize| CfgErr::Need((bits + 7) / 8 + 16);
    let mut br = Bits::new(b);
    if b.len() < 22 { return Err(need(22 * 8)); }
    if br.get(32) != 0x414C_5300 { return Err(CfgErr::Bad("not an ALS stream".into())); }
    let rate = br.get(32);
    let samples = br.get(32);
    let ch = br.get(16) as usize + 1;
    br.skip(3); // file type
    let res = br.get(3);
    let floating = br.bit() != 0;
    br.skip(1); // msb_first
    let flen = br.get(16) as usize + 1;
    let ra = br.get(8);
    let ra_flag = br.get(2);
    let adapt = br.bit() != 0;
    let coef_table = br.get(2) as usize;
    let ltp = br.bit() != 0;
    let max_order = br.get(10) as usize;
    let bs = br.get(2);
    let bgmc = br.bit() != 0;
    let sb_part = br.bit() != 0;
    let js = br.bit() != 0;
    let mcc = br.bit() != 0;
    let chan_config = br.bit() != 0;
    let chan_sort = br.bit() != 0;
    let crc = br.bit() != 0;
    let rlslms = br.bit() != 0;
    br.skip(5);
    let aux = br.bit() != 0;
    if rate == 0 { return Err(CfgErr::Bad("bad sample rate".into())); }
    if res > 3 { return Err(CfgErr::Bad("bad resolution".into())); }
    if rlslms { return Err(CfgErr::Bad("ALS with RLS-LMS prediction is not supported".into())); }
    if (ch as u64) * (flen as u64 + max_order as u64) > 64 << 20 { return Err(CfgErr::Bad("ALS stream too large".into())); }
    if mcc && ch > 1024 { return Err(CfgErr::Bad("too many channels for multi-channel coding".into())); }
    if chan_config { br.skip(16); }
    let mut chan_pos = None;
    if chan_sort && ch > 1 {
        let pb = ceil_log2(ch as u64);
        if br.left() < (ch as i64) * pb as i64 + 7 { return Err(need(br.pos + ch * pb as usize + 7)); }
        let mut pos = vec![usize::MAX; ch];
        let mut ok = true;
        for i in 0..ch {
            let idx = br.get(pb) as usize;
            if idx >= ch || pos[idx] != usize::MAX { ok = false; continue; }
            pos[idx] = i;
        }
        br.align();
        if ok { chan_pos = Some(pos); }
    }
    let mut cfg = Cfg {
        rate, samples, ch, res, floating, flen, ra, ra_flag, adapt, coef_table, ltp, max_order, bs, bgmc, sb_part, js, mcc,
        chan_pos, ra_sizes: Vec::new(), len: br.pos / 8,
    };
    if !full { return Ok(cfg); }
    if br.left() < 64 { return Err(need(br.pos + 64)); }
    let hs = br.get(32);
    let ts = br.get(32);
    let ht = (if hs == u32::MAX { 0 } else { hs as u64 }) + (if ts == u32::MAX { 0 } else { ts as u64 });
    let mut at = (br.pos / 8) as u64 + ht;
    if crc { at += 4; }
    if ra_flag == 2 && ra > 0 {
        if !cfg.known() { return Err(CfgErr::Bad("ALS: RA unit sizes with an unknown length".into())); }
        let n = cfg.raus();
        if n > 1 << 26 { return Err(CfgErr::Bad("bad ALS header".into())); }
        let end = at + n * 4;
        if (b.len() as u64) < end { return Err(CfgErr::Need(end as usize + 16)); }
        cfg.ra_sizes = (0..n as usize).map(|i| u32::from_be_bytes(b[at as usize + 4 * i..at as usize + 4 * i + 4].try_into().unwrap())).collect();
        at = end;
    }
    if aux {
        if (b.len() as u64) < at + 4 { return Err(CfgErr::Need(at as usize + 4 + 16)); }
        let n = u32::from_be_bytes(b[at as usize..at as usize + 4].try_into().unwrap());
        at += 4 + if n == u32::MAX { 0 } else { n as u64 };
    }
    if at > usize::MAX as u64 / 2 { return Err(CfgErr::Bad("bad ALS header".into())); }
    cfg.len = at as usize;
    Ok(cfg)
}

// ---------------------------------------------------------------- MLZ (floating-point mantissas)

const MLZ_FLUSH: i32 = 256;
const MLZ_FREEZE: i32 = 257;
const MLZ_FIRST: i32 = 258;
const MLZ_MAX: i32 = 32767;
const MLZ_DIC_MAX: i32 = 32768;
const MLZ_TABLE: usize = 35023;

#[derive(Clone, Copy)]
struct Ent { string: i32, parent: i32, ch: i32, mlen: i32 }
struct Mlz { dict: Vec<Ent>, code_bits: u32, dic_max: i32, bump: i32, next: i32, freeze: bool }
impl Mlz {
    fn new() -> Self {
        let mut m = Mlz { dict: vec![Ent { string: -1, parent: -1, ch: 0, mlen: 0 }; MLZ_TABLE], code_bits: 9, dic_max: 512, bump: 511, next: MLZ_FIRST, freeze: false };
        m.flush();
        m
    }
    fn flush(&mut self) {
        for e in self.dict.iter_mut() { e.string = -1; e.parent = -1; e.mlen = 0; }
        self.dic_max = 512;
        self.code_bits = 9;
        self.bump = self.dic_max - 1;
        self.next = MLZ_FIRST;
        self.freeze = false;
    }
    fn set(&mut self, code: i32, parent: i32, ch: i32) -> bool {
        if code < 0 || code as usize >= MLZ_TABLE { return false; }
        let mlen = if parent < MLZ_FIRST { 2 } else if (parent as usize) < MLZ_TABLE { self.dict[parent as usize].mlen + 1 } else { return false };
        self.dict[code as usize] = Ent { string: code, parent, ch, mlen };
        true
    }
    /// Writes the string for `code` at the start of `buf`; returns (chars written, its first char).
    fn string(&self, buf: &mut [u8], code: i32, first: &mut i32) -> usize {
        let mut count = 0usize;
        let mut cur = code;
        *first = -1;
        while count < buf.len() {
            if cur == -1 { return count; }
            if cur < 0 { return count; }
            if cur < MLZ_FIRST { *first = cur; buf[0] = cur as u8; return count + 1; }
            let Some(e) = self.dict.get(cur as usize) else { return count };
            let off = (e.mlen - 1) as i64;
            if off < 0 || off as usize >= buf.len() { return count; }
            buf[off as usize] = e.ch as u8;
            count += 1;
            cur = e.parent;
            if cur < 0 || cur > MLZ_DIC_MAX - 1 { return count; }
            if cur > MLZ_FIRST {
                let p = self.dict[cur as usize];
                if p.parent < 0 || p.parent > MLZ_DIC_MAX - 1 || p.mlen - 1 > MLZ_DIC_MAX - 1 { return count; }
            }
        }
        count
    }
    fn decompress(&mut self, br: &mut Bits, size: usize, buf: &mut [u8]) -> usize {
        let mut out = 0usize;
        let mut ch = -1i32;
        let mut last = -1i32;
        let lim = size.min(buf.len());
        let buf = &mut buf[..lim];
        let size = buf.len();
        while out < size {
            if br.left() < 0 || self.code_bits > 16 { return out; }
            let mut code = 0i32;
            for i in 0..self.code_bits { code |= (br.bit() as i32) << i; }
            match code {
                MLZ_FLUSH | MLZ_MAX => { self.flush(); ch = -1; last = -1; }
                MLZ_FREEZE => self.freeze = true,
                _ => {
                    if code > self.dic_max { return out; }
                    if code == self.bump {
                        self.code_bits += 1;
                        self.dic_max *= 2;
                        self.bump = self.dic_max - 1;
                    } else {
                        if code >= self.next {
                            if code > self.next || last == -1 { return out; }
                            let n = self.string(&mut buf[out..], last, &mut ch);
                            out += n;
                            let n = self.string(&mut buf[out..], ch, &mut ch);
                            out += n;
                            if !self.set(self.next, last, ch) { return out; }
                            if self.next as usize >= MLZ_TABLE - 1 { return out; }
                            self.next += 1;
                        } else {
                            let n = self.string(&mut buf[out..], code, &mut ch);
                            out += n;
                            if out <= size && !self.freeze {
                                if last != -1 {
                                    if !self.set(self.next, last, ch) { return out; }
                                    if self.next as usize >= MLZ_TABLE - 1 { return out; }
                                    self.next += 1;
                                }
                            } else {
                                break;
                            }
                        }
                        last = code;
                    }
                }
            }
        }
        out
    }
}

/// IEEE-754 single precision as sign / 23-bit mantissa / unbiased exponent (FFmpeg's SoftFloat_IEEE754).
#[derive(Clone, Copy)]
struct Sf { sign: u32, mant: u64, exp: i32 }
fn sf_bits(n: u32) -> Sf { Sf { sign: n >> 31, mant: (n & 0x7F_FFFF) as u64, exp: ((n & 0x7F80_0000) >> 23) as u8 as i8 as i32 } }
/// The product of the common multiplier and a sample, rounded the way the reference decoder does.
fn sf_mul(a: Sf, b: Sf) -> Sf {
    let sign = a.sign ^ b.sign;
    let mut mt = a.mant.wrapping_mul(b.mant);
    if mt == 0 { return Sf { sign: 0, mant: 0, exp: -126 }; }
    let mut bit_count: i32 = 48;
    let mut mask: u64 = 1 << 47;
    while mt & mask == 0 && mask != 0 { bit_count -= 1; mask >>= 1; }
    let cut = bit_count - 24;
    if cut > 0 {
        let last2 = ((mt as u32) >> (cut - 1)) & 3;
        if last2 == 3 || (last2 == 1 && (mt as u32) & ((1u32 << (cut - 1)) - 1) != 0) { mt = mt.wrapping_add(1u64 << cut); }
    }
    let mut m = if cut >= 0 { (mt >> cut) as u32 } else { (mt << -cut) as u32 };
    if m & 0x0100_0000 != 0 { bit_count += 1; m >>= 1; }
    let mut r: u32 = if sign == 0 { 0x8000_0000 } else { 0 };
    r |= (((a.exp + b.exp + bit_count - 47).clamp(-126, 127) as u32) << 23) & 0x7F80_0000;
    r |= m;
    sf_bits(r)
}

struct Float {
    mlz: Mlz,
    last_acf: Vec<u32>,
    shift: Vec<u32>,
    last_shift: Vec<u32>,
    mant: Vec<u32>, // ch × flen, kept across frames like the reference
    larray: Vec<u8>,
    nbits: Vec<u32>,
}

// ---------------------------------------------------------------- the decoder

#[derive(Clone, Copy, Default)]
struct ChanData { stop: bool, master: usize, tdf: bool, sign: bool, idx: i64, w: [i64; 6] }

#[derive(Debug)]
enum Fr {
    /// a frame decoded, this many bytes used
    Ok(usize),
    /// a damaged frame: output written, the rest of the unit should be skipped
    Bad,
    /// nothing decoded
    Fail,
    /// the window ended before the frame did (only when the window isn't the whole unit)
    More,
}

struct Dec {
    cfg: Cfg,
    bits: u32,
    s_max: u32,
    lag_len: u32,
    cs: usize, // per channel: max_order history + frame_length
    raw: Vec<i32>,
    const_block: Vec<bool>,
    js_blocks: Vec<bool>,
    shift_lsbs: Vec<u32>,
    opt_order: Vec<usize>,
    store_prev: Vec<bool>,
    use_ltp: Vec<bool>,
    ltp_lag: Vec<usize>,
    ltp_gain: Vec<[i64; 5]>,
    quant: Vec<i32>, // ch × max_order
    lpc: Vec<i32>,   // ch × max_order
    rev: Vec<i32>,
    prev_raw: Vec<i32>,
    chan_data: Vec<ChanData>, // ch × ch (multi-channel coding)
    reverted: Vec<bool>,
    lut: Vec<u8>, // 6 deltas × 16 tables × 64
    float: Option<Float>,
    frame_id: u64,
    cur_len: usize,
    num_blocks: usize,
    js_switch: bool,
    decoded: Vec<bool>,
    div: [usize; 32],
}

type R = Result<(), ()>;

impl Dec {
    fn new(cfg: Cfg) -> Dec {
        let ch = cfg.ch;
        let mo = cfg.max_order;
        let cs = cfg.flen + mo;
        let mut lut = Vec::new();
        if cfg.bgmc {
            lut = vec![0u8; 6 * 16 * 64];
            for delta in 0..6usize {
                for sx in 0..16 {
                    let cf = cf_table(sx);
                    for i in 0..64usize {
                        let target = ((i + 1) << 8) as u32;
                        let mut sym = 1usize << delta;
                        while sym < cf.len() - 1 && cf[sym] as u32 > target { sym += 1 << delta; }
                        lut[(delta * 16 + sx) * 64 + i] = (sym >> delta) as u8;
                    }
                }
            }
        }
        let float = cfg.floating.then(|| Float {
            mlz: Mlz::new(),
            last_acf: vec![0; ch],
            shift: vec![0; ch],
            last_shift: vec![0; ch],
            mant: vec![0; ch * cfg.flen],
            larray: vec![0; cfg.flen * 4],
            nbits: vec![0; cfg.flen],
        });
        Dec {
            bits: cfg.bits(),
            s_max: if cfg.res > 1 { 31 } else { 15 },
            lag_len: 8 + (cfg.rate >= 96000) as u32 + (cfg.rate >= 192000) as u32,
            cs,
            raw: vec![0; ch * cs],
            const_block: vec![false; ch],
            js_blocks: vec![false; ch],
            shift_lsbs: vec![0; ch],
            opt_order: vec![0; ch],
            store_prev: vec![false; ch],
            use_ltp: vec![false; ch],
            ltp_lag: vec![0; ch],
            ltp_gain: vec![[0; 5]; ch],
            quant: vec![0; ch * mo],
            lpc: vec![0; ch * mo],
            rev: vec![0; mo],
            prev_raw: vec![0; mo],
            chan_data: if cfg.mcc { vec![ChanData::default(); ch * ch] } else { Vec::new() },
            reverted: vec![false; ch],
            lut,
            float,
            frame_id: 0,
            cur_len: cfg.flen,
            num_blocks: 0,
            js_switch: false,
            decoded: vec![false; ch],
            div: [0; 32],
            cfg,
        }
    }

    /// Where channel c's samples of the current frame start in `raw`.
    #[inline]
    fn base(&self, c: usize) -> usize { c * self.cs + self.cfg.max_order }

    /// Bytes a frame is expected to fit in (the first window tried).
    fn bound(&self) -> usize {
        let per = if self.cfg.floating { 12 } else { self.bits as usize / 8 + 2 };
        self.cur_len_for(self.frame_id) * self.cfg.ch * per + 4096
    }
    fn cur_len_for(&self, id: u64) -> usize {
        if self.cfg.known() {
            (self.cfg.samples as u64).saturating_sub(id * self.cfg.flen as u64).min(self.cfg.flen as u64) as usize
        } else { self.cfg.flen }
    }

    /// Decodes one frame from `data` (`whole`: data runs to the end of its unit). The frame's samples are then in
    /// `raw` (cur_len per channel).
    fn frame(&mut self, data: &[u8], whole: bool) -> Fr {
        let ra = self.cfg.ra > 0 && self.frame_id % self.cfg.ra as u64 == 0;
        self.cur_len = self.cur_len_for(self.frame_id);
        let (nb, jsw) = (self.num_blocks, self.js_switch);
        for d in self.decoded.iter_mut() { *d = false; }
        let mut br = Bits::new(data);
        let mut ok = self.frame_data(&mut br, ra).is_ok();
        if ok && br.left() < 0 { ok = false; }
        if !ok && !whole {
            // the window ended early: nothing kept, the caller retries with more
            self.num_blocks = nb;
            self.js_switch = jsw;
            return Fr::More;
        }
        let any = self.decoded.iter().any(|&d| d);
        // the history for the next frame: the last max_order samples of each channel decoded (integers, before a
        // floating-point frame turns them into IEEE bit patterns)
        let (mo, flen) = (self.cfg.max_order, self.cfg.flen);
        if mo > 0 {
            for c in 0..self.cfg.ch {
                if self.decoded[c] {
                    let s = c * self.cs;
                    self.raw.copy_within(s + flen..s + flen + mo, s);
                }
            }
        }
        if !any { return Fr::Fail; }
        if ok && self.cfg.floating {
            ok = self.float_data(&mut br, ra).is_ok();
            if ok && br.left() < 0 { ok = false; }
        }
        self.frame_id += 1;
        if ok { Fr::Ok((br.pos + 7) / 8) } else { Fr::Bad }
    }

    /// The frame's samples, interleaved, as f32 (appended to out).
    fn output(&self, out: &mut Vec<f32>, from: usize) {
        let ch = self.cfg.ch;
        let n = self.cur_len;
        out.reserve((n - from.min(n)) * ch);
        let map: Vec<usize> = match &self.cfg.chan_pos { Some(p) => p.clone(), None => (0..ch).collect() };
        let bases: Vec<usize> = map.iter().map(|&c| self.base(c)).collect();
        if self.cfg.floating {
            for i in from..n { for &b in &bases { out.push(f32::from_bits(self.raw[b + i] as u32)); } }
        } else {
            let scale = 1.0 / (1u64 << (self.bits - 1)) as f32;
            for i in from..n { for &b in &bases { out.push(self.raw[b + i] as f32 * scale); } }
        }
    }

    fn block_sizes(&mut self, br: &mut Bits, bs_info: &mut u32) {
        if self.cfg.bs > 0 {
            let l = 1u32 << (self.cfg.bs + 2);
            *bs_info = br.get(l) << (32 - l);
        }
        self.num_blocks = 0;
        fn parse(bs: u32, n: u32, div: usize, out: &mut [usize; 32], nb: &mut usize) {
            if n < 31 && ((bs << n) & 0x4000_0000) != 0 {
                let n = n * 2;
                parse(bs, n + 1, div + 1, out, nb);
                parse(bs, n + 2, div + 1, out, nb);
            } else if *nb < 32 {
                out[*nb] = div;
                *nb += 1;
            }
        }
        let mut nb = 0usize;
        let mut div = [0usize; 32];
        parse(*bs_info, 0, 0, &mut div, &mut nb);
        for b in 0..nb { div[b] = self.cfg.flen >> div[b]; }
        if self.cur_len != self.cfg.flen {
            let mut rem = self.cur_len;
            for b in 0..nb {
                if rem <= div[b] { div[b] = rem; nb = b + 1; break; }
                rem -= div[b];
            }
        }
        self.div = div;
        self.num_blocks = nb;
    }

    fn frame_data(&mut self, br: &mut Bits, ra: bool) -> R {
        let ch = self.cfg.ch;
        if self.cfg.ra_flag == 1 && ra { br.skip(32); }
        if self.cfg.mcc && self.cfg.js {
            self.js_switch = br.bit() != 0;
            br.align();
        }
        let mut bs_info = 0u32;
        if !self.cfg.mcc || self.js_switch {
            if br.left() < 7 * ch as i64 * self.num_blocks as i64 { return Err(()); }
            let mut c = 0;
            while c < ch {
                self.block_sizes(br, &mut bs_info);
                let independent = !self.cfg.js || c & 1 == 1 || c == ch - 1 || (self.cfg.bs > 0 && bs_info >> 31 != 0);
                if independent {
                    self.blocks_ind(br, ra, c)?;
                    self.decoded[c] = true;
                    c += 1;
                } else {
                    self.blocks_pair(br, ra, c)?;
                    self.decoded[c] = true;
                    self.decoded[c + 1] = true;
                    c += 2;
                }
            }
        } else {
            self.block_sizes(br, &mut bs_info);
            let mut off = 0usize;
            let mut rab = ra;
            for b in 0..self.num_blocks {
                let len = self.div[b];
                if len == 0 { continue; }
                for c in 0..ch {
                    self.read_block(br, c, off, len, rab, false)?;
                    self.channel_data(br, c)?;
                }
                for c in 0..ch { self.revert(c, off, len)?; }
                for c in 0..ch {
                    self.decode_block(c, off, len, rab, None);
                    self.decoded[c] = true;
                }
                for r in self.reverted.iter_mut() { *r = false; }
                off += len;
                rab = false;
            }
            if self.num_blocks == 0 { return Err(()); }
        }
        Ok(())
    }

    fn zero_rest(&mut self, c: usize, off: usize, from_block: usize) {
        let n: usize = self.div[from_block..self.num_blocks].iter().sum();
        let s = self.base(c) + off;
        let e = (s + n).min(self.base(c) + self.cfg.flen);
        if s < e { for v in &mut self.raw[s..e] { *v = 0; } }
    }

    fn blocks_ind(&mut self, br: &mut Bits, ra: bool, c: usize) -> R {
        let mut off = 0;
        for b in 0..self.num_blocks {
            let len = self.div[b];
            if self.read_block(br, c, off, len, ra && b == 0, false).is_err() {
                self.zero_rest(c, off, b);
                return Err(());
            }
            self.decode_block(c, off, len, ra && b == 0, None);
            off += len;
        }
        Ok(())
    }

    fn blocks_pair(&mut self, br: &mut Bits, ra: bool, c: usize) -> R {
        let mut off = 0;
        for b in 0..self.num_blocks {
            let len = self.div[b];
            let rab = ra && b == 0;
            let r = (|| -> R {
                self.read_block(br, c, off, len, rab, true)?;
                self.decode_block(c, off, len, rab, Some(c + 1));
                self.read_block(br, c + 1, off, len, rab, true)?;
                self.decode_block(c + 1, off, len, rab, Some(c));
                Ok(())
            })();
            if r.is_err() {
                self.zero_rest(c, off, b);
                self.zero_rest(c + 1, off, b);
                return Err(());
            }
            let (a, z) = (self.base(c) + off, self.base(c + 1) + off);
            if self.js_blocks[c] {
                for s in 0..len { self.raw[a + s] = self.raw[z + s].wrapping_sub(self.raw[a + s]); }
            } else if self.js_blocks[c + 1] {
                for s in 0..len { self.raw[z + s] = self.raw[z + s].wrapping_add(self.raw[a + s]); }
            }
            off += len;
        }
        Ok(())
    }

    fn read_block(&mut self, br: &mut Bits, c: usize, off: usize, len: usize, ra: bool, has_other: bool) -> R {
        self.shift_lsbs[c] = 0;
        if br.left() < 7 { return Err(()); }
        let r = if br.bit() != 0 { self.read_var(br, c, off, len, ra, has_other) } else { self.read_const(br, c, off, len) };
        if !self.cfg.mcc || self.js_switch { br.align(); }
        r
    }

    fn read_const(&mut self, br: &mut Bits, c: usize, off: usize, len: usize) -> R {
        if len == 0 { return Err(()); }
        let a = self.base(c) + off;
        self.raw[a] = 0;
        let is_const = br.bit() != 0;
        self.js_blocks[c] = br.bit() != 0;
        br.skip(5);
        if is_const { self.raw[a] = br.sget(if self.cfg.floating { 24 } else { self.bits }); }
        self.const_block[c] = true;
        Ok(())
    }

    fn read_var(&mut self, br: &mut Bits, c: usize, off: usize, len: usize, ra: bool, has_other: bool) -> R {
        let mo = self.cfg.max_order;
        let a = self.base(c) + off;
        self.const_block[c] = false;
        let js = br.bit() != 0;
        self.js_blocks[c] = js;
        let log2_sub = if !self.cfg.bgmc && !self.cfg.sb_part { 0 } else if self.cfg.bgmc && self.cfg.sb_part { br.get(2) } else { 2 * br.bit() };
        let sub = 1usize << log2_sub;
        if len & (sub - 1) != 0 || len == 0 { return Err(()); }
        let sb_len = len >> log2_sub;
        let mut s = [0u32; 8];
        let mut sx = [0u32; 8];
        let hi = (self.cfg.res > 1) as u32;
        if self.cfg.bgmc {
            s[0] = br.get(8 + hi);
            for k in 1..sub { s[k] = s[k - 1].wrapping_add(br.rice(2) as u32); }
            for k in 0..sub { sx[k] = s[k] & 15; s[k] >>= 4; }
        } else {
            s[0] = br.get(4 + hi);
            for k in 1..sub { s[k] = s[k - 1].wrapping_add(br.rice(0) as u32); }
        }
        for k in 1..sub { if s[k] > 32 { return Err(()); } }
        if br.bit() != 0 { self.shift_lsbs[c] = br.get(4) + 1; }
        self.store_prev[c] = (js && has_other) || self.shift_lsbs[c] != 0;

        let opt = if self.cfg.adapt && mo > 0 {
            let l = ceil_log2(((len >> 3) as i64 - 1).clamp(2, mo as i64 + 1) as u64);
            let o = br.get(l) as usize;
            if o > mo { return Err(()); }
            o
        } else { mo };
        self.opt_order[c] = opt;
        if opt > 0 {
            let q = &mut self.quant[c * mo..c * mo + mo];
            let add_base: i32;
            if self.cfg.coef_table == 3 {
                add_base = 0x7F;
                q[0] = parcor_scaled(br.get(7) as i32);
                if opt > 1 { q[1] = -parcor_scaled(br.get(7) as i32); }
                for k in 2..opt { q[k] = br.get(7) as i32; }
            } else {
                add_base = 1;
                let t = &PARCOR_RICE[self.cfg.coef_table];
                let kmax = opt.min(20);
                for k in 0..kmax {
                    let v = br.rice(t[k].1).wrapping_add(t[k].0);
                    if !(-64..=63).contains(&v) { return Err(()); }
                    q[k] = v;
                }
                let kmax2 = opt.min(127);
                for k in kmax..kmax2 { q[k] = br.rice(2).wrapping_add((k & 1) as i32); }
                for k in kmax2.max(kmax)..opt { q[k] = br.rice(1); }
                q[0] = parcor_scaled(q[0] + 64);
                if opt > 1 { q[1] = -parcor_scaled(q[1] + 64); }
            }
            for k in 2..opt { q[k] = (q[k] as u32).wrapping_mul(1 << 14).wrapping_add((add_base as u32) << 13) as i32; }
        }

        if self.cfg.ltp {
            let u = br.bit() != 0;
            self.use_ltp[c] = u;
            if u {
                let g = &mut self.ltp_gain[c];
                g[0] = br.rice(1) as i64 * 8;
                g[1] = br.rice(2) as i64 * 8;
                let r = br.unary(4) as usize;
                let cc = br.get(2) as usize;
                if r >= 4 { return Err(()); }
                g[2] = LTP_GAIN[r][cc] as i64;
                g[3] = br.rice(2) as i64 * 8;
                g[4] = br.rice(1) as i64 * 8;
                self.ltp_lag[c] = br.get(self.lag_len) as usize + 4.max(opt + 1);
            }
        }
        // the gains are i32 in the reference (rice × 8, wrapping)
        if self.use_ltp[c] { for v in self.ltp_gain[c].iter_mut() { *v = *v as i32 as i64; } }

        let mut start = 0usize;
        if ra {
            start = opt.min(3);
            if sb_len <= start { return Err(()); }
            if opt > 0 { self.raw[a] = br.rice(self.bits - 4); }
            if opt > 1 { self.raw[a + 1] = br.rice((s[0] + 3).min(self.s_max)); }
            if opt > 2 { self.raw[a + 2] = br.rice((s[0] + 1).min(self.s_max)); }
        }

        if self.cfg.bgmc {
            let mut delta = [0u32; 8];
            let mut kk = [0u32; 8];
            let b = ((ceil_log2(len as u64) as i32 - 3) >> 1).clamp(0, 5) as u32;
            if br.left() < 18 { return Err(()); }
            let mut st = [(1u32 << 18) - 1, 0u32, br.get(18)];
            let mut cur = a + start;
            for sb in 0..sub {
                let n = sb_len - if sb == 0 { start } else { 0 };
                kk[sb] = if s[sb] > b { s[sb] - b } else { 0 };
                delta[sb] = 5 - s[sb] + kk[sb];
                if kk[sb] >= 32 || delta[sb] > 5 { return Err(()); }
                let lut = &self.lut[(delta[sb] as usize * 16 + sx[sb] as usize) * 64..][..64];
                bgmc_decode(br, &mut self.raw[cur..cur + n], delta[sb], cf_table(sx[sb] as usize), lut, &mut st)?;
                cur += n;
            }
            br.pos = br.pos.saturating_sub(16);
            let mut cur = a + start;
            let mut st0 = start;
            for sb in 0..sub {
                let tail = TAIL_CODE[sx[sb] as usize][delta[sb] as usize];
                let (k, cs) = (kk[sb], s[sb]);
                for _ in st0..sb_len {
                    let mut res = self.raw[cur];
                    if res == tail {
                        let max_msb = ((2 + (sx[sb] > 2) as i32 + (sx[sb] > 10) as i32) << (5 - delta[sb])) as u32;
                        res = br.rice(cs);
                        if res >= 0 { res = res.wrapping_add((max_msb << k) as i32); } else { res = res.wrapping_sub(((max_msb - 1) << k) as i32); }
                    } else {
                        if res > tail { res -= 1; }
                        if res & 1 != 0 { res = res.wrapping_neg(); }
                        res >>= 1;
                        if k > 0 { res = ((res as u32).wrapping_shl(k) | br.get(k)) as i32; }
                    }
                    self.raw[cur] = res;
                    cur += 1;
                }
                st0 = 0;
            }
        } else {
            let mut cur = a + start;
            let mut st0 = start;
            for sb in 0..sub {
                let k = s[sb];
                for v in &mut self.raw[cur..cur + (sb_len - st0)] { *v = br.rice(k); }
                cur += sb_len - st0;
                st0 = 0;
            }
        }
        Ok(())
    }

    fn decode_block(&mut self, c: usize, off: usize, len: usize, ra: bool, other: Option<usize>) {
        let a = self.base(c) + off;
        if self.const_block[c] {
            let v = self.raw[a];
            for x in &mut self.raw[a + 1..a + len] { *x = v; }
        } else {
            self.decode_var(c, off, len, ra, other);
        }
        let sh = self.shift_lsbs[c];
        if sh > 0 { for x in &mut self.raw[a..a + len] { *x = ((*x as u32) << sh) as i32; } }
    }

    fn decode_var(&mut self, c: usize, off: usize, len: usize, ra: bool, other: Option<usize>) {
        let mo = self.cfg.max_order;
        let a = self.base(c) + off;
        let opt = self.opt_order[c];
        if self.use_ltp[c] {
            let lag = self.ltp_lag[c] as isize;
            let g = self.ltp_gain[c];
            let r = &mut self.raw[a..a + len];
            for s in (lag - 2).max(0) as usize..len {
                let center = s as isize - lag;
                let begin = (center - 2).max(0);
                let end = center + 3;
                let mut tab = (5 - (end - begin)) as usize;
                let mut y: i64 = 1 << 6;
                for base in begin..end {
                    y = y.wrapping_add(g[tab].wrapping_mul(r[base as usize] as i64));
                    tab += 1;
                }
                r[s] = r[s].wrapping_add((y >> 7) as i32);
            }
        }
        let q0 = c * mo;
        let mut smp = 0usize;
        if ra {
            while smp < opt.min(len) {
                let mut y: i64 = 1 << 19;
                for sb in 0..smp { y = y.wrapping_add((self.lpc[q0 + sb] as i64).wrapping_mul(self.raw[a + smp - sb - 1] as i64)); }
                self.raw[a + smp] = self.raw[a + smp].wrapping_sub((y >> 20) as i32);
                parcor_to_lpc(smp, &self.quant[q0..q0 + mo], &mut self.lpc[q0..q0 + mo]);
                smp += 1;
            }
        } else {
            for k in 0..opt { parcor_to_lpc(k, &self.quant[q0..q0 + mo], &mut self.lpc[q0..q0 + mo]); }
            if self.store_prev[c] { self.prev_raw.copy_from_slice(&self.raw[a - mo..a]); }
            if let (true, Some(o)) = (self.js_blocks[c], other) {
                let (l, r) = if o > c { (a, self.base(o) + off) } else { (self.base(o) + off, a) };
                for k in 1..=mo { self.raw[a - k] = self.raw[r - k].wrapping_sub(self.raw[l - k]); }
            }
            let sh = self.shift_lsbs[c];
            if sh > 0 { for k in 1..=mo { self.raw[a - k] >>= sh; } }
        }
        for sb in 0..opt { self.rev[sb] = self.lpc[q0 + opt - 1 - sb]; }
        if opt > 0 {
            let rev = &self.rev[..opt];
            let r = &mut self.raw[a - (if ra { 0 } else { opt })..a + len];
            let shift = if ra { 0 } else { opt }; // r[i + shift] is sample i
            predict(r, rev, smp + shift, len + shift);
        }
        if self.store_prev[c] && mo > 0 { self.raw[a - mo..a].copy_from_slice(&self.prev_raw); }
    }

    fn channel_data(&mut self, br: &mut Bits, c: usize) -> R {
        let ch = self.cfg.ch;
        let mb = ceil_log2(ch as u64);
        let mut n = 0;
        let lag_len = self.lag_len;
        let weight = |br: &mut Bits, k: u32, off: i32| MCC_WEIGHT[(br.rice(k).wrapping_add(off)).clamp(0, 31) as usize] as i64;
        while n < ch {
            let cd = &mut self.chan_data[c * ch + n];
            cd.stop = br.bit() != 0;
            if cd.stop { break; }
            cd.master = br.get(mb) as usize;
            if cd.master >= ch { return Err(()); }
            if cd.master != c {
                cd.tdf = br.bit() != 0;
                cd.w[0] = weight(br, 1, 16);
                cd.w[1] = weight(br, 2, 14);
                cd.w[2] = weight(br, 1, 16);
                if cd.tdf {
                    cd.w[3] = weight(br, 1, 16);
                    cd.w[4] = weight(br, 1, 16);
                    cd.w[5] = weight(br, 1, 16);
                    cd.sign = br.bit() != 0;
                    cd.idx = br.get(lag_len - 3) as i64 + 3;
                }
            }
            n += 1;
        }
        if n == ch { return Err(()); }
        br.align();
        Ok(())
    }

    /// Undoes the inter-channel prediction of channel c's residual (its masters first).
    fn revert(&mut self, c0: usize, off: usize, len: usize) -> R {
        if self.reverted[c0] { return Ok(()); }
        let ch = self.cfg.ch;
        self.reverted[c0] = true;
        let mut stack: Vec<(usize, usize)> = vec![(c0, 0)];
        while let Some(&mut (c, ref mut i)) = stack.last_mut() {
            if *i < ch && !self.chan_data[c * ch + *i].stop {
                let m = self.chan_data[c * ch + *i].master;
                *i += 1;
                if !self.reverted[m] { self.reverted[m] = true; stack.push((m, 0)); }
                continue;
            }
            if *i == ch { return Err(()); }
            stack.pop();
            self.apply_mcc(c, off, len)?;
        }
        Ok(())
    }

    fn apply_mcc(&mut self, c: usize, off: usize, len: usize) -> R {
        let ch = self.cfg.ch;
        let total = self.raw.len() as i64;
        let a = self.base(c) + off;
        for dep in 0..ch {
            let cd = self.chan_data[c * ch + dep];
            if cd.stop { break; }
            if cd.master == c { continue; }
            let (mut begin, mut end) = (1i64, len as i64 - 1);
            let m = (self.base(cd.master) + off) as i64;
            let w = cd.w;
            if cd.tdf {
                let mut t = cd.idx;
                if cd.sign { t = -t; begin -= t; } else { if end < t { return Err(()); } end -= t; }
                if m + (begin - 1).min(begin - 1 + t) < 0 || m + (end + 1).max(end + 1 + t) > total { return Err(()); }
                for s in begin..end {
                    let at = |k: i64| self.raw[(m + s + k) as usize] as i64;
                    let y = (1i64 << 6) + w[0] * at(-1) + w[1] * at(0) + w[2] * at(1) + w[3] * at(t - 1) + w[4] * at(t) + w[5] * at(t + 1);
                    let p = a + s as usize;
                    self.raw[p] = self.raw[p].wrapping_add((y >> 7) as i32);
                }
            } else {
                if m + begin - 1 < 0 || m + end + 1 > total { return Err(()); }
                for s in begin..end {
                    let at = |k: i64| self.raw[(m + s + k) as usize] as i64;
                    let y = (1i64 << 6) + w[0] * at(-1) + w[1] * at(0) + w[2] * at(1);
                    let p = a + s as usize;
                    self.raw[p] = self.raw[p].wrapping_add((y >> 7) as i32);
                }
            }
        }
        Ok(())
    }

    /// The floating-point part of a frame: turns the integer samples into IEEE-754 bit patterns.
    fn float_data(&mut self, br: &mut Bits, ra: bool) -> R {
        let ch = self.cfg.ch;
        let n = self.cur_len;
        let flen = self.cfg.flen;
        let mut fl = self.float.take().ok_or(())?;
        let r = (|| -> R {
            br.skip(32);
            let use_acf = br.bit() != 0;
            if ra {
                for v in fl.last_acf.iter_mut() { *v = 0; }
                for v in fl.last_shift.iter_mut() { *v = 0; }
                fl.mlz.flush();
            }
            if (ch * 8) as i64 > br.left() { return Err(()); }
            for c in 0..ch {
                let acf = if use_acf {
                    if br.bit() != 0 { let m = br.get(23); fl.last_acf[c] = m; m } else { fl.last_acf[c] }
                } else { 0 };
                let acf_one = acf == 0;
                let hb = br.get(2);
                let part_a = br.bit() != 0;
                if br.bit() != 0 { fl.shift[c] = br.get(8); fl.last_shift[c] = fl.shift[c]; } else { fl.shift[c] = fl.last_shift[c]; }
                let b = self.base(c);
                let raw = &mut self.raw[b..b + n];
                let mant = &mut fl.mant[c * flen..c * flen + n];
                if part_a {
                    if br.bit() == 0 {
                        for i in 0..n { if raw[i] == 0 { mant[i] = br.get(32); } }
                    } else {
                        let nchars = 4 * raw.iter().filter(|&&x| x == 0).count();
                        let got = fl.mlz.decompress(br, nchars, &mut fl.larray);
                        if got != nchars { return Err(()); }
                        let mut j = 0;
                        for i in 0..n { if raw[i] == 0 { mant[i] = u32::from_be_bytes(fl.larray[j..j + 4].try_into().unwrap()); j += 4; } }
                    }
                }
                if hb > 0 {
                    for i in 0..n {
                        if raw[i] != 0 {
                            let nb = if acf_one {
                                let l = 31 - ((raw[i] as i64).unsigned_abs() as u32).leading_zeros();
                                if l > 23 { return Err(()); }
                                23 - l
                            } else { 23 };
                            fl.nbits[i] = nb.min(hb * 8);
                        }
                    }
                    if br.bit() == 0 {
                        for i in 0..n { if raw[i] != 0 { mant[i] = br.get(fl.nbits[i]); } }
                    } else {
                        let mut nchars = 0;
                        for i in 0..n { if raw[i] != 0 { nchars += (fl.nbits[i] as usize + 7) / 8; } }
                        let got = fl.mlz.decompress(br, nchars, &mut fl.larray);
                        if got != nchars { return Err(()); }
                        let mut j = 0;
                        for i in 0..n {
                            if raw[i] != 0 {
                                let nb = fl.nbits[i] as usize;
                                let al = (nb + 7) / 8 * 8;
                                let mut acc: u32 = 0;
                                for _ in 0..al / 8 { acc = (acc << 8) + fl.larray[j] as u32; j += 1; }
                                mant[i] = acc >> (al - nb);
                            }
                        }
                    }
                }
                let acf_sf = Sf { sign: 0, mant: acf as u64, exp: 0 };
                let shift = fl.shift[c];
                for i in 0..n {
                    let x = raw[i];
                    if x != 0 {
                        // x / 2^23 as a soft float
                        let mut m = (x as i64).unsigned_abs() << 23;
                        let mut e = 0i32;
                        while m >= 0x100_0000 { e += 1; m >>= 1; }
                        let mut p = Sf { sign: (x < 0) as u32, mant: m & 0x7F_FFFF, exp: e - 23 };
                        if !acf_one { p = sf_mul(acf_sf, p); }
                        let mut e = p.exp as u32;
                        let mut mm = ((p.mant | 0x80_0000) as u32).wrapping_add(mant[i]);
                        while mm >= 0x100_0000 { e = e.wrapping_add(1); mm >>= 1; }
                        if mm != 0 { e = e.wrapping_add(shift).wrapping_sub(127); }
                        mm &= 0x7F_FFFF;
                        raw[i] = ((p.sign << 31) | (e.wrapping_add(127) << 23) | mm) as i32;
                    } else {
                        raw[i] = mant[i] as i32;
                    }
                }
                br.align();
            }
            Ok(())
        })();
        self.float = Some(fl);
        r
    }
}

/// The short-term prediction: r[i] -= (Σ rev[k]·r[i - opt + k] + 2^19) >> 20 for i in from..to, in order.
fn predict(r: &mut [i32], rev: &[i32], from: usize, to: usize) {
    #[inline(always)]
    fn run(r: &mut [i32], rev: &[i32], from: usize, to: usize) {
        let opt = rev.len();
        for i in from..to {
            let w = &r[i - opt..i];
            // wrapping sums are exact mod 2^64 in any order, so this may be vectorised freely
            let mut y: i64 = 1 << 19;
            for (x, c) in w.iter().zip(rev) { y = y.wrapping_add(*x as i64 * *c as i64); }
            r[i] = r[i].wrapping_sub((y >> 20) as i32);
        }
    }
    #[cfg(target_arch = "x86_64")]
    {
        #[target_feature(enable = "avx2")]
        unsafe fn run_avx2(r: &mut [i32], rev: &[i32], from: usize, to: usize) { run(r, rev, from, to) }
        if rev.len() >= 8 && std::is_x86_feature_detected!("avx2") {
            // SAFETY: the CPU has AVX2 (checked just above)
            unsafe { run_avx2(r, rev, from, to) };
            return;
        }
    }
    run(r, rev, from, to)
}

fn parcor_to_lpc(k: usize, par: &[i32], cof: &mut [i32]) {
    let p = par[k] as i64;
    let (mut i, mut j) = (0isize, k as isize - 1);
    while i < j {
        let t = ((p * cof[j as usize] as i64 + (1 << 19)) >> 20) as i32;
        cof[j as usize] = cof[j as usize].wrapping_add(((p * cof[i as usize] as i64 + (1 << 19)) >> 20) as i32);
        cof[i as usize] = cof[i as usize].wrapping_add(t);
        i += 1;
        j -= 1;
    }
    if i == j { cof[i as usize] = cof[i as usize].wrapping_add(((p * cof[j as usize] as i64 + (1 << 19)) >> 20) as i32); }
    cof[k] = par[k];
}

/// Block Gilbert-Moore decoding of the residuals' most significant bits.
fn bgmc_decode(br: &mut Bits, dst: &mut [i32], delta: u32, cf: &[u16], lut: &[u8], st: &mut [u32; 3]) -> R {
    const HALF: u32 = 1 << 17;
    const Q1: u32 = 1 << 16;
    const Q3: u32 = 3 << 16;
    let (mut high, mut low, mut value) = (st[0], st[1], st[2]);
    let last = cf.len() - 1;
    for d in dst.iter_mut() {
        let range = high.wrapping_sub(low).wrapping_add(1);
        if range == 0 { return Err(()); }
        let target = (value.wrapping_sub(low).wrapping_add(1) << 14).wrapping_sub(1) / range;
        let mut sym = (lut[((target >> 8) as usize).min(63)] as usize) << delta;
        while sym < last && cf[sym] as u32 > target { sym += 1 << delta; }
        if sym > last { return Err(()); }
        let s = (sym >> delta).wrapping_sub(1);
        if s >= (last >> delta) { return Err(()); }
        high = low.wrapping_add(range.wrapping_mul(cf[s << delta] as u32).wrapping_sub(1 << 14) >> 14);
        low = low.wrapping_add(range.wrapping_mul(cf[(s + 1) << delta] as u32) >> 14);
        let mut n = 0;
        loop {
            if high >= HALF {
                if low >= HALF { value = value.wrapping_sub(HALF); low -= HALF; high -= HALF; }
                else if low >= Q1 && high < Q3 { value = value.wrapping_sub(Q1); low -= Q1; high -= Q1; }
                else { break; }
            }
            low = low.wrapping_shl(1);
            high = high.wrapping_shl(1) | 1;
            value = value.wrapping_shl(1) | br.bit();
            n += 1;
            if n > 64 { return Err(()); }
        }
        *d = s as i32;
    }
    *st = [high, low, value];
    Ok(())
}

// ---------------------------------------------------------------- MP4

fn be32(b: &[u8], o: usize) -> Option<u32> { b.get(o..o + 4).map(|x| u32::from_be_bytes(x.try_into().unwrap())) }
fn be64(b: &[u8], o: usize) -> Option<u64> { b.get(o..o + 8).map(|x| u64::from_be_bytes(x.try_into().unwrap())) }

/// The boxes in a buffer: (type, payload).
fn boxes(b: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut v = Vec::new();
    let mut at = 0usize;
    while at + 8 <= b.len() {
        let mut size = be32(b, at).unwrap() as u64;
        let t: [u8; 4] = b[at + 4..at + 8].try_into().unwrap();
        let mut hdr = 8u64;
        if size == 1 { match be64(b, at + 8) { Some(s) => { size = s; hdr = 16; } None => break } }
        if size == 0 { size = (b.len() - at) as u64; }
        if size < hdr || at as u64 + size > b.len() as u64 { break; }
        v.push((t, &b[at + hdr as usize..at + size as usize]));
        at += size as usize;
    }
    v
}
fn child<'a>(b: &'a [u8], name: &[u8; 4]) -> Option<&'a [u8]> { boxes(b).into_iter().find(|x| &x.0 == name).map(|x| x.1) }

/// The moov box of an MP4 file.
fn read_moov(f: &mut std::fs::File) -> Option<Vec<u8>> {
    let end = f.metadata().ok()?.len();
    let mut at = 0u64;
    let mut n = 0;
    while at + 8 <= end && n < 10000 {
        n += 1;
        f.seek(SeekFrom::Start(at)).ok()?;
        let mut h = [0u8; 16];
        f.read_exact(&mut h[..8]).ok()?;
        let mut size = u32::from_be_bytes(h[..4].try_into().unwrap()) as u64;
        let mut hdr = 8;
        if size == 1 { f.read_exact(&mut h[8..16]).ok()?; size = u64::from_be_bytes(h[8..16].try_into().unwrap()); hdr = 16; }
        if size == 0 { size = end - at; }
        if size < hdr { return None; }
        if &h[4..8] == b"moov" {
            let len = (size - hdr).min(end - at - hdr);
            if len > 256 << 20 { return None; }
            let mut b = vec![0u8; len as usize];
            f.read_exact(&mut b).ok()?;
            return Some(b);
        }
        at = at.checked_add(size)?;
    }
    None
}

/// An ES descriptor length (up to 4 bytes of 7 bits).
fn desc_len(b: &[u8], at: &mut usize) -> Option<usize> {
    let mut n = 0usize;
    for _ in 0..4 {
        let c = *b.get(*at)?;
        *at += 1;
        n = (n << 7) | (c & 0x7F) as usize;
        if c & 0x80 == 0 { break; }
    }
    Some(n)
}

/// The AudioSpecificConfig inside an esds payload.
fn esds_asc(e: &[u8]) -> Option<&[u8]> {
    let mut at = 4; // version / flags
    if *e.get(at)? != 3 { return None; }
    at += 1;
    desc_len(e, &mut at)?;
    at += 2;
    let fl = *e.get(at)?;
    at += 1;
    if fl & 0x80 != 0 { at += 2; }
    if fl & 0x40 != 0 { at += 1 + *e.get(at)? as usize; }
    if fl & 0x20 != 0 { at += 2; }
    if *e.get(at)? != 4 { return None; }
    at += 1;
    desc_len(e, &mut at)?;
    at += 13;
    if *e.get(at)? != 5 { return None; }
    at += 1;
    let n = desc_len(e, &mut at)?;
    e.get(at..at + n).or_else(|| e.get(at..))
}

/// The ALSSpecificConfig bytes in an AudioSpecificConfig of object type 36.
fn asc_als(asc: &[u8]) -> Option<&[u8]> {
    let mut br = Bits::new(asc);
    let mut aot = br.get(5);
    if aot == 31 { aot = 32 + br.get(6); }
    if aot != 36 { return None; }
    if asc.len() < 4 { return None; }
    let lim = asc.len().min(24) - 4;
    (0..=lim).find(|&i| &asc[i..i + 4] == b"ALS\0").map(|i| &asc[i..])
}

struct Mp4 { cfg: Vec<u8>, samples: Vec<(u64, u32)>, moov: Vec<u8> }

/// The first ALS track of an MP4: its ALSSpecificConfig and sample (offset, size) table.
fn parse_mp4(f: &mut std::fs::File, tables: bool) -> Option<Mp4> {
    let moov = read_moov(f)?;
    for (t, trak) in boxes(&moov) {
        if &t != b"trak" { continue; }
        let Some(stbl) = child(trak, b"mdia").and_then(|m| child(m, b"minf")).and_then(|m| child(m, b"stbl")) else { continue };
        let Some(stsd) = child(stbl, b"stsd") else { continue };
        if stsd.len() < 8 { continue; }
        let mut cfg = None;
        for (et, entry) in boxes(&stsd[8..]) {
            if &et != b"mp4a" || entry.len() < 28 { continue; }
            let ver = u16::from_be_bytes([entry[8], entry[9]]);
            let skip = 28 + match ver { 1 => 16, 2 => 36, _ => 0 };
            let Some(kids) = entry.get(skip..) else { continue };
            let esds = child(kids, b"esds").or_else(|| child(kids, b"wave").and_then(|w| child(w, b"esds")));
            if let Some(c) = esds.and_then(esds_asc).and_then(asc_als) { cfg = Some(c.to_vec()); break; }
        }
        let Some(cfg) = cfg else { continue };
        let mut samples = Vec::new();
        if tables {
            let stsz = child(stbl, b"stsz")?;
            let fixed = be32(stsz, 4)?;
            let count = be32(stsz, 8)? as usize;
            if fixed == 0 && count > (stsz.len() - 12) / 4 { return None; }
            if count > 1 << 26 { return None; }
            let size = |i: usize| if fixed != 0 { fixed } else { be32(stsz, 12 + 4 * i).unwrap_or(0) };
            let stsc = child(stbl, b"stsc")?;
            let nsc = (be32(stsc, 4)? as usize).min((stsc.len().saturating_sub(8)) / 12);
            let sc: Vec<(u32, u32)> = (0..nsc).map(|i| (be32(stsc, 8 + 12 * i).unwrap(), be32(stsc, 12 + 12 * i).unwrap())).collect();
            let chunks: Vec<u64> = if let Some(co) = child(stbl, b"stco") {
                let n = (be32(co, 4)? as usize).min(co.len().saturating_sub(8) / 4);
                (0..n).map(|i| be32(co, 8 + 4 * i).unwrap() as u64).collect()
            } else {
                let co = child(stbl, b"co64")?;
                let n = (be32(co, 4)? as usize).min(co.len().saturating_sub(8) / 8);
                (0..n).map(|i| be64(co, 8 + 8 * i).unwrap()).collect()
            };
            let mut si = 0usize;
            let mut e = 0usize;
            for (ci, &off) in chunks.iter().enumerate() {
                let cn = ci as u32 + 1;
                while e + 1 < sc.len() && sc[e + 1].0 <= cn { e += 1; }
                let per = sc.get(e).map(|x| x.1).unwrap_or(0);
                let mut o = off;
                for _ in 0..per {
                    if si >= count { break; }
                    let s = size(si);
                    samples.push((o, s));
                    o += s as u64;
                    si += 1;
                }
                if si >= count { break; }
            }
        }
        return Some(Mp4 { cfg, samples, moov });
    }
    None
}

/// Whether a file is an MP4 holding MPEG-4 ALS.
#[allow(dead_code)] // used by the .mp4/.m4a routing
pub fn sniff_mp4(path: &Path) -> bool {
    let Ok(mut f) = std::fs::File::open(path) else { return false };
    parse_mp4(&mut f, false).is_some()
}

/// ilst atoms into Info.
fn mp4_tags(moov: &[u8], i: &mut Info) {
    let Some(meta) = child(moov, b"udta").and_then(|u| child(u, b"meta")) else { return };
    // meta is a full box in MP4, a plain one in some QuickTime files
    let ilst = child(meta.get(4..).unwrap_or(&[]), b"ilst").or_else(|| child(meta, b"ilst"));
    let Some(ilst) = ilst else { return };
    for (t, item) in boxes(ilst) {
        let data = boxes(item).into_iter().find(|x| &x.0 == b"data").map(|x| x.1);
        let Some(d) = data.filter(|d| d.len() >= 8) else { continue };
        let v = &d[8..];
        let text = || String::from_utf8_lossy(v).trim_end_matches('\0').to_string();
        match &t {
            b"\xA9nam" => tags::set(i, "title", &text()),
            b"\xA9ART" => tags::set(i, "artist", &text()),
            b"\xA9alb" => tags::set(i, "album", &text()),
            b"aART" => tags::set(i, "albumartist", &text()),
            b"\xA9day" => tags::set(i, "date", &text()),
            b"trkn" => if v.len() >= 4 && i.track == 0 { i.track = u16::from_be_bytes([v[2], v[3]]) as u32 },
            b"disk" => if v.len() >= 4 && i.disc == 0 { i.disc = u16::from_be_bytes([v[2], v[3]]) as u32 },
            b"covr" => if i.art.is_none() && !v.is_empty() { i.art = Some(v.to_vec()) },
            b"----" => {
                if let Some(name) = boxes(item).into_iter().find(|x| &x.0 == b"name").and_then(|x| x.1.get(4..)) {
                    tags::set(i, &String::from_utf8_lossy(name), &text());
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------- the container side

/// Where the frames are: units of bytes (MP4 samples, or a raw file's frame data) read through a window.
struct Src {
    f: std::fs::File,
    units: Vec<(u64, u64)>,
    ui: usize,
    buf: Vec<u8>,
    bpos: usize,
    /// bytes of the current unit not yet in buf, and where they start
    left: u64,
    fpos: u64,
    cursor: u64,
}
impl Src {
    fn start(&mut self, ui: usize) -> bool {
        self.buf.clear();
        self.bpos = 0;
        self.ui = ui;
        match self.units.get(ui) { Some(&(o, l)) => { self.fpos = o; self.left = l; true } None => { self.left = 0; false } }
    }
    /// Makes at least `need` bytes available after bpos (or all that's left of the unit).
    fn fill(&mut self, need: usize) -> bool {
        let have = self.buf.len() - self.bpos;
        if have >= need || self.left == 0 { return true; }
        if self.bpos > 0 { self.buf.drain(..self.bpos); self.bpos = 0; }
        let want = ((need - have).max(1 << 18) as u64).min(self.left) as usize;
        if self.cursor != self.fpos {
            if self.f.seek(SeekFrom::Start(self.fpos)).is_err() { return false; }
            self.cursor = self.fpos;
        }
        let at = self.buf.len();
        self.buf.resize(at + want, 0);
        let mut got = 0;
        while got < want {
            match self.f.read(&mut self.buf[at + got..]) { Ok(0) => break, Ok(n) => got += n, Err(_) => break }
        }
        self.buf.truncate(at + got);
        self.cursor += got as u64;
        self.fpos += got as u64;
        if got < want { self.left = 0; } else { self.left -= got as u64; }
        true
    }
}

struct Als {
    dec: Dec,
    src: Src,
    /// frames per unit when units map to frames (1: one frame each, ra: one RA unit each), 0 when they don't
    per_unit: u64,
    total: u64,
    skip: u64,
    pend: Vec<f32>,
    pend_at: usize,
    /// frames of silence to give before pend (standing in for frames lost to damage, so the timeline holds)
    zeros: u64,
    /// the frame index expected next
    next_out: u64,
    /// raw files: where the random access units start (when the file says), read when first needed
    raus: Option<Option<Vec<u64>>>,
    raw: bool,
    file_len: u64,
    done: bool,
    rate: u32,
    ch: u16,
    bits: u16,
}

impl Als {
    /// The next frame's samples into pend; false at the end.
    fn next(&mut self) -> bool {
        if self.done { return false; }
        loop {
            let flen = self.dec.cfg.flen as u64;
            if self.dec.cfg.known() && self.dec.frame_id * flen >= self.total { self.done = true; return false; }
            if self.src.bpos >= self.src.buf.len() && self.src.left == 0 {
                if !self.next_unit() { self.done = true; return false; }
                continue;
            }
            let fid = self.dec.frame_id;
            let mut need = self.dec.bound();
            let r = loop {
                if !self.src.fill(need) { break Fr::Fail; }
                let whole = self.src.left == 0;
                let r = self.dec.frame(&self.src.buf[self.src.bpos..], whole);
                if let Fr::More = r { need = need.saturating_mul(4); continue; }
                break r;
            };
            match r {
                Fr::Ok(n) => {
                    self.src.bpos = (self.src.bpos + n).min(self.src.buf.len());
                    self.emit();
                    return true;
                }
                Fr::Bad => {
                    self.emit();
                    self.resync(fid);
                    return true;
                }
                Fr::Fail | Fr::More => {
                    self.resync(fid);
                    if self.done { return false; }
                }
            }
        }
    }
    fn next_unit(&mut self) -> bool {
        let ui = self.src.ui + 1;
        if ui >= self.src.units.len() { return false; }
        if self.per_unit > 0 { self.dec.frame_id = ui as u64 * self.per_unit; }
        self.src.start(ui)
    }
    /// After a damaged frame (index fid): the rest of its unit is dropped. Next comes the next unit (MP4), the next
    /// random access unit (raw files that say where they are), or the end.
    fn resync(&mut self, fid: u64) {
        self.src.buf.clear();
        self.src.bpos = 0;
        self.src.left = 0;
        if self.per_unit > 0 || self.src.units.len() > 1 { return; }
        let ra = self.dec.cfg.ra as u64;
        if self.raw && ra > 0 {
            if self.raus.is_none() {
                self.raus = Some(rau_offsets(&mut self.src.f, &self.dec.cfg, self.file_len));
                self.src.cursor = u64::MAX;
            }
            let k = fid / ra + 1;
            if let Some(&o) = self.raus.as_ref().and_then(|r| r.as_ref()).and_then(|r| r.get(k as usize)) {
                if o < self.file_len {
                    self.dec.frame_id = k * ra;
                    self.src.units = vec![(o, self.file_len - o)];
                    self.src.start(0);
                    return;
                }
            }
        }
        self.done = true;
    }
    /// Silence before a frame for frames lost in between, then the frame's samples (minus what's being skipped).
    fn emit(&mut self) {
        let id = self.dec.frame_id - 1;
        if id > self.next_out {
            let mut gap = (id - self.next_out) * self.dec.cfg.flen as u64;
            let drop = self.skip.min(gap);
            self.skip -= drop;
            gap -= drop;
            self.zeros += gap;
        }
        self.next_out = id + 1;
        let n = self.dec.cur_len as u64;
        let drop = self.skip.min(n);
        self.skip -= drop;
        if self.pend_at >= self.pend.len() { self.pend.clear(); self.pend_at = 0; }
        self.dec.output(&mut self.pend, drop as usize);
    }
}

impl Stream for Als {
    fn rate(&self) -> u32 { self.rate }
    fn channels(&self) -> u16 { self.ch }
    fn bits(&self) -> u16 { self.bits }
    fn read(&mut self, out: &mut Vec<f32>) -> bool {
        let ch = self.ch as usize;
        while self.zeros == 0 && self.pend_at >= self.pend.len() {
            if !self.next() { return false; }
        }
        if self.zeros > 0 {
            let n = self.zeros.min(CHUNK as u64) as usize;
            out.resize(out.len() + n * ch, 0.0);
            self.zeros -= n as u64;
            return true;
        }
        let n = (self.pend.len() - self.pend_at).min(CHUNK * ch);
        out.extend_from_slice(&self.pend[self.pend_at..self.pend_at + n]);
        self.pend_at += n;
        true
    }
}

/// A raw file's configuration (read as far as it needs).
fn raw_cfg(f: &mut std::fs::File) -> Result<Cfg, String> {
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    let mut want = 4096usize;
    loop {
        let n = (want as u64).min(len) as usize;
        let mut b = vec![0u8; n];
        f.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        f.read_exact(&mut b).map_err(|e| e.to_string())?;
        match parse_cfg(&b, true) {
            Ok(c) => return Ok(c),
            Err(CfgErr::Bad(e)) => return Err(e),
            Err(CfgErr::Need(m)) => {
                if n as u64 >= len || m <= n { return Err("truncated ALS header".into()); }
                want = m.max(want * 2);
            }
        }
    }
}

/// RA unit start offsets of a raw file whose units carry their sizes (ra_flag 1). The size field's meaning is
/// checked against the file: the chain that lands exactly on the end wins.
fn rau_chain(f: &mut std::fs::File, cfg: &Cfg, end: u64) -> Option<Vec<u64>> {
    let n = if cfg.known() { cfg.raus() } else { u64::MAX };
    let mut best: Option<Vec<u64>> = None;
    for extra in [0u64, 4] {
        let mut v = Vec::new();
        let mut p = cfg.len as u64;
        while p + 4 <= end && (v.len() as u64) < n && v.len() < 1 << 24 {
            v.push(p);
            if f.seek(SeekFrom::Start(p)).is_err() { break; }
            let mut b = [0u8; 4];
            if f.read_exact(&mut b).is_err() { break; }
            let s = u32::from_be_bytes(b) as u64;
            if s == 0 { break; }
            p += s + extra;
        }
        if p == end && (n == u64::MAX || v.len() as u64 == n) { return Some(v); }
        if best.is_none() && n != u64::MAX && v.len() as u64 == n && p <= end { best = Some(v); }
    }
    best
}

/// A raw file's random access unit offsets, when it records their sizes.
fn rau_offsets(f: &mut std::fs::File, cfg: &Cfg, end: u64) -> Option<Vec<u64>> {
    if cfg.ra == 0 { return None; }
    match cfg.ra_flag {
        2 if !cfg.ra_sizes.is_empty() => {
            let mut v = Vec::with_capacity(cfg.ra_sizes.len());
            let mut p = cfg.len as u64;
            for &s in &cfg.ra_sizes { v.push(p); p += s as u64; }
            Some(v)
        }
        1 => rau_chain(f, cfg, end),
        _ => None,
    }
}

fn build(path: &Path, at: f64) -> Result<(Als, u64), String> {
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let flen_total = f.metadata().map_err(|e| e.to_string())?.len();
    let mut head = [0u8; 4];
    f.read_exact(&mut head).map_err(|e| e.to_string())?;
    let (cfg, units, mp4) = if &head == b"ALS\0" {
        let cfg = raw_cfg(&mut f)?;
        if cfg.len as u64 > flen_total { return Err("truncated ALS file".into()); }
        let u = vec![(cfg.len as u64, flen_total - cfg.len as u64)];
        (cfg, u, false)
    } else {
        let m = parse_mp4(&mut f, true).ok_or("no ALS track")?;
        let cfg = match parse_cfg(&m.cfg, false) { Ok(c) => c, Err(CfgErr::Bad(e)) => return Err(e), Err(CfgErr::Need(_)) => return Err("bad ALS config".into()) };
        let u: Vec<(u64, u64)> = m.samples.iter().map(|&(o, s)| (o, s as u64)).filter(|&(o, _)| o < flen_total).map(|(o, s)| (o, s.min(flen_total - o))).collect();
        if u.is_empty() { return Err("no ALS samples".into()); }
        (cfg, u, true)
    };
    let rate = cfg.rate;
    let ch = cfg.ch as u16;
    let bits = if cfg.floating { 0 } else { cfg.bits() as u16 };
    let known = cfg.known();
    let total = if known { cfg.samples as u64 } else { u64::MAX };
    let flen = cfg.flen as u64;
    // units ↔ frames
    let nframes = if known { cfg.frames() } else { 0 };
    let per_unit = if !mp4 || !known { 0 } else if units.len() as u64 == nframes { 1 } else if cfg.ra > 0 && units.len() as u64 == cfg.raus() { cfg.ra as u64 } else { 0 };

    let want = if at > 0.0 { (at * rate as f64).round() as u64 } else { 0 };
    let want = if known { want.min(total) } else { want };
    // the random access frame at or before the wanted one, and where it starts
    let mut start_frame = 0u64;
    let mut raus = None;
    let mut units = units;
    let mut ui = 0usize;
    let fwant = want / flen;
    if cfg.ra > 0 && fwant >= cfg.ra as u64 {
        let ra = cfg.ra as u64;
        let r = fwant / ra * ra;
        if mp4 {
            if per_unit > 0 { start_frame = r; ui = (r / per_unit) as usize; }
        } else {
            raus = Some(rau_offsets(&mut f, &cfg, flen_total));
            if let Some(o) = raus.as_ref().and_then(|o| o.as_ref()).and_then(|o| o.get((r / ra) as usize).copied()) {
                if o < flen_total { start_frame = r; units = vec![(o, flen_total - o)]; }
            }
        }
    }
    let mut dec = Dec::new(cfg);
    dec.frame_id = start_frame;
    let mut src = Src { f, units, ui: 0, buf: Vec::new(), bpos: 0, left: 0, fpos: 0, cursor: u64::MAX };
    src.start(ui);
    let s = Als {
        dec, src, per_unit, total, skip: want - start_frame * flen, pend: Vec::new(), pend_at: 0, zeros: 0, next_out: start_frame,
        raus, raw: !mp4, file_len: flen_total, done: false, rate, ch, bits,
    };
    Ok((s, want))
}

pub fn open(path: &Path, at: f64) -> Result<(Box<dyn Stream>, u64), String> {
    let (mut s, want) = build(path, at)?;
    // decode up to the wanted frame now, so the first read starts on it
    while s.skip > 0 {
        if !s.next() { break; }
    }
    Ok((Box::new(s), want))
}

pub fn probe(path: &Path) -> Option<Info> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut head = [0u8; 4];
    f.read_exact(&mut head).ok()?;
    let mut i = Info::default();
    let cfg = if &head == b"ALS\0" {
        raw_cfg(&mut f).ok()?
    } else {
        let m = parse_mp4(&mut f, false)?;
        mp4_tags(&m.moov, &mut i);
        match parse_cfg(&m.cfg, false) { Ok(c) => c, Err(_) => return None }
    };
    let frames = if cfg.known() {
        cfg.samples as u64
    } else {
        // no length in the header: count by decoding
        let (mut s, _) = build(path, 0.0).ok()?;
        let mut n = 0u64;
        while s.next() { n += s.dec.cur_len as u64; s.pend.clear(); s.pend_at = 0; }
        n
    };
    i.secs = frames as f64 / cfg.rate as f64;
    Some(i)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rice_roundtrip() {
        // k = 2: 5 → q = 2 (unary 1 1 0), r = 1 (positive), low bit 1 → bits 110 1 1
        let b = [0b1101_1000u8, 0];
        let mut br = Bits::new(&b);
        assert_eq!(br.rice(2), 5);
        // k = 0: unary q, even → q/2, odd → -(q/2)-1
        let b = [0b1110_0000u8];
        let mut br = Bits::new(&b);
        assert_eq!(br.rice(0), -2);
    }
    #[test]
    fn parcor_table() {
        assert_eq!(parcor_scaled(0), -1048544);
        assert_eq!(parcor_scaled(127), 1032224);
    }
    /// ALS_PROBE="<file>;<file>..": prints what probe and sniff_mp4 say (run with --nocapture).
    #[test]
    fn probe_files() {
        let Ok(v) = std::env::var("ALS_PROBE") else { return };
        for p in v.split(';').filter(|x| !x.is_empty()) {
            let p = Path::new(p);
            match probe(p) {
                Some(i) => println!("{}: sniff={} secs={:.6} title={:?} artist={:?} album={:?} album_artist={:?} year={:?} track={} disc={} art={:?}",
                    p.display(), sniff_mp4(p), i.secs, i.title, i.artist, i.album, i.album_artist, i.year, i.track, i.disc, i.art.as_ref().map(|a| a.len())),
                None => println!("{}: sniff={} probe=None", p.display(), sniff_mp4(p)),
            }
        }
    }
    /// ALS_BENCH="<file>;<file>..": decode speed (open + read to the end), and a seek's cost.
    #[test]
    fn bench_files() {
        let Ok(v) = std::env::var("ALS_BENCH") else { return };
        for p in v.split(';').filter(|x| !x.is_empty()) {
            let p = Path::new(p);
            let secs = probe(p).map(|i| i.secs).unwrap_or(0.0);
            let mut best = f64::MAX;
            for _ in 0..3 {
                let t = std::time::Instant::now();
                let (mut s, _) = open(p, 0.0).unwrap();
                let mut out = Vec::new();
                let mut n = 0usize;
                while { out.clear(); s.read(&mut out) } { n += out.len(); }
                best = best.min(t.elapsed().as_secs_f64());
                assert!(n > 0);
            }
            let t = std::time::Instant::now();
            let _ = open(p, secs * 0.9).unwrap();
            println!("{}: {:.1} ms, {:.0}x realtime; open at 90%: {:.1} ms", p.display(), best * 1e3, secs / best, t.elapsed().as_secs_f64() * 1e3);
        }
    }
    #[test]
    fn garbage_never_panics() {
        let base = Cfg {
            rate: 44100, samples: 4096, ch: 2, res: 1, floating: false, flen: 1024, ra: 1, ra_flag: 0, adapt: true, coef_table: 0,
            ltp: true, max_order: 20, bs: 3, bgmc: true, sb_part: true, js: true, mcc: false, chan_pos: None, ra_sizes: Vec::new(), len: 0,
        };
        let mut seed = 12345u32;
        for variant in 0..6 {
            let mut cfg = base.clone();
            match variant { 1 => cfg.bgmc = false, 2 => cfg.mcc = true, 3 => { cfg.floating = true; cfg.res = 3; } 4 => { cfg.coef_table = 3; cfg.ch = 5; } _ => cfg.ra = 0 }
            for _ in 0..300 {
                let mut d = Dec::new(cfg.clone());
                let data: Vec<u8> = (0..3000).map(|_| { seed = seed.wrapping_mul(1103515245).wrapping_add(12345); (seed >> 16) as u8 }).collect();
                for _ in 0..3 { let _ = d.frame(&data, true); }
            }
        }
    }
}
