//! gzip (RFC 1952) around DEFLATE (RFC 1951), for .vgz: stored, fixed and dynamic Huffman blocks, decoded with
//! canonical-code tables. A damaged stream gives what decoded before the damage; the output is capped.

struct Bits<'a> {
    d: &'a [u8],
    p: usize,
    buf: u64,
    n: u32,
}

impl Bits<'_> {
    fn need(&mut self, k: u32) -> Option<()> {
        while self.n < k {
            let b = *self.d.get(self.p)?;
            self.p += 1;
            self.buf |= (b as u64) << self.n;
            self.n += 8;
        }
        Some(())
    }
    fn get(&mut self, k: u32) -> Option<u32> {
        if k == 0 { return Some(0); }
        self.need(k)?;
        let v = (self.buf & ((1u64 << k) - 1)) as u32;
        self.buf >>= k;
        self.n -= k;
        Some(v)
    }
}

/// A canonical Huffman code: counts per length, symbols in code order.
struct Huff {
    count: [u16; 16],
    sym: Vec<u16>,
}

impl Huff {
    fn new(lens: &[u8]) -> Option<Huff> {
        let mut count = [0u16; 16];
        for &l in lens { count[l as usize] += 1; }
        count[0] = 0;
        let mut left: i32 = 1;
        for &c in &count[1..] { left = (left << 1) - c as i32; if left < 0 { return None; } }
        let mut offs = [0u16; 16];
        for i in 1..15 { offs[i + 1] = offs[i] + count[i]; }
        let mut sym = vec![0u16; lens.len()];
        for (s, &l) in lens.iter().enumerate() {
            if l != 0 { sym[offs[l as usize] as usize] = s as u16; offs[l as usize] += 1; }
        }
        Some(Huff { count, sym })
    }
    fn decode(&self, b: &mut Bits) -> Option<u16> {
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for len in 1..16 {
            code |= b.get(1)? as i32;
            let c = self.count[len] as i32;
            if code - c < first { return self.sym.get((index + code - first) as usize).copied(); }
            index += c;
            first = (first + c) << 1;
            code <<= 1;
        }
        None
    }
}

const LBASE: [u16; 29] = [3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258];
const LEXT: [u8; 29] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
const DBASE: [u16; 30] = [1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577];
const DEXT: [u8; 30] = [0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13];

fn codes(b: &mut Bits, out: &mut Vec<u8>, lit: &Huff, dist: &Huff, max: usize) -> Option<()> {
    loop {
        let s = lit.decode(b)?;
        if s < 256 { out.push(s as u8); }
        else if s == 256 { return Some(()); }
        else {
            let s = (s - 257) as usize;
            if s >= 29 { return None; }
            let len = LBASE[s] as usize + b.get(LEXT[s] as u32)? as usize;
            let ds = dist.decode(b)? as usize;
            if ds >= 30 { return None; }
            let d = DBASE[ds] as usize + b.get(DEXT[ds] as u32)? as usize;
            if d > out.len() { return None; }
            let st = out.len() - d;
            for i in 0..len { let c = out[st + i]; out.push(c); }
        }
        if out.len() > max { return None; }
    }
}

/// Raw DEFLATE data → bytes (at most `max`; on damage, what decoded before it).
pub fn inflate(d: &[u8], max: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(d.len() * 4);
    let mut b = Bits { d, p: 0, buf: 0, n: 0 };
    let _ = (|| -> Option<()> {
        loop {
            let last = b.get(1)?;
            match b.get(2)? {
                0 => {
                    b.buf = 0; b.n = 0; // to a byte boundary (whole bytes were only fetched on demand)
                    let len = u16::from_le_bytes([*b.d.get(b.p)?, *b.d.get(b.p + 1)?]) as usize;
                    b.p += 4;
                    out.extend_from_slice(b.d.get(b.p..b.p + len)?);
                    b.p += len;
                    if out.len() > max { return None; }
                }
                1 => {
                    let mut l = [0u8; 288];
                    for (i, v) in l.iter_mut().enumerate() { *v = if i < 144 { 8 } else if i < 256 { 9 } else if i < 280 { 7 } else { 8 }; }
                    let lit = Huff::new(&l)?;
                    let dist = Huff::new(&[5u8; 30])?;
                    codes(&mut b, &mut out, &lit, &dist, max)?;
                }
                2 => {
                    let nlen = b.get(5)? as usize + 257;
                    let ndist = b.get(5)? as usize + 1;
                    let ncode = b.get(4)? as usize + 4;
                    const ORD: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];
                    let mut cl = [0u8; 19];
                    for &o in ORD.iter().take(ncode) { cl[o] = b.get(3)? as u8; }
                    let ch = Huff::new(&cl)?;
                    let mut lens = vec![0u8; nlen + ndist];
                    let mut i = 0;
                    while i < nlen + ndist {
                        let s = ch.decode(&mut b)?;
                        let (v, rep) = match s {
                            0..=15 => (s as u8, 1),
                            16 => { if i == 0 { return None; } (lens[i - 1], 3 + b.get(2)? as usize) }
                            17 => (0, 3 + b.get(3)? as usize),
                            _ => (0, 11 + b.get(7)? as usize),
                        };
                        if i + rep > lens.len() { return None; }
                        for l in &mut lens[i..i + rep] { *l = v; }
                        i += rep;
                    }
                    let lit = Huff::new(&lens[..nlen])?;
                    let dist = Huff::new(&lens[nlen..])?;
                    codes(&mut b, &mut out, &lit, &dist, max)?;
                }
                _ => return None,
            }
            if last == 1 { return Some(()); }
        }
    })();
    out.truncate(max);
    out
}

/// A gzip file's (first member's) content, None when it isn't gzip.
pub fn gunzip(d: &[u8], max: usize) -> Option<Vec<u8>> {
    if d.len() < 18 || d[0] != 0x1f || d[1] != 0x8b || d[2] != 8 { return None; }
    let flg = d[3];
    let mut p = 10usize;
    if flg & 4 != 0 { p += 2 + u16::from_le_bytes([*d.get(p)?, *d.get(p + 1)?]) as usize; }
    for bit in [8u8, 16] {
        if flg & bit != 0 { p += d.get(p..)?.iter().position(|&c| c == 0)? + 1; }
    }
    if flg & 2 != 0 { p += 2; }
    Some(inflate(d.get(p..)?, max))
}
