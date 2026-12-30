//! Shared OAuth 2.0 helpers: RFC 3986 percent-encoding, query parsing,
//! RFC 6234 SHA-256 / PKCE S256 challenge generation, and a localhost/loopback
//! HTTP callback listener for browser sign-in flows.

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use std::io::{Read, Write};
use std::net::{Ipv6Addr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// URL encoding / query parsing
// ---------------------------------------------------------------------------

/// Unreserved-only percent encoding (RFC 3986), suitable for OAuth parameters.
pub fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        let keep = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~');
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(v) => {
                        out.push(v);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parses the query part of a request target (e.g. `/?code=...&state=...`).
pub fn parse_query(target: &str) -> Vec<(String, String)> {
    let Some((_, query)) = target.split_once('?') else {
        return Vec::new();
    };
    query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((k, v)) => (url_decode(k), url_decode(v)),
            None => (url_decode(pair), String::new()),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// PKCE (RFC 7636 S256) + random tokens
// ---------------------------------------------------------------------------

/// Random URL-safe ASCII token (alphabet of RFC 3986 unreserved characters).
pub fn random_token(len: usize) -> Result<String> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~";
    let mut bytes = vec![0u8; len];
    getrandom::fill(&mut bytes).map_err(|e| anyhow!("no system randomness available: {e}"))?;
    Ok(bytes
        .iter()
        .map(|b| ALPHABET[*b as usize % ALPHABET.len()] as char)
        .collect())
}

/// Standard RFC 6234 SHA-256 digest.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    #[rustfmt::skip]
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Computes `BASE64URL-NOPAD(SHA256(verifier))` for PKCE `S256`.
pub fn pkce_s256(verifier: &str) -> String {
    let digest = sha256(verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

// ---------------------------------------------------------------------------
// Loopback HTTP callback server
// ---------------------------------------------------------------------------

pub struct LoopbackServer {
    listeners: Vec<TcpListener>,
    pub port: u16,
}

impl LoopbackServer {
    /// Binds an ephemeral loopback port on `127.0.0.1` (and `[::1]` on the same
    /// port when available so `http://localhost:<port>` works regardless of IPv4/IPv6).
    pub fn bind(bind_ipv6_too: bool) -> Result<Self> {
        let v4 = TcpListener::bind(("127.0.0.1", 0))
            .context("opening a local port for browser sign-in")?;
        let port = v4.local_addr()?.port();
        v4.set_nonblocking(true)?;
        let mut listeners = vec![v4];
        if bind_ipv6_too {
            if let Ok(v6) = TcpListener::bind((Ipv6Addr::LOCALHOST, port)) {
                let _ = v6.set_nonblocking(true);
                listeners.push(v6);
            }
        }
        Ok(Self { listeners, port })
    }

    /// Waits for the OAuth redirect callback and returns the authorization `code`.
    pub fn wait_for_code(
        &self,
        expected_state: &str,
        provider_label: &str,
        cancel: &AtomicBool,
        timeout: Duration,
    ) -> Result<String> {
        let deadline = Instant::now() + timeout;
        loop {
            if cancel.load(Ordering::Relaxed) {
                bail!("{provider_label} sign-in was cancelled");
            }
            if Instant::now() > deadline {
                bail!("timed out waiting for {provider_label} sign-in in the browser");
            }
            for listener in &self.listeners {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let target = read_request_target(&mut stream);
                        if !target.starts_with("/?") {
                            // Browsers also request /favicon.ico etc.; ignore them.
                            write_http(&mut stream, "404 Not Found", &page("Ferrum", "Nothing here."));
                            continue;
                        }
                        let params = parse_query(&target);
                        let get = |k: &str| {
                            params
                                .iter()
                                .find(|(a, _)| a == k)
                                .map(|(_, v)| v.clone())
                        };
                        if get("state").as_deref() != Some(expected_state) {
                            write_http(
                                &mut stream,
                                "400 Bad Request",
                                &page(
                                    "Ferrum",
                                    "Sign-in response did not match this request. Close this tab and try again from Ferrum.",
                                ),
                            );
                            bail!("{provider_label} sign-in response had an unexpected state parameter");
                        }
                        if let Some(err) = get("error") {
                            let desc = get("error_description").unwrap_or_default();
                            let detail = if desc.is_empty() {
                                err.clone()
                            } else {
                                format!("{err}: {desc}")
                            };
                            write_http(
                                &mut stream,
                                "200 OK",
                                &page(
                                    &format!("Ferrum — {provider_label} sign-in failed"),
                                    &html_escape(&format!("Sign-in could not complete ({detail}). You can close this tab.")),
                                ),
                            );
                            bail!("{provider_label} sign-in failed ({detail})");
                        }
                        let Some(code) = get("code").filter(|c| !c.is_empty()) else {
                            write_http(
                                &mut stream,
                                "400 Bad Request",
                                &page("Ferrum", "Missing authorization code."),
                            );
                            bail!("{provider_label} sign-in did not return an authorization code");
                        };
                        write_http(
                            &mut stream,
                            "200 OK",
                            &page(
                                &format!("Ferrum — {provider_label} sign-in received"),
                                "You can close this tab and return to Ferrum.",
                            ),
                        );
                        return Ok(code);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
                    Err(e) => {
                        return Err(e).with_context(|| format!("waiting for {provider_label} sign-in"))
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(80));
        }
    }
}

/// Reads the HTTP request headers and returns the request target (`/?code=...`).
fn read_request_target(stream: &mut TcpStream) -> String {
    // Windows and macOS give an accepted socket the listener's non-blocking mode.
    // Without this, a request that has not arrived yet reads as empty.
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut buf = [0u8; 8192];
    let mut len = 0;
    while len < buf.len() {
        match stream.read(&mut buf[len..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => len += n,
        }
        if buf[..len].windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    String::from_utf8_lossy(&buf[..len])
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("/")
        .to_string()
}

fn write_http(stream: &mut impl Write, status: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn page(title: &str, message: &str) -> String {
    format!(
        "<!doctype html><meta charset=\"utf-8\"><title>{title}</title><body style=\"font-family:Segoe UI,sans-serif;background:#121418;color:#d7dce5;text-align:center;padding-top:80px\"><h2>{title}</h2><p>{message}</p></body>"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_request_on_a_nonblocking_socket_is_still_read() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let client = std::thread::spawn(move || {
            let mut c = TcpStream::connect(addr).unwrap();
            std::thread::sleep(Duration::from_millis(200));
            c.write_all(b"GET /?code=abc&state=s HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
            c
        });
        let (mut stream, _) = listener.accept().unwrap();
        // Simulate what Windows does to accepted sockets.
        stream.set_nonblocking(true).unwrap();
        assert_eq!(read_request_target(&mut stream), "/?code=abc&state=s");
        drop(client.join().unwrap());
    }

    #[test]
    fn percent_encoding_roundtrips() {
        let raw = "http://127.0.0.1:8123/ and more?x=1&y=a b+c~-_.";
        let enc = url_encode(raw);
        assert!(!enc.contains(' ') && !enc.contains('/') && !enc.contains('&'));
        assert_eq!(url_decode(&enc), raw);
        assert_eq!(url_decode("a+b%20c"), "a b c");
        assert_eq!(url_decode("100%"), "100%");
    }

    #[test]
    fn query_parsing_reads_code_and_state() {
        let params = parse_query("/?state=abc%2D1&code=4%2F0Abc&scope=openid+email&authuser=0");
        let get = |k: &str| params.iter().find(|(a, _)| a == k).map(|(_, v)| v.as_str());
        assert_eq!(get("state"), Some("abc-1"));
        assert_eq!(get("code"), Some("4/0Abc"));
        assert_eq!(get("scope"), Some("openid email"));
        assert_eq!(get("authuser"), Some("0"));
        assert!(get("missing").is_none());
    }

    #[test]
    fn random_tokens_are_url_safe_and_unique() {
        let a = random_token(64).unwrap();
        let b = random_token(64).unwrap();
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
        assert!(a.bytes().all(|c| c.is_ascii_alphanumeric() || b"-._~".contains(&c)));
    }

    #[test]
    fn sha256_matches_nist_vectors() {
        assert_eq!(
            hex::encode(sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex::encode(sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn pkce_s256_matches_rfc_7636_appendix_b() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(pkce_s256(verifier), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }
}
