//! HTTPS GETs with Windows' own HTTP client (its proxy settings and certificates), for the few things Grovr fetches:
//! the cover Discord shows, and covers found online.
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Networking::WinHttp::*;

/// Who's asking, the way MusicBrainz wants every client to say it: a name, a version, and where to find it.
pub const AGENT: &str = concat!("Grovr/", env!("CARGO_PKG_VERSION"), " ( https://github.com/ezicirakoYT/grovr )");

/// GETs an https:// address (redirects followed): its body when the answer is 200 OK and at most `max` bytes.
pub fn get(url: &str, max: usize) -> Option<Vec<u8>> {
    let rest = url.strip_prefix("https://")?;
    let (host, path) = match rest.find('/') { Some(i) => (&rest[..i], &rest[i..]), None => (rest, "/") };
    unsafe {
        let s = WinHttpOpen(&HSTRING::from(AGENT), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, PCWSTR::null(), PCWSTR::null(), 0);
        if s.is_null() { return None; }
        let _ = WinHttpSetTimeouts(s, 8000, 8000, 8000, 15000);
        let c = WinHttpConnect(s, &HSTRING::from(host), INTERNET_DEFAULT_HTTPS_PORT, 0);
        let r = if c.is_null() { std::ptr::null_mut() } else { WinHttpOpenRequest(c, &HSTRING::from("GET"), &HSTRING::from(path), PCWSTR::null(), PCWSTR::null(), std::ptr::null(), WINHTTP_FLAG_SECURE) };
        let mut out = Vec::new();
        let ok = !r.is_null() && WinHttpSendRequest(r, None, None, 0, 0, 0).is_ok() && WinHttpReceiveResponse(r, std::ptr::null_mut()).is_ok() && {
            let (mut code, mut len) = (0u32, 4u32);
            WinHttpQueryHeaders(r, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, PCWSTR::null(), Some(&mut code as *mut u32 as *mut _), &mut len, std::ptr::null_mut()).is_ok() && code == 200
        } && {
            let mut buf = vec![0u8; 65536];
            loop {
                let mut got = 0u32;
                if WinHttpReadData(r, buf.as_mut_ptr() as *mut _, buf.len() as u32, &mut got).is_err() { break false; }
                if got == 0 { break true; }
                out.extend_from_slice(&buf[..got as usize]);
                if out.len() > max { break false; }
            }
        };
        for h in [r, c, s] { if !h.is_null() { let _ = WinHttpCloseHandle(h); } }
        ok.then_some(out)
    }
}

/// Text for a query string: letters, digits and - _ . ~ as they are, everything else (UTF-8) as %XX.
pub fn enc(s: &str) -> String {
    s.bytes().map(|b| match b { b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(), b => format!("%{b:02X}") }).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn enc() { assert_eq!(super::enc("Toby Fox: Ch. 5 & ü"), "Toby%20Fox%3A%20Ch.%205%20%26%20%C3%BC"); }
}
