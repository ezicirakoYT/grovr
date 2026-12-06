//! The entropy layer of an OptimFROG block: a carry-less byte-oriented range decoder (32-bit low/range, the
//! renormalising threshold 2^23, each new byte split 1+7 bits across the low word), plus the adaptive frequency
//! model the residual coder and the sparse-value stage use.

/// Range decoder over one block's compressed bytes. Running past the end feeds zero bytes and sets `over`.
pub struct Rc {
    data: Vec<u8>,
    pos: usize,
    low: u32,
    range: u32,
    help: u32,
    last: u8,
    pub over: bool,
}

impl Rc {
    /// `data` starts at the coder's leading byte (which carries nothing).
    pub fn new(data: Vec<u8>) -> Self {
        let mut rc = Rc { data, pos: 0, low: 0, range: 0x80, help: 0, last: 0, over: false };
        rc.byte();
        let b = rc.byte();
        rc.last = b;
        rc.low = (b >> 1) as u32;
        rc
    }

    fn byte(&mut self) -> u8 {
        match self.data.get(self.pos) {
            Some(&b) => { self.pos += 1; b }
            None => { self.over = true; 0 }
        }
    }

    fn norm(&mut self) {
        while self.range <= 1 << 23 {
            let b = self.byte();
            self.low = (self.low << 8) | (((self.last & 1) as u32) << 7) | (b >> 1) as u32;
            self.last = b;
            self.range <<= 8;
            if self.range == 0 { self.range = 1 << 24; self.over = true; }
        }
    }

    /// Takes the symbol `tmp` (of `n` equally likely, or out of the totals of a model) once `help` is known.
    fn take(&mut self, tmp: u32, freq: u32, last: bool) {
        self.low = self.low.wrapping_sub(self.help.wrapping_mul(tmp));
        if last { self.range = self.range.wrapping_sub(self.help.wrapping_mul(tmp)); } else { self.range = self.help.wrapping_mul(freq); }
    }

    /// A uniform value in 0 .. 2^bits (bits ≤ 16).
    pub fn shift(&mut self, bits: u32) -> u32 {
        self.norm();
        self.help = (self.range >> bits).max(1);
        let n = 1u32 << bits;
        let t = (self.low / self.help).min(n - 1);
        self.take(t, 1, t + 1 >= n);
        t
    }

    /// A uniform value in 0 .. n.
    pub fn uniform(&mut self, n: u32) -> u32 {
        let n = n.max(1);
        self.norm();
        self.help = (self.range / n).max(1);
        let t = (self.low / self.help).min(n - 1);
        self.take(t, 1, t + 1 >= n);
        t
    }

    /// `bits` raw bits, least significant 12-bit group first.
    pub fn bits(&mut self, bits: u32) -> u32 {
        let (mut v, mut sh, mut left) = (0u32, 0u32, bits);
        while left > 12 {
            v |= self.shift(12) << sh;
            sh += 12;
            left -= 12;
        }
        if left > 0 { v |= self.shift(left).wrapping_shl(sh); }
        v
    }

    /// `bits` raw bits read as a two's complement number.
    pub fn signed(&mut self, bits: u32) -> i32 {
        let s = 32 - bits.min(32);
        ((self.bits(bits) << s) as i32) >> s
    }

    /// One even-odds decision.
    pub fn half(&mut self) -> bool {
        self.norm();
        self.help = self.range >> 1;
        if self.low >= self.help {
            self.low -= self.help;
            self.range -= self.help;
            true
        } else {
            self.range = self.help;
            false
        }
    }

    pub fn u8(&mut self) -> u32 { self.shift(8) }
    pub fn u16(&mut self) -> u32 { let a = self.shift(8); a | self.shift(8) << 8 }
    pub fn u32(&mut self) -> u32 { let a = self.u16(); a | self.u16() << 16 }

    /// A symbol of an adaptive model.
    pub fn sym(&mut self, m: &mut Model) -> u32 {
        self.norm();
        let total = m.total.max(1);
        self.help = (self.range / total).max(1);
        let target = (self.low / self.help).min(total - 1);
        let (mut node, mut cum) = (1usize, 0u32);
        while node < m.size {
            let c = cum.wrapping_add(m.tree[node]);
            if target < c { m.tree[node] += 2; node *= 2; } else { cum = c; node = 2 * node + 1; }
        }
        let f = m.tree[node];
        self.low = self.low.wrapping_sub(self.help.wrapping_mul(cum));
        if f.wrapping_add(cum) < total { self.range = self.help.wrapping_mul(f); } else { self.range = self.range.wrapping_sub(self.help.wrapping_mul(cum)); }
        m.tree[node] += 2;
        m.total += 2;
        if m.total >= m.limit { m.rescale(); }
        (node - m.size) as u32
    }
}

/// An adaptive frequency table over `n` symbols kept as a binary tree: an inner node holds the count of its left
/// subtree, the leaves (at `size` ..) the symbol counts. Every seen symbol gains 2; past `limit` all counts halve.
pub struct Model {
    tree: Vec<u32>,
    n: usize,
    size: usize,
    total: u32,
    limit: u32,
}

impl Model {
    pub fn new(n: usize, limit: u32) -> Model {
        let mut size = 1usize << (usize::BITS - 1 - n.max(1).leading_zeros());
        if size < n { size *= 2; }
        let mut m = Model { tree: vec![0; 2 * size], n, size, total: n as u32, limit };
        for i in 0..n { m.tree[size + i] = 1; }
        m.sums();
        m
    }

    fn sum(&mut self, i: usize) -> u32 {
        if i >= self.size { return self.tree[i]; }
        let l = self.sum(2 * i);
        let r = self.sum(2 * i + 1);
        self.tree[i] = l;
        l.wrapping_add(r)
    }

    fn sums(&mut self) {
        if self.size > 1 {
            let l = self.sum(2);
            self.sum(3);
            self.tree[1] = l;
        }
    }

    fn rescale(&mut self) {
        self.total = 0;
        for i in 0..self.n {
            let f = &mut self.tree[self.size + i];
            *f = ((*f).wrapping_sub(1) >> 1) + 1;
            self.total = self.total.wrapping_add(*f);
        }
        self.sums();
    }
}

/// floor(log2(x)) for x ≥ 1 (0 for 0), as the format's bit-length helper computes it.
pub fn log2(x: u32) -> u32 { if x == 0 { 0 } else { 31 - x.leading_zeros() } }

/// x87/SSE conversions the decoder's arithmetic depends on.
/// cvtsd2si: round half to even; NaN or out of range gives i32::MIN.
pub fn cvt(x: f64) -> i32 {
    let r = x.round_ties_even();
    if r >= -2147483648.0 && r < 2147483648.0 { r as i32 } else { i32::MIN }
}
/// cvttsd2si to 64 bits: truncation; NaN or out of range gives i64::MIN.
pub fn cvtt64(x: f64) -> i64 {
    if x >= -9223372036854775808.0 && x < 9223372036854775808.0 { x as i64 } else { i64::MIN }
}
