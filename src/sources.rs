//! Search sources: the result row, magnet links, and the plumbing every site shares.

use serde::Serialize;

/// One torrent as a source reports it. Field order is the JSON key order.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TorrentResult {
    pub info_hash: String,
    pub name: String,
    pub size_bytes: u64,
    pub seeders: u64,
    pub leechers: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub num_files: Option<u64>,
    pub source: &'static str,
    pub magnet: String,
    /// Unix seconds, possibly fractional.
    #[serde(skip_serializing_if = "Option::is_none", serialize_with = "js_number")]
    pub added: Option<f64>,
}

impl TorrentResult {
    /// A row with a built magnet and no health or size yet.
    pub fn new(source: &'static str, info_hash: String, name: String) -> Self {
        TorrentResult {
            magnet: build_magnet(&info_hash, &name),
            info_hash,
            name,
            size_bytes: 0,
            seeders: 0,
            leechers: 0,
            num_files: None,
            source,
            added: None,
        }
    }
}

// JSON.stringify prints 1700000000, not 1700000000.0.
fn js_number<S: serde::Serializer>(v: &Option<f64>, s: S) -> Result<S::Ok, S::Error> {
    match *v {
        Some(x) if x.fract() == 0.0 && x.abs() < 9e15 => s.serialize_i64(x as i64),
        Some(x) => s.serialize_f64(x),
        None => s.serialize_none(),
    }
}

// ---------------------------------------------------------------- encoding

/// encodeURIComponent: space becomes %20.
pub fn euri(s: &str) -> String {
    encode(s, b"-_.!~*'()", false)
}

/// What URLSearchParams builds: `a=1&b=x+y`. Some sites get this, some get euri.
pub fn query(pairs: &[(&str, &str)]) -> String {
    let form = |s: &str| encode(s, b"*-._", true);
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", form(k), form(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn encode(s: &str, keep: &[u8], plus: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || keep.contains(&b) {
            out.push(b as char);
        } else if plus && b == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn form_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => match (hex(b[i + 1]), hex(b[i + 2])) {
                (Some(h), Some(l)) => {
                    out.push((h * 16 + l) as u8);
                    i += 2;
                }
                _ => out.push(b'%'),
            },
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Every value of `key` in a URL's query string, form-decoded.
fn params(url: &str, key: &str) -> Vec<String> {
    let q = url.split_once('?').map_or("", |(_, q)| q);
    let q = q.split('#').next().unwrap_or("");
    q.split('&')
        .filter_map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (form_decode(k) == key).then(|| form_decode(v))
        })
        .collect()
}

// ---------------------------------------------------------------- magnet

pub const TRACKERS: [&str; 11] = [
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.demonii.com:1337/announce",
    "udp://tracker.openbittorrent.com:6969/announce",
    "udp://tracker.torrent.eu.org:451/announce",
    "udp://exodus.desync.com:6969/announce",
    "udp://open.stealth.si:80/announce",
    "udp://tracker.dler.org:6969/announce",
    "http://tracker.opentrackr.org:1337/announce",
    "http://tracker.openbittorrent.com:80/announce",
    "http://tracker.dler.org:6969/announce",
    "https://tracker.tamersunion.org:443/announce",
];

pub fn build_magnet(info_hash: &str, name: &str) -> String {
    let mut m = format!("magnet:?xt=urn:btih:{info_hash}&dn={}", euri(name));
    for t in TRACKERS {
        m.push_str("&tr=");
        m.push_str(&euri(t));
    }
    m
}

fn is_magnet(s: &str) -> bool {
    s.get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("magnet:?"))
}

/// The first `xt=urn:btih:` hash: 40 hex or 32 base32, as written.
fn btih(s: &str) -> Option<&str> {
    let lower = s.to_ascii_lowercase();
    let mut from = 0;
    while let Some(i) = lower[from..].find("xt=urn:btih:") {
        let start = from + i + 12;
        let rest = &lower.as_bytes()[start..];
        let run = |n: usize, ok: fn(&u8) -> bool| rest.len() >= n && rest[..n].iter().all(ok);
        if run(40, u8::is_ascii_hexdigit) {
            return Some(&s[start..start + 40]);
        }
        if run(32, |c| matches!(c, b'a'..=b'z' | b'2'..=b'7')) {
            return Some(&s[start..start + 32]);
        }
        from = start;
    }
    None
}

fn base32_to_hex(b32: &str) -> Option<String> {
    let (mut bits, mut n, mut hex) = (0u32, 0, String::new());
    for c in b32.bytes() {
        let v = match c.to_ascii_uppercase() {
            c @ b'A'..=b'Z' => c - b'A',
            c @ b'2'..=b'7' => c - b'2' + 26,
            _ => return None,
        };
        bits = (bits << 5) | v as u32;
        n += 5;
        if n >= 8 {
            n -= 8;
            hex.push_str(&format!("{:02x}", (bits >> n) & 0xff));
            bits &= (1 << n) - 1;
        }
    }
    (hex.len() == 40).then_some(hex)
}

/// Lowercase hex; a 32-char base32 hash is decoded to hex when it can be.
pub fn normalize_info_hash(raw: &str) -> String {
    if raw.len() == 32 {
        if let Some(hex) = base32_to_hex(raw) {
            return hex;
        }
    }
    raw.to_lowercase()
}

/// (info hash, display name) of a magnet link; the name falls back to the hash.
pub fn parse_magnet(input: &str) -> Option<(String, String)> {
    let s = input.trim();
    if !is_magnet(s) {
        return None;
    }
    let hash = normalize_info_hash(btih(s)?);
    let name = params(s, "dn").into_iter().next().filter(|n| !n.is_empty());
    Some((hash.clone(), name.unwrap_or(hash)))
}

fn trackers_of(magnet: &str) -> Option<Vec<String>> {
    let s = magnet.trim();
    is_magnet(s).then(|| {
        params(s, "tr")
            .into_iter()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect()
    })
}

/// `primary` plus the trackers of `others` it lacks; byte-for-byte unchanged if none.
pub fn merge_magnet_trackers(primary: &str, others: &[&str]) -> String {
    let Some(mut seen) = trackers_of(primary) else {
        return primary.to_string();
    };
    let mut out = primary.trim().to_string();
    for t in others
        .iter()
        .flat_map(|o| trackers_of(o).unwrap_or_default())
    {
        if !seen.contains(&t) {
            out.push_str("&tr=");
            out.push_str(&euri(&t));
            seen.push(t);
        }
    }
    if out.len() == primary.trim().len() {
        primary.to_string()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magnet() {
        let m = build_magnet("abc123", "My Movie 2024");
        assert!(m.starts_with("magnet:?xt=urn:btih:abc123&dn=My%20Movie%202024&tr="));
        assert!(m.contains("&tr=udp%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce"));
        assert_eq!(m.matches("&tr=").count(), TRACKERS.len());

        assert_eq!(
            normalize_info_hash("MFRGGZDFMZTWQ2LKNNWG23TPOBYXE43U"),
            "6162636465666768696a6b6c6d6e6f7071727374"
        );
        let hash = "abcdef0123456789abcdef0123456789abcdef01";
        let parsed = parse_magnet(&format!("magnet:?xt=urn:btih:{hash}&dn=Cool+Movie"));
        assert_eq!(parsed, Some((hash.into(), "Cool Movie".into())));
        assert_eq!(
            parse_magnet(&format!("prefix magnet:?xt=urn:btih:{hash}")),
            None
        );
        assert_eq!(parse_magnet("magnet:?xt=urn:btih:tooshort"), None);
        assert_eq!(
            parse_magnet(&format!("magnet:?xt=urn:btih:{hash}"))
                .unwrap()
                .1,
            hash
        );

        let a = format!("magnet:?xt=urn:btih:{hash}&tr=udp%3A%2F%2Fa");
        let b = format!("magnet:?xt=urn:btih:{hash}&tr=udp://a&tr=udp%3A%2F%2Fb");
        assert_eq!(merge_magnet_trackers(&a, &[&a]), a);
        assert_eq!(
            merge_magnet_trackers(&a, &[&b]),
            format!("{a}&tr=udp%3A%2F%2Fb")
        );
        assert_eq!(merge_magnet_trackers("not a magnet", &[&b]), "not a magnet");
    }

    #[test]
    fn encoding() {
        assert_eq!(euri("tom & jerry's (x)"), "tom%20%26%20jerry's%20(x)");
        assert_eq!(
            query(&[("q", "dune part two"), ("c", "0_0")]),
            "q=dune+part+two&c=0_0"
        );
    }
}
