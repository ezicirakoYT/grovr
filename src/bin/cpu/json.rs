//! Just enough JSON to read the answers of the web services Grovr asks (iTunes, Deezer, MusicBrainz).
#[derive(Debug, PartialEq)]
pub enum J { Null, Bool(bool), Num(f64), Str(String), Arr(Vec<J>), Obj(Vec<(String, J)>) }
static NULL: J = J::Null;

impl J {
    /// A member of an object (Null when there's none, or this isn't an object).
    pub fn get(&self, k: &str) -> &J { match self { J::Obj(v) => v.iter().find(|x| x.0 == k).map_or(&NULL, |x| &x.1), _ => &NULL } }
    pub fn arr(&self) -> &[J] { match self { J::Arr(v) => v, _ => &[] } }
    pub fn str(&self) -> Option<&str> { match self { J::Str(s) => Some(s), _ => None } }
}

pub fn parse(s: &[u8]) -> Option<J> {
    let mut i = 0;
    let v = value(s, &mut i, 0)?;
    ws(s, &mut i);
    (i == s.len()).then_some(v)
}
fn ws(b: &[u8], i: &mut usize) { while b.get(*i).is_some_and(|c| c.is_ascii_whitespace()) { *i += 1; } }
fn value(b: &[u8], i: &mut usize, depth: u32) -> Option<J> {
    if depth > 64 { return None; }
    ws(b, i);
    match *b.get(*i)? {
        b'{' => {
            *i += 1;
            let mut v = Vec::new();
            ws(b, i);
            if b.get(*i) == Some(&b'}') { *i += 1; return Some(J::Obj(v)); }
            loop {
                ws(b, i);
                let k = string(b, i)?;
                ws(b, i);
                if b.get(*i) != Some(&b':') { return None; }
                *i += 1;
                v.push((k, value(b, i, depth + 1)?));
                ws(b, i);
                match *b.get(*i)? { b',' => *i += 1, b'}' => { *i += 1; return Some(J::Obj(v)); } _ => return None }
            }
        }
        b'[' => {
            *i += 1;
            let mut v = Vec::new();
            ws(b, i);
            if b.get(*i) == Some(&b']') { *i += 1; return Some(J::Arr(v)); }
            loop {
                v.push(value(b, i, depth + 1)?);
                ws(b, i);
                match *b.get(*i)? { b',' => *i += 1, b']' => { *i += 1; return Some(J::Arr(v)); } _ => return None }
            }
        }
        b'"' => string(b, i).map(J::Str),
        _ => {
            for (w, v) in [(&b"true"[..], J::Bool(true)), (b"false", J::Bool(false)), (b"null", J::Null)] {
                if b[*i..].starts_with(w) { *i += w.len(); return Some(v); }
            }
            let s = *i;
            while b.get(*i).is_some_and(|c| matches!(c, b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')) { *i += 1; }
            std::str::from_utf8(&b[s..*i]).ok()?.parse().ok().map(J::Num)
        }
    }
}
fn string(b: &[u8], i: &mut usize) -> Option<String> {
    if b.get(*i) != Some(&b'"') { return None; }
    *i += 1;
    let mut out: Vec<u8> = Vec::new();
    let hex = |b: &[u8], at: usize| -> Option<u32> { u32::from_str_radix(std::str::from_utf8(b.get(at..at + 4)?).ok()?, 16).ok() };
    loop {
        match *b.get(*i)? {
            b'"' => { *i += 1; return String::from_utf8(out).ok(); }
            b'\\' => {
                let e = *b.get(*i + 1)?;
                *i += 2;
                let c = match e {
                    b'n' => '\n', b't' => '\t', b'r' => '\r', b'b' => '\u{8}', b'f' => '\u{c}',
                    b'u' => {
                        let mut u = hex(b, *i)?;
                        *i += 4;
                        // a surrogate pair: the second half follows as its own \u
                        if (0xd800..0xdc00).contains(&u) && b.get(*i) == Some(&b'\\') && b.get(*i + 1) == Some(&b'u') {
                            if let Some(lo) = hex(b, *i + 2).filter(|l| (0xdc00..0xe000).contains(l)) { u = 0x10000 + ((u - 0xd800) << 10) + (lo - 0xdc00); *i += 6; }
                        }
                        char::from_u32(u).unwrap_or('\u{fffd}')
                    }
                    c => c as char,
                };
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
            c => { out.push(c); *i += 1; }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reads() {
        let j = parse(br#"{"results":[{"name":"Caf\u00e9 \"x\"","n":-1.5e2,"ok":true,"none":null,"emoji":"\ud83c\udfb5"},[]],"e":{}}"#).unwrap();
        let r = &j.get("results").arr()[0];
        assert_eq!(r.get("name").str(), Some("Café \"x\""));
        assert_eq!(r.get("n"), &J::Num(-150.0));
        assert_eq!(r.get("ok"), &J::Bool(true));
        assert_eq!(r.get("emoji").str(), Some("🎵"));
        assert_eq!(r.get("missing"), &J::Null);
        assert!(j.get("results").arr()[1].arr().is_empty());
        assert!(parse(b"{\"a\":1,}").is_none());
        assert!(parse(b"[1] x").is_none());
    }
}
