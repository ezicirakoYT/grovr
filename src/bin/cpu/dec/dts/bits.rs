//! The bit reader (MSB first, as DTS streams are big-endian once normalised), the Huffman code books and CRC-16.
use super::tables as t;
use std::sync::OnceLock;

/// Reads bits from a byte slice. Reading past the end yields zero bits; `left()` turns negative, which every parser
/// checks at its loop heads, so a truncated or corrupt frame fails instead of reading garbage forever.
pub struct Bits<'a> {
    buf: &'a [u8],
    pos: usize,
    end: usize,
}

impl<'a> Bits<'a> {
    pub fn new(buf: &'a [u8]) -> Self { Bits { buf, pos: 0, end: buf.len() * 8 } }
    #[inline]
    pub fn pos(&self) -> usize { self.pos }
    #[inline]
    pub fn size(&self) -> usize { self.end }
    #[inline]
    pub fn left(&self) -> i64 { self.end as i64 - self.pos as i64 }
    pub fn buf(&self) -> &'a [u8] { self.buf }
    /// The next 32 bits at the cursor, left aligned (zeros past the end).
    #[inline]
    pub fn peek32(&self) -> u32 {
        let byte = self.pos >> 3;
        let b = self.buf;
        let mut v: u64 = 0;
        if byte + 8 <= b.len() {
            v = u64::from_be_bytes(b[byte..byte + 8].try_into().unwrap());
        } else {
            for i in 0..8 { v = (v << 8) | *b.get(byte + i).unwrap_or(&0) as u64; }
        }
        ((v << (self.pos & 7)) >> 32) as u32
    }
    /// n bits (0..=32) as an unsigned number.
    #[inline]
    pub fn get(&mut self, n: u32) -> u32 {
        if n == 0 { return 0; }
        let v = self.peek32() >> (32 - n);
        self.pos += n as usize;
        v
    }
    /// n bits (1..=32) as a two's complement signed number.
    #[inline]
    pub fn gets(&mut self, n: u32) -> i32 {
        if n == 0 { return 0; }
        let v = self.peek32() as i32 >> (32 - n);
        self.pos += n as usize;
        v
    }
    #[inline]
    pub fn bit(&mut self) -> bool { self.get(1) != 0 }
    #[inline]
    pub fn skip(&mut self, n: usize) { self.pos += n; }
    /// Moves to bit position p (forward only, within the buffer); false otherwise.
    pub fn seek(&mut self, p: usize) -> bool {
        if p < self.pos || p > self.end { return false; }
        self.pos = p;
        true
    }
    pub fn set_pos(&mut self, p: usize) { self.pos = p; }
    pub fn align(&mut self, bits: usize) { let r = self.pos % bits; if r != 0 { self.pos += bits - r; } }
    /// Unary code: the number of 0 bits before a 1 (bounded by the bits left).
    pub fn unary(&mut self) -> u32 {
        let mut n = 0u32;
        loop {
            if self.left() <= 0 { return n; }
            let w = self.peek32();
            if w != 0 {
                let z = w.leading_zeros();
                self.pos += z as usize + 1;
                return n + z;
            }
            self.pos += 32;
            n += 32;
        }
    }
}

/// CRC-16/CCITT (poly 0x1021, init 0xFFFF) over whole bytes; 0 when the data ends with its correct CRC.
pub fn crc16(data: &[u8]) -> u16 {
    let mut c: u16 = 0xffff;
    for &b in data {
        c ^= (b as u16) << 8;
        for _ in 0..8 { c = if c & 0x8000 != 0 { (c << 1) ^ 0x1021 } else { c << 1 }; }
    }
    c
}

/// A canonical Huffman code book: the codes are handed out in table order, each the previous plus one at its
/// length, so they ascend; decoding looks the first 9 bits up and falls back to a search for longer codes.
pub struct Vlc {
    codes: Vec<u32>, // left-aligned in 32 bits, ascending
    lens: Vec<u8>,
    syms: Vec<i16>,
    fast: Vec<u16>, // 9-bit lookup: index+1 of a code of length <= 9, 0 = longer
}

const FAST: u32 = 9;

impl Vlc {
    fn new(syms: &[u8], lens: &[u8], offset: i32) -> Vlc {
        let mut code: u64 = 0;
        let mut v = Vlc { codes: Vec::new(), lens: Vec::new(), syms: Vec::new(), fast: vec![0; 1 << FAST] };
        for (i, (&s, &l)) in syms.iter().zip(lens).enumerate() {
            let c = code as u32;
            v.codes.push(c);
            v.lens.push(l);
            v.syms.push((s as i32 + offset) as i16);
            if l as u32 <= FAST {
                let first = (c >> (32 - FAST)) as usize;
                let n = 1usize << (FAST - l as u32);
                for e in &mut v.fast[first..first + n] { *e = i as u16 + 1; }
            }
            code += 1u64 << (32 - l as u32);
        }
        v
    }
    #[inline]
    pub fn read(&self, b: &mut Bits) -> i32 {
        let w = b.peek32();
        let f = self.fast[(w >> (32 - FAST)) as usize];
        let i = if f != 0 { f as usize - 1 } else {
            // the last code <= w
            match self.codes.binary_search(&w) { Ok(i) => i, Err(i) => i.saturating_sub(1) }
        };
        b.skip(self.lens[i] as usize);
        self.syms[i] as i32
    }
}

pub struct Books {
    /// [code book abits-1][select]
    pub quant: Vec<Vec<Vlc>>,
    pub bit_alloc: Vec<Vlc>,
    pub scale: Vec<Vlc>,
    pub tmode: Vec<Vlc>,
}

const BA_SIZES: [usize; 10] = [3, 5, 7, 9, 13, 17, 25, 33, 65, 129];
const BA_OFFSETS: [i32; 10] = [-1, -2, -3, -4, -6, -8, -12, -16, -32, -64];

pub fn books() -> &'static Books {
    static B: OnceLock<Books> = OnceLock::new();
    B.get_or_init(|| {
        let mut p = 0;
        let mut quant = Vec::new();
        for i in 0..10 {
            let mut row = Vec::new();
            for _ in 0..t::QUANT_INDEX_GROUP_SIZE[i] {
                let n = BA_SIZES[i];
                row.push(Vlc::new(&t::QI_SYM[p..p + n], &t::QI_LEN[p..p + n], BA_OFFSETS[i]));
                p += n;
            }
            quant.push(row);
        }
        let bit_alloc = (0..5).map(|i| Vlc::new(&t::BA_SYM[i * 12..i * 12 + 12], &t::BA_LEN[i * 12..i * 12 + 12], 1)).collect();
        let scale = (0..5).map(|i| Vlc::new(&t::SF_SYM[i * 129..i * 129 + 129], &t::SF_LEN[i * 129..i * 129 + 129], -64)).collect();
        let tmode = (0..4).map(|i| Vlc::new(&t::TM_SYM[i * 4..i * 4 + 4], &t::TM_LEN[i * 4..i * 4 + 4], 0)).collect();
        Books { quant, bit_alloc, scale, tmode }
    })
}
