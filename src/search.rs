//! `torlnk search <query…> [--category games|movies|tv|anime] [--timeout 45s]`:
//! asks every source at once and prints one JSON document. Exits 1 only when
//! every source failed, so an empty but healthy search still succeeds.

use crate::sources::{self, Group, HttpError, Source, TorrentResult};
use serde::Serialize;
use std::io::Write;
use std::time::Duration;
use tokio::sync::mpsc;

const DEFAULT_TIMEOUT_MS: u64 = 45_000;
/// After the timeout, answers already on their way get this long to land.
const SETTLE_GRACE_MS: u64 = 1_000;
// The Node build's setTimeout ceiling; kept so both print the same "timed out after" text.
const MAX_TIMEOUT_MS: u64 = (1 << 31) - 1;

#[derive(Serialize)]
struct Outcome {
    ok: bool,
    count: usize,
    error: Option<String>,
    code: Option<String>,
}

#[derive(Serialize)]
struct Document<'a> {
    query: &'a str,
    category: &'a str,
    count: usize,
    #[serde(serialize_with = "as_map")]
    sources: Vec<(&'static str, Outcome)>,
    results: Vec<TorrentResult>,
}

// A map that keeps the source order; serde_json's own Map would sort the keys.
fn as_map<S: serde::Serializer>(v: &[(&'static str, Outcome)], s: S) -> Result<S::Ok, S::Error> {
    s.collect_map(v.iter().map(|(k, o)| (k, o)))
}

/// "45", "45s", "2m", "1h", "1d" → milliseconds.
fn parse_duration(s: &str) -> Option<u64> {
    let s = s.trim().to_lowercase();
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (n, unit) = s.split_at(split);
    let mult = match unit {
        "" | "s" => 1000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return None,
    };
    // Too many digits is a huge timeout, as in JS, not an invalid one; the
    // caller clamps it.
    (!n.is_empty()).then(|| n.parse::<u64>().unwrap_or(u64::MAX).saturating_mul(mult))
}

/// (query, category, timeout ms); the error is what to call the bad argument.
fn parse_args(args: &[String]) -> Result<(String, Option<&str>, u64), String> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (mut flags, mut rest) = (vec![], vec![]);
    let mut i = 0;
    while i < args.len() {
        if args[i].starts_with("--") && i + 1 < args.len() {
            flags.push((&args[i][2..], args[i + 1]));
            i += 2;
        } else {
            rest.push(args[i]);
            i += 1;
        }
    }
    if let Some((f, _)) = flags
        .iter()
        .find(|(f, _)| !["category", "timeout"].contains(f))
    {
        return Err(format!("search (unknown --{f})"));
    }
    if let Some(d) = rest.iter().find(|a| a.starts_with("--")) {
        return Err(format!("search (invalid {d})"));
    }
    let query = rest.join(" ").trim().to_string();
    if query.is_empty() {
        return Err("search (missing query)".into());
    }
    let flag = |name| {
        flags
            .iter()
            .rev()
            .find(|(f, _)| *f == name)
            .map(|(_, v)| *v)
    };
    let timeout = match flag("timeout") {
        None => DEFAULT_TIMEOUT_MS,
        Some(t) => match parse_duration(t) {
            Some(ms) if ms > 0 => ms,
            _ => return Err(format!("search (invalid timeout '{t}')")),
        },
    };
    let category = flag("category");
    if let Some(c) = category
        && Group::from_category(c).is_none()
    {
        return Err(format!("search (invalid category '{c}')"));
    }
    Ok((query, category, timeout))
}

fn failed(e: &HttpError) -> Outcome {
    Outcome {
        ok: false,
        count: 0,
        error: Some(e.message.clone()),
        code: Some(if e.status > 0 {
            format!("HTTP {}", e.status)
        } else {
            "no response".into()
        }),
    }
}

/// JS prints 45000 / 1000 as "45" and 1500 / 1000 as "1.5"; so does f64.
fn timed_out(timeout_ms: u64) -> Outcome {
    Outcome {
        ok: false,
        count: 0,
        error: Some(format!("timed out after {}s", timeout_ms as f64 / 1000.0)),
        code: Some("timeout".into()),
    }
}

type Found = Result<Vec<TorrentResult>, HttpError>;

/// Each picked source's answer, or None if it had none in time. As in Node,
/// where the deadline aborts every source still running, an error or an
/// empty answer that lands in the grace period after it is a timeout too:
/// the source may have failed only because time was up.
async fn gather(
    mut rx: mpsc::UnboundedReceiver<sources::Answer>,
    picked: &[Source],
    timeout_ms: u64,
) -> Vec<Option<Found>> {
    let mut answers: Vec<Option<Found>> = picked.iter().map(|_| None).collect();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    let cut_off = deadline + Duration::from_millis(SETTLE_GRACE_MS);
    while let Ok(Some((source, found))) = tokio::time::timeout_at(cut_off, rx.recv()).await {
        let late = tokio::time::Instant::now() >= deadline;
        if late && found.as_ref().map_or(true, Vec::is_empty) {
            continue;
        }
        let i = picked
            .iter()
            .position(|s| *s == source)
            .expect("answers come from picked sources");
        answers[i] = Some(found);
    }
    answers
}

/// Runs the command and returns the exit code.
pub async fn run(args: &[String]) -> i32 {
    let (query, category, timeout_ms) = match parse_args(args) {
        Ok(parsed) => parsed,
        Err(arg) => {
            eprintln!("error: unknown argument '{arg}'");
            return 1;
        }
    };
    let timeout_ms = timeout_ms.min(MAX_TIMEOUT_MS);
    let picked = Source::select(category.and_then(Group::from_category));

    let answers = gather(sources::search(&query, &picked), &picked, timeout_ms).await;

    let mut outcomes = vec![];
    let mut rows = vec![];
    for (source, answer) in picked.iter().zip(answers) {
        let outcome = match answer {
            Some(Ok(found)) => {
                let outcome = Outcome {
                    ok: true,
                    count: found.len(),
                    error: None,
                    code: None,
                };
                rows.extend(found);
                outcome
            }
            Some(Err(e)) => failed(&e),
            None => timed_out(timeout_ms),
        };
        outcomes.push((source.info().id, outcome));
    }
    let code = if outcomes.iter().any(|(_, o)| o.ok) {
        0
    } else {
        1
    };
    let mut results = sources::dedupe(rows);
    sources::default_order(&mut results);

    let doc = Document {
        query: &query,
        category: category.unwrap_or("all"),
        count: results.len(),
        sources: outcomes,
        results,
    };
    let mut out = std::io::stdout().lock();
    let _ = writeln!(
        out,
        "{}",
        serde_json::to_string(&doc).expect("the document serializes")
    );
    let _ = out.flush();
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split(' ').map(String::from).collect()
    }

    #[test]
    fn cli_args() {
        assert_eq!(
            parse_args(&args("dune part two --category movies --timeout 2m")),
            Ok(("dune part two".into(), Some("movies"), 120_000))
        );
        assert_eq!(parse_args(&args("dune")), Ok(("dune".into(), None, 45_000)));
        assert_eq!(
            parse_args(&args("--category tv")),
            Err("search (missing query)".into())
        );
        assert_eq!(
            parse_args(&args("x --sort seeders")),
            Err("search (unknown --sort)".into())
        );
        assert_eq!(
            parse_args(&args("x --timeout")),
            Err("search (invalid --timeout)".into())
        );
        assert_eq!(
            parse_args(&args("x --timeout 0")),
            Err("search (invalid timeout '0')".into())
        );
        assert_eq!(
            parse_args(&args("x --category books")),
            Err("search (invalid category 'books')".into())
        );
        // A blank argument is still an argument, as in Node: it is a flag's
        // value, or a word of the query.
        let owned = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let (cat, time, word, none) = (
            owned(&["x", "--category", ""]),
            owned(&["x", "--timeout", " "]),
            owned(&["a", "", "b"]),
            owned(&["", " "]),
        );
        assert_eq!(parse_args(&cat), Err("search (invalid category '')".into()));
        assert_eq!(
            parse_args(&time),
            Err("search (invalid timeout ' ')".into())
        );
        assert_eq!(parse_args(&word), Ok(("a  b".into(), None, 45_000)));
        assert_eq!(parse_args(&none), Err("search (missing query)".into()));
        assert_eq!(parse_duration(" 90 "), Some(90_000));
        assert_eq!(parse_duration("1d"), Some(86_400_000));
        assert_eq!(parse_duration("1.5s"), None);
        assert_eq!(parse_duration("99999999999999999999999"), Some(u64::MAX));
        assert_eq!(parse_duration("99999999999999999d"), Some(u64::MAX));
    }

    #[test]
    fn cli_arg_edges() {
        let p = |s: &str| parse_args(&args(s)).map(|(q, c, t)| (q, c.map(String::from), t));
        // The last of a repeated flag wins, as a JS object key does.
        assert_eq!(
            p("x --timeout 5 --timeout 10"),
            Ok(("x".into(), None, 10_000))
        );
        assert_eq!(p("x --TIMEOUT 1"), Err("search (unknown --TIMEOUT)".into()));
        // An unknown flag is named before a dangling one.
        assert_eq!(p("x --a 1 --b"), Err("search (unknown --a)".into()));
        assert_eq!(p("x -- 1"), Err("search (unknown --)".into()));
        assert_eq!(p("x --"), Err("search (invalid --)".into()));
        // A flag's value is the next word, whatever it looks like.
        assert_eq!(
            p("x --category --timeout"),
            Err("search (invalid category '--timeout')".into())
        );
        assert_eq!(
            p("x --category Movies"),
            Err("search (invalid category 'Movies')".into())
        );
        assert_eq!(
            p("--timeout 2H  amélie   --category anime"),
            Ok(("amélie".into(), Some("anime".into()), 7_200_000))
        );
        assert_eq!(
            p("x --timeout 0s"),
            Err("search (invalid timeout '0s')".into())
        );
        assert_eq!(
            p("x --timeout -1"),
            Err("search (invalid timeout '-1')".into())
        );
        assert_eq!(
            p("x --timeout 1w"),
            Err("search (invalid timeout '1w')".into())
        );
        assert_eq!(
            p("x --timeout ٣"),
            Err("search (invalid timeout '٣')".into())
        );
        assert_eq!(p("-x"), Ok(("-x".into(), None, 45_000)));
        assert_eq!(parse_duration(""), None);
        assert_eq!(parse_duration("s"), None);
        assert_eq!(parse_duration("1ms"), None);
        assert_eq!(parse_duration("007m"), Some(420_000));
    }

    #[test]
    fn outcomes_read_like_node() {
        let json = |o: Outcome| serde_json::to_string(&o).unwrap();
        assert_eq!(
            json(timed_out(45_000)),
            r#"{"ok":false,"count":0,"error":"timed out after 45s","code":"timeout"}"#
        );
        assert_eq!(
            timed_out(1_500).error.as_deref(),
            Some("timed out after 1.5s")
        );
        assert_eq!(
            timed_out(MAX_TIMEOUT_MS).error.as_deref(),
            Some("timed out after 2147483.647s")
        );
        let e = HttpError {
            status: 0,
            message: "dns".into(),
        };
        assert_eq!(
            json(failed(&e)),
            r#"{"ok":false,"count":0,"error":"dns","code":"no response"}"#
        );
    }

    #[tokio::test]
    async fn late_failures_are_timeouts() {
        use Source::*;
        let picked = [Fitgirl, Yts, TpbMovies, Eztv, TpbTv, Nyaa];
        let (tx, rx) = mpsc::unbounded_channel();
        let row = || vec![TorrentResult::new("eztv", "a".repeat(40), "x".into())];
        let down = || {
            Err(HttpError {
                status: 503,
                message: "down".into(),
            })
        };
        tx.send((Fitgirl, Ok(vec![]))).unwrap();
        tx.send((Yts, down())).unwrap();
        let late = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            tx.send((TpbMovies, Ok(vec![]))).unwrap();
            tx.send((Eztv, Ok(row()))).unwrap();
            tx.send((TpbTv, down())).unwrap();
            // Nyaa never answers; the channel closes when tx drops.
        });
        let answers = gather(rx, &picked, 30).await;
        late.await.unwrap();
        let got: Vec<_> = answers
            .iter()
            .map(|a| {
                a.as_ref()
                    .map(|f| f.as_ref().map(Vec::len).map_err(|e| e.status))
            })
            .collect();
        // In time: an empty answer and an error stand. Late: only rows do.
        assert_eq!(
            got,
            [Some(Ok(0)), Some(Err(503)), None, Some(Ok(1)), None, None]
        );
    }

    #[test]
    fn document_shape() {
        let row = TorrentResult {
            added: Some(1.7e9),
            ..TorrentResult::new("yts", "a".repeat(40), "x".into())
        };
        let doc = Document {
            query: "q",
            category: "all",
            count: 1,
            sources: vec![
                (
                    "yts",
                    Outcome {
                        ok: true,
                        count: 1,
                        error: None,
                        code: None,
                    },
                ),
                (
                    "eztv",
                    failed(&HttpError {
                        status: 503,
                        message: "down".into(),
                    }),
                ),
            ],
            results: vec![row],
        };
        let json = serde_json::to_string(&doc).unwrap();
        assert!(json.starts_with(
            r#"{"query":"q","category":"all","count":1,"sources":{"yts":{"ok":true,"count":1,"error":null,"code":null},"eztv":{"ok":false,"count":0,"error":"down","code":"HTTP 503"}},"results":[{"infoHash":"aaaa"#
        ));
        assert!(json.contains(r#""leechers":0,"source":"yts","magnet":"magnet:?"#));
        assert!(json.ends_with(r#","added":1700000000}]}"#));
    }
}
