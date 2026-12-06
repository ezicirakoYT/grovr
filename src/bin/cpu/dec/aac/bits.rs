//! MSB-first bit reading and the Huffman (VLC) tables the AAC, SBR and PS syntax use.
//! Reads past the end give zero bits; `over()` says afterwards whether that happened, so a truncated or corrupt
//! frame is caught once, where it ends, instead of at every read.

pub struct Bits<'a> {
    d: &'a [u8],
    /// position in bits
    pos: usize,
}

impl<'a> Bits<'a> {
    pub fn new(d: &'a [u8]) -> Self { Bits { d, pos: 0 } }
    #[inline]
    pub fn pos(&self) -> usize { self.pos }
    /// Bits left (negative once reading went past the end).
    #[inline]
    pub fn left(&self) -> isize { self.d.len() as isize * 8 - self.pos as isize }
    #[inline]
    pub fn over(&self) -> bool { self.pos > self.d.len() * 8 }
    /// The next 32 bits (zeros past the end), without consuming them.
    #[inline]
    fn word(&self) -> u32 {
        let byte = self.pos >> 3;
        let sh = (self.pos & 7) as u32;
        let v = if byte + 8 <= self.d.len() {
            u64::from_be_bytes(self.d[byte..byte + 8].try_into().unwrap())
        } else {
            let mut b = [0u8; 8];
            for (i, x) in b.iter_mut().enumerate() { *x = *self.d.get(byte + i).unwrap_or(&0); }
            u64::from_be_bytes(b)
        };
        ((v << sh) >> 32) as u32
    }
    /// n ≤ 32 bits, without consuming them.
    #[inline]
    pub fn peek(&self, n: u32) -> u32 { if n == 0 { 0 } else { self.word() >> (32 - n) } }
    /// n ≤ 32 bits.
    #[inline]
    pub fn get(&mut self, n: u32) -> u32 { let v = self.peek(n); self.pos += n as usize; v }
    #[inline]
    pub fn bit(&mut self) -> bool { self.get(1) != 0 }
    #[inline]
    pub fn skip(&mut self, n: usize) { self.pos += n; }
    pub fn align(&mut self) { self.pos = (self.pos + 7) & !7; }
    /// Moves to an absolute bit position.
    pub fn seek(&mut self, pos: usize) { self.pos = pos; }
}

/// One entry of a lookup level: a symbol (len > 0 bits used here), a sub-table (len < 0: −bits, sym = its start)
/// or an invalid code (len 0).
#[derive(Clone, Copy, Default)]
struct Entry { sym: i32, len: i8 }

/// A Huffman decoder: multi-level lookup tables built from (code, length, symbol).
pub struct Vlc { bits: u32, tab: Vec<Entry> }

impl Vlc {
    /// From explicit codes.
    pub fn new(codes: &[(u32, u8, i32)], bits: u32) -> Vlc {
        let mut v = Vlc { bits, tab: Vec::new() };
        let all: Vec<(u32, u8, i32)> = codes.iter().copied().filter(|c| c.1 > 0).collect();
        v.build(&all, bits);
        v
    }
    /// From (symbol, length) pairs in code order (codes assigned consecutively, as the tables give them).
    pub fn from_lengths(pairs: &[(i32, u8)], bits: u32) -> Vlc {
        let mut code: u64 = 0;
        let mut codes = Vec::with_capacity(pairs.len());
        for &(sym, len) in pairs {
            codes.push(((code >> (32 - len as u64)) as u32, len, sym));
            code += 1u64 << (32 - len as u64);
        }
        Vlc::new(&codes, bits)
    }
    /// Builds one level from codes given relative to this level (their top bits index it); returns its start.
    fn build(&mut self, codes: &[(u32, u8, i32)], bits: u32) -> usize {
        let start = self.tab.len();
        self.tab.resize(start + (1usize << bits), Entry::default());
        let mut long: Vec<(u32, u32)> = Vec::new(); // (prefix, max remaining length)
        for &(code, len, sym) in codes {
            let len = len as u32;
            if len <= bits {
                let first = (code << (bits - len)) as usize;
                for i in first..first + (1usize << (bits - len)) { self.tab[start + i] = Entry { sym, len: len as i8 }; }
            } else {
                let prefix = code >> (len - bits);
                match long.iter_mut().find(|l| l.0 == prefix) {
                    Some(l) => l.1 = l.1.max(len - bits),
                    None => long.push((prefix, len - bits)),
                }
            }
        }
        for (prefix, rem) in long {
            let sub_bits = rem.min(bits.max(6));
            let sub: Vec<(u32, u8, i32)> = codes.iter().filter(|c| c.1 as u32 > bits && c.0 >> (c.1 as u32 - bits) == prefix)
                .map(|&(code, len, sym)| (code & ((1u32 << (len as u32 - bits)) - 1), (len as u32 - bits) as u8, sym)).collect();
            let at = self.build(&sub, sub_bits);
            self.tab[start + prefix as usize] = Entry { sym: at as i32, len: -(sub_bits as i8) };
        }
        start
    }
    /// The next symbol; None for a code the table doesn't have.
    #[inline]
    pub fn read(&self, b: &mut Bits) -> Option<i32> {
        let mut base = 0usize;
        let mut n = self.bits;
        loop {
            let e = self.tab[base + b.peek(n) as usize];
            if e.len > 0 { b.skip(e.len as usize); return Some(e.sym); }
            if e.len == 0 { return None; }
            b.skip(n as usize);
            base = e.sym as usize;
            n = (-e.len) as u32;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reads_bits() {
        let d = [0b1010_1100u8, 0xFF, 0x01];
        let mut b = Bits::new(&d);
        assert_eq!(b.get(1), 1);
        assert_eq!(b.get(3), 0b010);
        assert_eq!(b.get(8), 0b1100_1111);
        assert_eq!(b.get(12), 0xF01);
        assert!(!b.over());
        assert_eq!(b.get(5), 0);
        assert!(b.over());
    }
    #[test]
    fn vlc_long_codes() {
        // a prefix code with lengths 1..20
        let mut pairs = Vec::new();
        for i in 0..20 { pairs.push((i as i32, (i + 1) as u8)); }
        pairs.push((99, 20));
        let v = Vlc::from_lengths(&pairs, 6);
        // code for symbol 12: twelve 1s then a 0 (13 bits)
        let d = [0xFF, 0xF0, 0, 0];
        let mut b = Bits::new(&d);
        assert_eq!(v.read(&mut b), Some(12));
        assert_eq!(b.pos(), 13);
    }
}
