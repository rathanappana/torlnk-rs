//! One fetch and one pure parser per site. The parsers are what the tests pin.

use super::{
    HttpError, TorrentResult, euri, fail, fetch_json, fetch_text, normalize_info_hash, parse_date,
    parse_magnet, parse_size, query,
};
use serde_json::Value;
use std::sync::Mutex;
use std::time::{Duration, Instant};

type Found = Result<Vec<TorrentResult>, HttpError>;

/// JS `Number(x) || 0` for a JSON number or numeric string.
fn num(v: Option<&Value>) -> f64 {
    let n = match v {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => return num_str(s),
        _ => None,
    };
    n.unwrap_or(0.0)
}

fn num_str(s: &str) -> f64 {
    let s = s.trim();
    if s.is_empty() {
        return 0.0;
    }
    s.parse()
        .ok()
        .filter(|n: &f64| n.is_finite())
        .unwrap_or(0.0)
}

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn list(v: Option<&Value>) -> impl Iterator<Item = &Value> {
    v.and_then(Value::as_array).into_iter().flatten()
}

// ---------------------------------------------------------------- YTS

const YTS_HOSTS: [&str; 3] = ["yts.mx", "yts.am", "yts.rs"];

fn yts_url(host: &str, q: &str) -> String {
    let params = if q.is_empty() {
        query(&[("limit", "50"), ("sort_by", "date_added")])
    } else {
        query(&[("limit", "50"), ("query_term", q)])
    };
    format!("https://{host}/api/v2/list_movies.json?{params}")
}

pub async fn yts(q: &str) -> Found {
    let mut last = None;
    for host in YTS_HOSTS {
        match fetch_json(&yts_url(host, q), 1, "YTS", false).await {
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
    let url = tpb_url(q);
    let mut v = get(url.clone()).await?;
    // apibay sometimes answers a lone "no results" row for a query that has
    // results; asking again across all categories gets them.
    if tpb_sentinel(&v) {
        v = get(format!("{url}&cat=0")).await?;
    }
    Ok(tpb_parse(&v, source, Some(cats)))
}

fn tpb_url(q: &str) -> String {
    format!("{APIBAY}/q.php?q={}", euri(q))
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

// ---------------------------------------------------------------- EZTV

const EZTV: &str = "https://eztvx.to/api/get-torrents";
const EZTV_INDEX_TTL: Duration = Duration::from_secs(5 * 60);
// The API has no text search, so a query is matched against the latest
// pages, then against the full catalogue of the first shows that matched.
static EZTV_RECENT: Mutex<Option<(Instant, Vec<Value>)>> = Mutex::new(None);

fn eztv_url(params: &str) -> String {
    format!("{EZTV}?limit=100&{params}")
}

/// One page of the API; `params` follows `limit=100&`.
async fn eztv_page(params: String, retries: u32) -> Result<Vec<Value>, HttpError> {
    let v = fetch_json(&eztv_url(&params), retries, "EZTV", false).await?;
    Ok(list(v.get("torrents")).cloned().collect())
}

/// Runs every future at once and hands back the outputs in order.
/// A task that panicked comes back as an `HttpError` with status 0.
async fn all<F>(futs: impl Iterator<Item = F>) -> Vec<Result<F::Output, HttpError>>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let tasks: Vec<_> = futs.map(tokio::spawn).collect();
    let mut out = Vec::with_capacity(tasks.len());
    for t in tasks {
        out.push(
            t.await
                .map_err(|e| fail(0, format!("search task failed: {e}"))),
        );
    }
    out
}

/// The 10 latest pages, kept 5 minutes. Page 1 must answer; the rest may not.
async fn eztv_recent() -> Result<Vec<Value>, HttpError> {
    if let Some((at, rows)) = EZTV_RECENT.lock().unwrap().as_ref()
        && at.elapsed() < EZTV_INDEX_TTL
    {
        return Ok(rows.clone());
    }
    let pages = all((1..=10).map(|p| eztv_page(format!("page={p}"), if p == 1 { 1 } else { 0 })));
    let mut rows = vec![];
    let mut complete = true;
    for (i, page) in pages.await.into_iter().enumerate() {
        match page.and_then(|p| p) {
            Ok(page) => rows.extend(page),
            Err(e) if i == 0 => return Err(e),
            Err(_) => complete = false,
        }
    }
    // A partial index is served but not cached, so the next search retries.
    if complete {
        *EZTV_RECENT.lock().unwrap() = Some((Instant::now(), rows.clone()));
    }
    Ok(rows)
}

fn eztv_matches(t: &Value, tokens: &[String]) -> bool {
    let hay = format!("{} {}", text(t, "title"), text(t, "filename")).to_lowercase();
    tokens.iter().all(|tok| hay.contains(tok.as_str()))
}

pub async fn eztv(q: &str) -> Found {
    if q.is_empty() {
        return Ok(eztv_rows(&eztv_page("page=1".into(), 1).await?));
    }
    let tokens: Vec<String> = q
        .to_lowercase()
        .split_whitespace()
        .map(String::from)
        .collect();
    let mut rows: Vec<Value> = eztv_recent()
        .await?
        .into_iter()
        .filter(|t| eztv_matches(t, &tokens))
        .collect();
    let mut shows: Vec<String> = vec![];
    for t in &rows {
        let id = text(t, "imdb_id").trim();
        if !id.is_empty() && id != "0" && !shows.iter().any(|s| s == id) {
            shows.push(id.to_string());
            if shows.len() == 2 {
                break;
            }
        }
    }
    let catalogues = all(shows
        .iter()
        .map(|id| eztv_page(query(&[("page", "1"), ("imdb_id", id)]), 0)))
    .await;
    for show in catalogues {
        rows.extend(
            show.and_then(|s| s)
                .unwrap_or_default()
                .into_iter()
                .filter(|t| eztv_matches(t, &tokens)),
        );
    }
    let mut out = eztv_rows(&rows);
    out.sort_by_key(|r| std::cmp::Reverse(r.seeders));
    out.truncate(100);
    Ok(out)
}

fn eztv_rows(rows: &[Value]) -> Vec<TorrentResult> {
    let mut out: Vec<TorrentResult> = vec![];
    for t in rows {
        let hash = text(t, "hash").to_lowercase();
        // ponytail: linear duplicate scan, fine for the few hundred rows EZTV gives.
        if hash.is_empty() || out.iter().any(|r| r.info_hash == hash) {
            continue;
        }
        let name = [text(t, "title"), text(t, "filename")]
            .into_iter()
            .find(|s| !s.is_empty())
            .map_or_else(|| hash.clone(), String::from);
        let mut r = TorrentResult {
            size_bytes: num(t.get("size_bytes")) as u64,
            seeders: num(t.get("seeds")) as u64,
            leechers: num(t.get("peers")) as u64,
            added: t.get("date_released_unix").and_then(Value::as_f64),
            ..TorrentResult::new("eztv", hash, name)
        };
        // EZTV's own magnet carries its own trackers; keep it as given.
        if let Some(m) = t
            .get("magnet_url")
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty())
        {
            r.magnet = m.to_string();
        }
        out.push(r);
    }
    out
}

// ---------------------------------------------------------------- Nyaa

fn nyaa_url(q: &str) -> String {
    let params = query(&[("page", "rss"), ("q", q), ("c", "0_0"), ("f", "0")]);
    format!("https://nyaa.si/?{params}")
}

pub async fn nyaa(q: &str) -> Found {
    Ok(nyaa_parse(
        &fetch_text(&nyaa_url(q), 5, "Nyaa", false).await?,
    ))
}

/// The text between the first `open` and the `close` after it.
fn between<'a>(s: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let rest = &s[s.find(open)? + open.len()..];
    Some(&rest[..rest.find(close)?])
}

/// The trimmed text of the first `<name>…</name>`, CDATA unwrapped.
fn tag<'a>(item: &'a str, name: &str) -> &'a str {
    let inner = between(item, &format!("<{name}>"), &format!("</{name}>")).unwrap_or("");
    let inner = inner.strip_prefix("<![CDATA[").unwrap_or(inner);
    inner.strip_suffix("]]>").unwrap_or(inner).trim()
}

/// The few entities WordPress and Nyaa put in titles. Each group is one pass,
/// as one JS regex replace is: "&amp;#038;" becomes "&#038;", not "&".
fn unescape_entities(s: &str) -> String {
    let groups: [(&[&str], &str); 6] = [
        (&["&#038;", "&#38;", "&amp;"], "&"),
        (&["&#8211;", "&#8212;"], "-"),
        (&["&#8217;", "&#039;", "&#39;", "&apos;"], "'"),
        (&["&#8220;", "&#8221;", "&quot;"], "\""),
        (&["&lt;"], "<"),
        (&["&gt;"], ">"),
    ];
    let mut s = s.to_string();
    for (from, to) in groups {
        let (mut out, mut rest) = (String::with_capacity(s.len()), s.as_str());
        while let Some(i) = rest.find('&') {
            out.push_str(&rest[..i]);
            rest = &rest[i..];
            let f = from.iter().find(|f| rest.starts_with(**f));
            out.push_str(f.map_or("&", |_| to));
            rest = &rest[f.map_or(1, |f| f.len())..];
        }
        out.push_str(rest);
        s = out;
    }
    s
}

fn nyaa_parse(xml: &str) -> Vec<TorrentResult> {
    xml.split("<item>")
        .skip(1)
        .filter_map(|item| {
            let hash = tag(item, "nyaa:infoHash").to_lowercase();
            let name = unescape_entities(tag(item, "title"));
            if hash.is_empty() || name.is_empty() {
                return None;
            }
            Some(TorrentResult {
                size_bytes: parse_size(tag(item, "nyaa:size")),
                seeders: num_str(tag(item, "nyaa:seeders")) as u64,
                leechers: num_str(tag(item, "nyaa:leechers")) as u64,
                added: parse_date(tag(item, "pubDate")),
                ..TorrentResult::new("nyaa", hash, name)
            })
        })
        .collect()
}

// ---------------------------------------------------------------- SubsPlease

fn subsplease_url(q: &str) -> String {
    let params = if q.is_empty() {
        query(&[("tz", "UTC"), ("f", "latest")])
    } else {
        query(&[("tz", "UTC"), ("f", "search"), ("s", q)])
    };
    format!("https://subsplease.org/api/?{params}")
}

pub async fn subsplease(q: &str) -> Found {
    let v = fetch_json(&subsplease_url(q), 5, "SubsPlease", false).await?;
    Ok(subsplease_parse(&v))
}

/// The number after `xl=` in a magnet, the exact length; 0 if absent.
fn magnet_length(m: &str) -> u64 {
    ["?xl=", "&xl="]
        .iter()
        .find_map(|k| m.find(k).map(|i| &m[i + 4..]))
        .and_then(|rest| {
            rest.split(|c: char| !c.is_ascii_digit())
                .next()?
                .parse()
                .ok()
        })
        .unwrap_or(0)
}

fn subsplease_parse(v: &Value) -> Vec<TorrentResult> {
    // An empty search answers [] instead of {}.
    let Some(map) = v.as_object() else {
        return vec![];
    };
    map.values()
        .filter_map(|e| {
            let dls: Vec<&Value> = list(e.get("downloads"))
                .filter(|d| !text(d, "magnet").is_empty())
                .collect();
            let dl = ["1080", "720", "480"]
                .iter()
                .find_map(|res| dls.iter().find(|d| text(d, "res") == *res))
                .or(dls.first())?;
            let magnet = text(dl, "magnet").trim();
            let (hash, _) = parse_magnet(magnet)?;
            let show = e.get("show").and_then(Value::as_str).unwrap_or("Unknown");
            let ep = Some(text(e, "episode"))
                .filter(|s| !s.is_empty())
                .map(|s| format!(" - {s}"))
                .unwrap_or_default();
            let res = dl.get("res").and_then(Value::as_str).unwrap_or("?");
            Some(TorrentResult {
                info_hash: hash,
                name: format!("{show}{ep} [{res}p]"),
                size_bytes: magnet_length(magnet),
                magnet: magnet.to_string(),
                added: parse_date(text(e, "release_date")),
                ..TorrentResult::new("subsplease", String::new(), String::new())
            })
        })
        .collect()
}

// ---------------------------------------------------------------- BitTorrented

/// None for a query too short to send: shorter ones match half the index,
/// and the site refuses them anyway.
fn bittorrented_url(q: &str) -> Option<String> {
    if q.chars().count() < 3 {
        return None;
    }
    let params = query(&[
        ("q", q),
        ("type", "video"),
        ("limit", "50"),
        ("sortBy", "seeders"),
        ("sortOrder", "desc"),
    ]);
    Some(format!(
        "https://bittorrented.com/api/search/torrents?{params}"
    ))
}

pub async fn bittorrented(q: &str) -> Found {
    let Some(url) = bittorrented_url(q) else {
        return Ok(vec![]);
    };
    Ok(bittorrented_parse(
        &fetch_json(&url, 1, "BitTorrented", true).await?,
    ))
}

fn bittorrented_parse(v: &Value) -> Vec<TorrentResult> {
    list(v.get("results"))
        .filter_map(|t| {
            let hash = text(t, "torrent_infohash").to_lowercase();
            if hash.len() != 40 || !hash.bytes().all(|c| c.is_ascii_hexdigit()) {
                return None;
            }
            let name = Some(text(t, "torrent_name"))
                .filter(|n| !n.is_empty())
                .map_or_else(|| hash.clone(), String::from);
            Some(TorrentResult {
                size_bytes: num(t.get("torrent_total_size")) as u64,
                seeders: num(t.get("torrent_seeders")) as u64,
                leechers: num(t.get("torrent_leechers")) as u64,
                num_files: t.get("torrent_file_count").and_then(Value::as_u64),
                added: parse_date(text(t, "torrent_created_at")).map(f64::floor),
                ..TorrentResult::new("bittorrented", hash, name)
            })
        })
        .collect()
}

// ---------------------------------------------------------------- FitGirl (WordPress RSS)

const FITGIRL: &str = "https://fitgirl-repacks.site";
const WP_FEED_PAGE_SIZE: usize = 10;
const DEEP_PAGE_TIMEOUT: Duration = Duration::from_secs(10);

fn feed_url(base: &str, q: &str, page: u32) -> String {
    let url = if q.is_empty() {
        format!("{base}/feed/")
    } else {
        format!("{base}/?s={}&feed=rss2&orderby=relevance", euri(q))
    };
    match page {
        0 | 1 => url,
        _ => format!("{url}{}paged={page}", if q.is_empty() { "?" } else { "&" }),
    }
}

/// Page 1 of the feed, and pages 2 and 3 too when page 1 was full.
pub async fn fitgirl(q: &str) -> Found {
    const LABEL: &str = "fitgirl feed";
    let first = fetch_text(&feed_url(FITGIRL, q, 1), 5, LABEL, false).await?;
    let mut rows = rss_parse(&first, "fitgirl");
    // News posts count toward a full page even though they carry no magnet.
    if first.matches("<item>").count() < WP_FEED_PAGE_SIZE {
        return Ok(rows);
    }
    let deeper = all((2..=3).map(|p| {
        let url = feed_url(FITGIRL, q, p);
        // Bounded so slow deep pages can't hold page 1's rows past the deadline.
        async move {
            tokio::time::timeout(DEEP_PAGE_TIMEOUT, fetch_text(&url, 2, LABEL, false))
                .await
                .unwrap_or_else(|_| Err(fail(0, format!("{LABEL} timed out"))))
        }
    }));
    let mut seen: Vec<String> = rows.iter().map(|r| r.info_hash.clone()).collect();
    for page in deeper.await {
        for r in rss_parse(&page.and_then(|p| p).unwrap_or_default(), "fitgirl") {
            if !seen.contains(&r.info_hash) {
                seen.push(r.info_hash.clone());
                rows.push(r);
            }
        }
    }
    Ok(rows)
}

fn rss_parse(xml: &str, source: &'static str) -> Vec<TorrentResult> {
    const HREF: &str = "href=\"";
    xml.split("<item>")
        .skip(1)
        .filter_map(|item| {
            let at = item
                .to_ascii_lowercase()
                .find("href=\"magnet:?xt=urn:btih:")?
                + HREF.len();
            let raw = &item[at..];
            let raw = &raw[..raw.find('"')?];
            if raw.len() <= "magnet:?xt=urn:btih:".len() {
                return None;
            }
            let magnet = unescape_entities(raw);
            let hash = &magnet[magnet.find("urn:btih:")? + 9..];
            let hash = &hash[..hash
                .find(|c: char| !c.is_ascii_alphanumeric())
                .unwrap_or(hash.len())];
            if hash.is_empty() {
                return None;
            }
            // JS `.` stops at every line terminator, not only \n.
            let title = between(item, "<title>", "</title>")
                .filter(|t| !t.contains(['\n', '\r', '\u{2028}', '\u{2029}']));
            let date = between(item, "<pubDate>", "</pubDate>").unwrap_or("");
            Some(TorrentResult {
                info_hash: normalize_info_hash(hash),
                name: unescape_entities(title.unwrap_or("Unknown Title")),
                added: Some(parse_date(date).unwrap_or(0.0)),
                magnet,
                ..TorrentResult::new(source, String::new(), String::new())
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn all_turns_a_panic_into_an_error() {
        let out = all([0, 1].into_iter().map(|i| async move {
            assert!(i == 0, "boom");
            i
        }))
        .await;
        assert_eq!(out[0].as_ref().ok(), Some(&0));
        assert_eq!(out[1].as_ref().map_err(|e| e.status).err(), Some(0));
    }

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

    #[test]
    fn eztv_rows_and_matching() {
        let row = parse(
            r#"{"title":"Judy Justice S04E79 1080p WEB h264","hash":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","magnet_url":"magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&dn=Judy%20Justice%20S04E79%201080p%20WEB%20h264","imdb_id":"111","seeds":10,"peers":1,"size_bytes":"1000","date_released_unix":1700000000}"#,
        );
        let page = parse(&format!(
            r#"{{"torrents":[{row},{row},{{"title":"no hash"}}]}}"#
        ));
        let rows: Vec<Value> = list(page.get("torrents")).cloned().collect();
        let out = eztv_rows(&rows);
        assert_eq!(out.len(), 1);
        let r = &out[0];
        assert_eq!(r.name, "Judy Justice S04E79 1080p WEB h264");
        assert_eq!(r.magnet, text(&row, "magnet_url"));
        assert_eq!(
            (r.size_bytes, r.seeders, r.leechers, r.added),
            (1000, 10, 1, Some(1700000000.0))
        );
        let tokens = |q: &str| q.split_whitespace().map(String::from).collect::<Vec<_>>();
        assert!(eztv_matches(&row, &tokens("judy s04e79")));
        assert!(!eztv_matches(&row, &tokens("judy 720p")));
    }

    #[test]
    fn nyaa_rows() {
        let xml = "<rss><channel><item><title>[SubsPlease] Sousou no Frieren - 01 (1080p) [ABCD1234].mkv</title><link>https://nyaa.si/download/1.torrent</link><pubDate>Fri, 29 Sep 2023 16:03:17 -0000</pubDate><nyaa:seeders>1234</nyaa:seeders><nyaa:leechers>12</nyaa:leechers><nyaa:downloads>50000</nyaa:downloads><nyaa:infoHash>0123456789abcdef0123456789abcdef01234567</nyaa:infoHash><nyaa:size>1.4 GiB</nyaa:size></item><item><title>no hash</title></item></channel></rss>";
        let rows = nyaa_parse(xml);
        assert_eq!(rows.len(), 1);
        let r = &rows[0];
        assert_eq!(
            r.name,
            "[SubsPlease] Sousou no Frieren - 01 (1080p) [ABCD1234].mkv"
        );
        assert_eq!(
            (r.size_bytes, r.seeders, r.leechers),
            (1503238554, 1234, 12)
        );
        assert_eq!(r.added, Some(1696003397.0));
        assert_eq!(
            tag("<title><![CDATA[ a &amp; b ]]></title>", "title"),
            "a &amp; b"
        );
    }

    #[test]
    fn subsplease_rows() {
        let v = parse(
            r#"{"Sousou no Frieren - 28":{"show":"Sousou no Frieren","episode":"28","release_date":"Fri, 22 Mar 2024 16:00:00 +0000","downloads":[{"res":"720","magnet":"magnet:?xt=urn:btih:BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB&dn=x&xl=700000000"},{"res":"1080","magnet":"magnet:?xt=urn:btih:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA&dn=y&xl=1400000000"}]}}"#,
        );
        let rows = subsplease_parse(&v);
        assert_eq!(rows.len(), 1);
        let r = &rows[0];
        assert_eq!(r.name, "Sousou no Frieren - 28 [1080p]");
        assert_eq!(r.info_hash, "a".repeat(40));
        assert_eq!(r.size_bytes, 1400000000);
        assert!(r.magnet.contains("AAAA&dn=y"));
        assert_eq!(r.added, parse_date("2024-03-22T16:00:00Z"));
        assert!(subsplease_parse(&json!([])).is_empty());
    }

    #[test]
    fn bittorrented_rows() {
        let v = parse(
            r#"{"results":[{"torrent_infohash":"4E60BE2D0B87C93EA6FC20D123D74BF9E9379999","torrent_name":"Old School (2003)","torrent_total_size":733698385,"torrent_seeders":41,"torrent_leechers":5,"torrent_file_count":6,"torrent_created_at":"2026-01-23T22:28:03.159398+00:00"},
            {"torrent_infohash":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","torrent_seeders":null},
            {"torrent_infohash":"tooshort","torrent_name":"x"},{"torrent_name":"no hash"}]}"#,
        );
        let rows = bittorrented_parse(&v);
        assert_eq!(rows.len(), 2);
        let r = &rows[0];
        assert_eq!(r.info_hash, "4e60be2d0b87c93ea6fc20d123d74bf9e9379999");
        assert_eq!(
            (r.size_bytes, r.seeders, r.leechers, r.num_files),
            (733698385, 41, 5, Some(6))
        );
        assert_eq!(r.added, Some(1769207283.0));
        let r = &rows[1];
        assert_eq!(
            (r.name.as_str(), r.seeders, r.leechers, r.size_bytes),
            ("a".repeat(40).as_str(), 0, 0, 0)
        );
        assert_eq!(r.added, None);
    }

    #[test]
    fn fitgirl_rss() {
        assert_eq!(feed_url("https://x.site", "", 1), "https://x.site/feed/");
        assert_eq!(
            feed_url("https://x.site", "", 2),
            "https://x.site/feed/?paged=2"
        );
        assert_eq!(
            feed_url("https://x.site", "elden ring", 3),
            "https://x.site/?s=elden%20ring&feed=rss2&orderby=relevance&paged=3"
        );
        assert_eq!(
            unescape_entities("a &amp; b &#8211; c&#8217;s"),
            "a & b - c's"
        );
        // One pass per group, like JS: a decoded "&" is not decoded again,
        // but a later group still sees it.
        assert_eq!(unescape_entities("&amp;#038; &#038;amp;"), "&#038; &amp;");
        assert_eq!(unescape_entities("&amp;lt;&amp;#8217;"), "<'");
        assert_eq!(
            unescape_entities("&#039;&#39;&apos;&quot;&#8220;&#8221;&gt;&#8212;"),
            "'''\"\"\">-"
        );
        assert_eq!(unescape_entities("é & &am &"), "é & &am &");

        let xml = r#"<rss><channel><item><title>Game &#8211; Deluxe</title><pubDate>Tue, 30 Jun 2026 00:00:00 +0000</pubDate><a href="magnet:?xt=urn:btih:MFRGGZDFMZTWQ2LKNNWG23TPOBYXE43U&amp;dn=x">magnet</a></item><item><title>News</title><pubDate>not a date</pubDate></item><item><title>Bad date</title><pubDate>not a date</pubDate><a href="magnet:?xt=urn:btih:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb">m</a></item></channel></rss>"#;
        let rows = rss_parse(xml, "fitgirl");
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0].info_hash,
            "6162636465666768696a6b6c6d6e6f7071727374"
        );
        assert_eq!(
            rows[0].magnet,
            "magnet:?xt=urn:btih:MFRGGZDFMZTWQ2LKNNWG23TPOBYXE43U&dn=x"
        );
        assert_eq!(rows[0].name, "Game - Deluxe");
        assert_eq!(rows[0].added, parse_date("2026-06-30"));
        assert_eq!((rows[1].added, rows[1].seeders), (Some(0.0), 0));

        // A title split over lines is no title, as JS `.` does not cross any
        // line terminator.
        let hash = "c".repeat(40);
        for title in ["a\nb", "a\r\nb", "a\rb", "a\u{2028}b"] {
            let xml = format!(
                r#"<item><title>{title}</title><a href="magnet:?xt=urn:btih:{hash}">m</a></item>"#
            );
            assert_eq!(
                rss_parse(&xml, "fitgirl")[0].name,
                "Unknown Title",
                "{title:?}"
            );
        }
    }

    #[test]
    fn urls_are_the_spec_urls() {
        assert_eq!(
            yts_url("yts.mx", "dune part two"),
            "https://yts.mx/api/v2/list_movies.json?limit=50&query_term=dune+part+two"
        );
        assert_eq!(
            yts_url("yts.rs", ""),
            "https://yts.rs/api/v2/list_movies.json?limit=50&sort_by=date_added"
        );
        assert_eq!(tpb_url("metallica"), "https://apibay.org/q.php?q=metallica");
        assert_eq!(
            tpb_url("tom & jerry's"),
            "https://apibay.org/q.php?q=tom%20%26%20jerry's"
        );
        assert_eq!(
            eztv_url("page=1"),
            "https://eztvx.to/api/get-torrents?limit=100&page=1"
        );
        assert_eq!(
            eztv_url(&query(&[("page", "1"), ("imdb_id", "123")])),
            "https://eztvx.to/api/get-torrents?limit=100&page=1&imdb_id=123"
        );
        assert_eq!(
            nyaa_url("frieren 1080p"),
            "https://nyaa.si/?page=rss&q=frieren+1080p&c=0_0&f=0"
        );
        assert_eq!(nyaa_url(""), "https://nyaa.si/?page=rss&q=&c=0_0&f=0");
        assert_eq!(
            subsplease_url("frieren"),
            "https://subsplease.org/api/?tz=UTC&f=search&s=frieren"
        );
        assert_eq!(
            subsplease_url(""),
            "https://subsplease.org/api/?tz=UTC&f=latest"
        );
        assert_eq!(
            bittorrented_url("old school").as_deref(),
            Some(
                "https://bittorrented.com/api/search/torrents?q=old+school&type=video&limit=50&sortBy=seeders&sortOrder=desc"
            )
        );
        assert_eq!(bittorrented_url(""), None);
        assert_eq!(bittorrented_url("ab"), None);
        assert_eq!(bittorrented_url("éé"), None);
        assert!(bittorrented_url("abc").is_some());
        assert_eq!(feed_url("https://x.site", "", 0), "https://x.site/feed/");
        assert_eq!(
            feed_url("https://x.site", "a+b/é", 1),
            "https://x.site/?s=a%2Bb%2F%C3%A9&feed=rss2&orderby=relevance"
        );
    }

    #[test]
    fn numbers_read_like_js_number() {
        let n = |v: Value| num(Some(&v));
        assert_eq!(num(None), 0.0);
        for (v, want) in [
            (json!(12), 12.0),
            (json!(-3.5), -3.5),
            (json!(" 12 "), 12.0),
            (json!("1e3"), 1000.0),
            (json!(""), 0.0),
            (json!("abc"), 0.0),
            (json!("Infinity"), 0.0),
            (json!("NaN"), 0.0),
            (json!(null), 0.0),
            (json!(true), 0.0),
            (json!([1]), 0.0),
            (json!({"a": 1}), 0.0),
        ] {
            assert_eq!(n(v.clone()), want, "{v}");
        }
        // Out-of-range numbers land at the ends of u64, never panic.
        assert_eq!(n(json!(1e30)) as u64, u64::MAX);
        assert_eq!(n(json!(-1)) as u64, 0);
    }

    #[test]
    fn yts_hostile() {
        for v in [
            json!(null),
            json!([]),
            json!({"data": null}),
            json!({"data": {"movies": "x"}}),
            json!({"data": {"movies": [{"title": "x"}]}}),
            json!({"data": {"movies": [{"torrents": [{"hash": ""}, {"hash": 5}]}]}}),
        ] {
            assert!(yts_parse(&v).is_empty(), "{v}");
        }
        let v = json!({"data": {"movies": [
            {"title_long": "", "title": "Amélie", "date_uploaded_unix": "1634000000",
             "torrents": [{"hash": "AB", "type": "web", "seeds": "7", "peers": -2, "size_bytes": 1e30}]},
            {"torrents": [{"hash": "cd", "quality": ""}]}
        ]}});
        let rows = yts_parse(&v);
        let r = &rows[0];
        assert_eq!(
            (r.info_hash.as_str(), r.name.as_str()),
            ("ab", "Amélie [web]")
        );
        assert_eq!((r.seeders, r.leechers, r.size_bytes), (7, 0, u64::MAX));
        // A date sent as a string is no date, as the JSON number it should be.
        assert_eq!(r.added, None);
        assert_eq!(rows[1].name, "Unknown");
        assert!(rows[1].magnet.contains("&dn=Unknown&"));
    }

    #[test]
    fn tpb_hostile() {
        let row = |fields: Value| {
            let mut it =
                json!({"id": "1", "name": "n", "info_hash": "A".repeat(40), "category": "208"});
            it.as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            tpb_parse(&json!([it]), "tpb-tv", Some(TPB_TV_CATS))
        };
        let r = &row(json!({}))[0];
        assert_eq!(
            (r.info_hash.clone(), r.name.as_str()),
            ("a".repeat(40), "n")
        );
        assert_eq!(
            (r.seeders, r.leechers, r.size_bytes, r.num_files, r.added),
            (0, 0, 0, None, None)
        );
        assert_eq!(row(json!({"name": ""}))[0].name, "Unknown");
        assert_eq!(
            row(json!({"num_files": "0", "added": "0"}))[0].num_files,
            None
        );
        assert_eq!(row(json!({"num_files": "x", "added": "x"}))[0].added, None);
        // apibay sends strings; numbers read the same.
        let r = &row(json!({"seeders": 4, "num_files": 2, "added": 1.5, "category": 205}))[0];
        assert_eq!((r.seeders, r.num_files, r.added), (4, Some(2), Some(1.5)));
        for drop in [
            json!({"info_hash": ""}),
            json!({"info_hash": null}),
            json!({"info_hash": "0".repeat(40)}),
            json!({"id": "0"}),
            json!({"category": "207"}),
            json!({"category": null}),
        ] {
            assert!(row(drop.clone()).is_empty(), "{drop}");
        }
        // The top-100 lists skip the category filter.
        let v = json!([{"id": "1", "info_hash": "b".repeat(40), "category": "999"}, 5, "x"]);
        assert_eq!(tpb_parse(&v, "tpb-movies", None).len(), 1);
        assert!(!tpb_sentinel(&json!([])));
        assert!(!tpb_sentinel(&json!([{"id": 0}])));
        assert!(!tpb_sentinel(&json!([{"id": "0"}, {"id": "0"}])));
    }

    #[test]
    fn eztv_hostile() {
        let rows = vec![
            json!({"hash": "AA", "filename": "file.mkv", "magnet_url": ""}),
            json!({"hash": "bb", "title": "", "seeds": "3", "size_bytes": "abc", "date_released_unix": "1"}),
            json!({"hash": "aa", "title": "dupe"}),
            json!({"hash": null, "title": "no hash"}),
            json!("not an object"),
        ];
        let out = eztv_rows(&rows);
        assert_eq!(out.len(), 2);
        assert_eq!(
            (out[0].info_hash.as_str(), out[0].name.as_str()),
            ("aa", "file.mkv")
        );
        // No magnet from the API: torlink builds one.
        assert!(
            out[0]
                .magnet
                .starts_with("magnet:?xt=urn:btih:aa&dn=file.mkv&tr=")
        );
        assert_eq!(
            (
                out[1].name.as_str(),
                out[1].seeders,
                out[1].size_bytes,
                out[1].added
            ),
            ("bb", 3, 0, None)
        );

        let tokens = |q: &str| {
            q.to_lowercase()
                .split_whitespace()
                .map(String::from)
                .collect::<Vec<_>>()
        };
        let t = json!({"title": "LUPIN S01", "filename": "Été.mkv"});
        assert!(eztv_matches(&t, &tokens("lupin été")));
        assert!(eztv_matches(&t, &tokens("s01 été.mkv")));
        // Title and filename are joined by a space, so a token can span it.
        assert!(eztv_matches(&t, &tokens("s01 été")));
        assert!(!eztv_matches(&t, &tokens("lupin s02")));
        assert!(eztv_matches(&json!({}), &[]));
        assert!(!eztv_matches(&json!({}), &tokens("x")));
    }

    #[test]
    fn nyaa_hostile() {
        assert!(nyaa_parse("").is_empty());
        assert!(nyaa_parse("<item>").is_empty());
        assert!(nyaa_parse("<item><title>x</title><nyaa:infoHash></nyaa:infoHash>").is_empty());
        assert!(nyaa_parse("<item><title></title><nyaa:infoHash>ab</nyaa:infoHash>").is_empty());
        let xml = "<item><title><![CDATA[ Frieren &amp; Fern — 01 ]]></title><nyaa:infoHash> AB </nyaa:infoHash>\
                   <nyaa:seeders>1e3</nyaa:seeders><nyaa:leechers>many</nyaa:leechers><nyaa:size>?</nyaa:size>\
                   <pubDate>garbage</pubDate></item><item><title>é</title><nyaa:infoHash>cd</nyaa:infoHash>\
                   <nyaa:seeders></nyaa:seeders><nyaa:leechers>-1</nyaa:leechers></item>";
        let rows = nyaa_parse(xml);
        assert_eq!(rows.len(), 2);
        let r = &rows[0];
        assert_eq!(
            (r.info_hash.as_str(), r.name.as_str()),
            ("ab", "Frieren & Fern — 01")
        );
        assert_eq!(
            (r.seeders, r.leechers, r.size_bytes, r.added),
            (1000, 0, 0, None)
        );
        assert_eq!(
            (rows[1].name.as_str(), rows[1].seeders, rows[1].leechers),
            ("é", 0, 0)
        );

        assert_eq!(tag("<a>x", "a"), "");
        assert_eq!(tag("</a><a>x</a>", "a"), "x");
        assert_eq!(tag("<a>\n x \n</a>", "a"), "x");
        assert_eq!(tag("<a><![CDATA[x]]></a>", "a"), "x");
        assert_eq!(between("é<b>é</b>", "<b>", "</b>"), Some("é"));
        assert_eq!(between("<b>", "<b>", "</b>"), None);
    }

    #[test]
    fn subsplease_hostile() {
        for v in [
            json!(null),
            json!("x"),
            json!({}),
            json!({"k": null}),
            json!({"k": {"downloads": "x"}}),
        ] {
            assert!(subsplease_parse(&v).is_empty(), "{v}");
        }
        let h = "a".repeat(40);
        let v = json!({
            "no magnet": {"downloads": [{"res": "1080"}, {"res": "720", "magnet": ""}]},
            "bad magnet": {"downloads": [{"res": "1080", "magnet": "magnet:?xt=urn:btih:short"}]},
            "z2 odd res": {"episode": "", "release_date": "soon",
                "downloads": [{"res": "360", "magnet": format!(" magnet:?xt=urn:btih:{h}&xl=12x ")}, {"magnet": "magnet:?b"}]},
            "z3 no res": {"show": "Show", "episode": "05",
                "downloads": [{"magnet": "magnet:?xt=urn:btih:MFRGGZDFMZTWQ2LKNNWG23TPOBYXE43U"}]},
            "z1 480": {"downloads": [{"res": "480", "magnet": format!("magnet:?xt=urn:btih:{h}&dn=480")},
                {"res": "4k", "magnet": format!("magnet:?xt=urn:btih:{h}")}]},
        });
        let rows = subsplease_parse(&v);
        let names: Vec<_> = rows.iter().map(|r| r.name.as_str()).collect();
        // serde_json keeps object keys sorted, not in the API's order.
        assert_eq!(
            names,
            ["Unknown [480p]", "Unknown [360p]", "Show - 05 [?p]"]
        );
        assert!(rows[0].magnet.ends_with("&dn=480"));
        assert_eq!(rows[1].magnet, format!("magnet:?xt=urn:btih:{h}&xl=12x"));
        assert_eq!((rows[1].size_bytes, rows[1].added), (12, None));
        assert_eq!(
            rows[2].info_hash,
            "6162636465666768696a6b6c6d6e6f7071727374"
        );
        assert_eq!((rows[2].seeders, rows[2].size_bytes), (0, 0));

        assert_eq!(magnet_length("magnet:?xl=5"), 5);
        assert_eq!(magnet_length("magnet:?xt=x&xl=123&dn=y"), 123);
        assert_eq!(magnet_length("magnet:?dn=xl=9"), 0);
        assert_eq!(magnet_length("magnet:?xl=x"), 0);
        assert_eq!(magnet_length("magnet:?xl="), 0);
        assert_eq!(magnet_length("é&xl=7é"), 7);
    }

    #[test]
    fn bittorrented_hostile() {
        for v in [
            json!(null),
            json!({"results": null}),
            json!({"results": {"a": 1}}),
        ] {
            assert!(bittorrented_parse(&v).is_empty(), "{v}");
        }
        let v = json!({"results": [
            {"torrent_infohash": "g".repeat(40)},
            {"torrent_infohash": "é".repeat(20)},
            {"torrent_infohash": 7},
            {"torrent_infohash": "A".repeat(40), "torrent_name": "", "torrent_file_count": "6",
             "torrent_seeders": "9", "torrent_total_size": -5, "torrent_created_at": "yesterday"},
            {"torrent_infohash": "b".repeat(40), "torrent_file_count": -1,
             "torrent_created_at": "2026-01-23T22:28:03.999Z"},
        ]});
        let rows = bittorrented_parse(&v);
        assert_eq!(rows.len(), 2);
        let r = &rows[0];
        assert_eq!(
            (
                r.name.clone(),
                r.num_files,
                r.seeders,
                r.size_bytes,
                r.added
            ),
            ("a".repeat(40), None, 9, 0, None)
        );
        // Fractional seconds are floored, unlike the other sources.
        assert_eq!(
            (rows[1].num_files, rows[1].added),
            (None, Some(1769207283.0))
        );
    }

    #[test]
    fn rss_hostile() {
        let h = "c".repeat(40);
        for xml in [
            String::new(),
            "<item>".into(),
            "<item><a href=\"magnet:?xt=urn:btih:\">".into(),
            format!("<item><a href=\"magnet:?xt=urn:btih:{h}>"),
            format!("<item><a href='magnet:?xt=urn:btih:{h}'>"),
            format!("<item><a href=\"MAGNET:?XT=URN:BTIH:{h}\">"),
            "<item><a href=\"magnet:?xt=urn:btih:&amp;\">".into(),
        ] {
            assert!(rss_parse(&xml, "fitgirl").is_empty(), "{xml}");
        }
        let xml = format!(
            "<item><title>Jeu é</title><A HREF=\"magnet:?xt=urn:btih:{}&amp;dn=é\">x</A></item>\
             <item><a href=\"magnet:?xt=urn:btih:{h}é\">",
            h.to_uppercase()
        );
        let rows = rss_parse(&xml, "fitgirl");
        assert_eq!(rows.len(), 2);
        assert_eq!(
            (rows[0].info_hash.clone(), rows[0].name.as_str()),
            (h.clone(), "Jeu é")
        );
        assert_eq!(
            rows[0].magnet,
            format!("magnet:?xt=urn:btih:{}&dn=é", h.to_uppercase())
        );
        assert_eq!(
            (rows[1].name.as_str(), rows[1].added),
            ("Unknown Title", Some(0.0))
        );
        assert_eq!(rows[1].magnet, format!("magnet:?xt=urn:btih:{h}é"));
    }
}
