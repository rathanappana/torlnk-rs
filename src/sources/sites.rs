//! One fetch and one pure parser per site. The parsers are what the tests pin.

use super::{HttpError, TorrentResult, euri, fetch_json, query};
use serde_json::Value;

type Found = Result<Vec<TorrentResult>, HttpError>;

/// JS `Number(x) || 0` for a JSON number or numeric string.
fn num(v: Option<&Value>) -> f64 {
    let n = match v {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) if s.trim().is_empty() => Some(0.0),
        Some(Value::String(s)) => s.trim().parse().ok(),
        _ => None,
    };
    n.filter(|n| n.is_finite()).unwrap_or(0.0)
}

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn list<'a>(v: Option<&'a Value>) -> impl Iterator<Item = &'a Value> {
    v.and_then(Value::as_array).into_iter().flatten()
}

// ---------------------------------------------------------------- YTS

const YTS_HOSTS: [&str; 3] = ["yts.mx", "yts.am", "yts.rs"];

pub async fn yts(q: &str) -> Found {
    let params = if q.is_empty() {
        query(&[("limit", "50"), ("sort_by", "date_added")])
    } else {
        query(&[("limit", "50"), ("query_term", q)])
    };
    let mut last = None;
    for host in YTS_HOSTS {
        let url = format!("https://{host}/api/v2/list_movies.json?{params}");
        match fetch_json(&url, 1, "YTS", false).await {
            Ok(v) => return Ok(yts_parse(&v)),
            Err(e) => last = Some(e),
        }
    }
    Err(last.expect("YTS has hosts"))
}

fn yts_parse(v: &Value) -> Vec<TorrentResult> {
    let mut out = vec![];
    for m in list(v.pointer("/data/movies")) {
        let base = [text(m, "title_long"), text(m, "title")]
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or("Unknown");
        for t in list(m.get("torrents")) {
            let hash = text(t, "hash").to_lowercase();
            if hash.is_empty() {
                continue;
            }
            let tag = [text(t, "quality"), text(t, "type")]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            let name = if tag.is_empty() {
                base.to_string()
            } else {
                format!("{base} [{tag}]")
            };
            out.push(TorrentResult {
                size_bytes: num(t.get("size_bytes")) as u64,
                seeders: num(t.get("seeds")) as u64,
                leechers: num(t.get("peers")) as u64,
                added: m.get("date_uploaded_unix").and_then(Value::as_f64),
                ..TorrentResult::new("yts", hash, name)
            });
        }
    }
    out
}

// ---------------------------------------------------------------- The Pirate Bay

const APIBAY: &str = "https://apibay.org";
pub const TPB_MOVIE_CATS: &[u32] = &[201, 202, 207, 209];
pub const TPB_TV_CATS: &[u32] = &[205, 208];

/// `top` is the precompiled top-100 list shown for an empty query.
pub async fn tpb(q: &str, source: &'static str, cats: &[u32], top: u32) -> Found {
    let get = |url: String| async move { fetch_json(&url, 1, "Pirate Bay", false).await };
    if q.is_empty() {
        let v = get(format!("{APIBAY}/precompiled/data_top100_{top}.json")).await?;
        return Ok(tpb_parse(&v, source, None));
    }
    let url = format!("{APIBAY}/q.php?q={}", euri(q));
    let mut v = get(url.clone()).await?;
    // apibay sometimes answers a lone "no results" row for a query that has
    // results; asking again across all categories gets them.
    if tpb_sentinel(&v) {
        v = get(format!("{url}&cat=0")).await?;
    }
    Ok(tpb_parse(&v, source, Some(cats)))
}

fn tpb_sentinel(v: &Value) -> bool {
    matches!(v.as_array().map(Vec::as_slice), Some([one]) if text(one, "id") == "0")
}

fn tpb_parse(v: &Value, source: &'static str, cats: Option<&[u32]>) -> Vec<TorrentResult> {
    list(Some(v))
        .filter(|it| cats.is_none_or(|c| c.contains(&(num(it.get("category")) as u32))))
        .filter_map(|it| {
            let hash = text(it, "info_hash").to_lowercase();
            if hash.is_empty() || hash == "0".repeat(40) || text(it, "id") == "0" {
                return None;
            }
            let name = Some(text(it, "name"))
                .filter(|n| !n.is_empty())
                .unwrap_or("Unknown");
            let files = num(it.get("num_files"));
            let added = num(it.get("added"));
            Some(TorrentResult {
                size_bytes: num(it.get("size")) as u64,
                seeders: num(it.get("seeders")) as u64,
                leechers: num(it.get("leechers")) as u64,
                num_files: (files > 0.0).then_some(files as u64),
                added: (added != 0.0).then_some(added),
                ..TorrentResult::new(source, hash, name.to_string())
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(s: &str) -> Value {
        serde_json::from_str(s).unwrap()
    }

    #[test]
    fn yts_rows() {
        let v = parse(
            r#"{"data":{"movies":[{"title_long":"Dune (2021)","date_uploaded_unix":1634000000,"torrents":[{"hash":"ABCDEF0123456789ABCDEF0123456789ABCDEF01","quality":"1080p","type":"bluray","size_bytes":2147483648,"seeds":100,"peers":20},{"quality":"720p"}]}]}}"#,
        );
        let rows = yts_parse(&v);
        assert_eq!(rows.len(), 1);
        let r = &rows[0];
        assert_eq!(r.name, "Dune (2021) [1080p bluray]");
        assert_eq!(r.info_hash, "abcdef0123456789abcdef0123456789abcdef01");
        assert_eq!((r.size_bytes, r.seeders, r.leechers), (2147483648, 100, 20));
        assert_eq!(r.added, Some(1634000000.0));
        assert!(
            r.magnet
                .contains("&dn=Dune%20(2021)%20%5B1080p%20bluray%5D&tr=")
        );
    }

    #[test]
    fn tpb_rows() {
        let sentinel = parse(
            r#"[{"id":"0","name":"No results returned","info_hash":"0000000000000000000000000000000000000000","category":"0"}]"#,
        );
        let real = parse(
            r#"[{"id":"1","name":"Dune Part Two 2024 1080p","info_hash":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","seeders":"12","leechers":"3","size":"4000","num_files":"2","added":"1700000000","category":"207"}]"#,
        );
        assert!(tpb_sentinel(&sentinel));
        assert!(!tpb_sentinel(&real));
        assert!(!tpb_sentinel(&json!({"id": "0"})));
        assert!(tpb_parse(&sentinel, "tpb-movies", Some(TPB_MOVIE_CATS)).is_empty());
        assert!(tpb_parse(&real, "tpb-tv", Some(TPB_TV_CATS)).is_empty());
        assert_eq!(tpb_parse(&real, "tpb-tv", None).len(), 1);

        let r = &tpb_parse(&real, "tpb-movies", Some(TPB_MOVIE_CATS))[0];
        assert_eq!(r.info_hash, "a".repeat(40));
        assert_eq!((r.size_bytes, r.seeders, r.leechers), (4000, 12, 3));
        assert_eq!((r.num_files, r.added), (Some(2), Some(1700000000.0)));
        assert_eq!(r.source, "tpb-movies");
        assert!(tpb_parse(&json!({"not": "a list"}), "tpb-tv", None).is_empty());
    }
}
