mod config;
mod engine;
mod search;
mod sources;
mod tui;
mod update;

const HELP: &str = "torlnk: find and download torrents from your terminal

usage:
  torlnk                         open the TUI
  torlnk <magnet|infohash|file>  open the TUI and add it
  torlnk search <query> [--category games|movies|tv|anime] [--timeout 45s]
                                 print one JSON document of merged results
  torlnk update                  replace this binary with the latest release

state: ~/.config/torlnk and ~/.local/share/torlnk (Linux);
TORLNK_STATE_DIR moves both under one folder.

privacy: TORLNK_PROXY=socks5://host:port (or \"proxy\" in config.json) sends
every connection through a SOCKS5 proxy. See the README's Privacy section.";

/// What the command line asks for.
#[derive(Debug, PartialEq)]
enum Run<'a> {
    Search(&'a [String]),
    Help,
    Version,
    Update,
    /// Open the TUI, adding this magnet, info hash or .torrent first.
    Open(Option<&'a str>),
}

/// Route the arguments; Err is the message to print before exiting 1.
fn route(args: &[String]) -> Result<Run<'_>, String> {
    match args.first().map(String::as_str) {
        Some("search") => Ok(Run::Search(&args[1..])),
        Some("-h" | "--help" | "help") => Ok(Run::Help),
        Some("-v" | "--version") => Ok(Run::Version),
        Some("update") => Ok(Run::Update),
        Some(a) if a.starts_with('-') || args.len() > 1 => {
            Err(format!("unknown argument '{a}'\n\n{HELP}"))
        }
        Some(a) if tui::parse_input(a).is_none() => Err(format!(
            "'{a}' is not a magnet link, info hash or .torrent file"
        )),
        add => Ok(Run::Open(add)),
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match route(&args) {
        // Exit at once: a source cut off at the deadline may still hold a DNS
        // lookup that would keep the runtime from shutting down.
        Ok(Run::Search(rest)) => std::process::exit(search::run(rest).await),
        Ok(Run::Help) => println!("{HELP}"),
        Ok(Run::Update) => {
            if let Err(e) = update::run().await {
                eprintln!("torlnk: update failed: {e}");
                std::process::exit(1);
            }
        }
        Ok(Run::Version) => println!("torlnk {}", env!("CARGO_PKG_VERSION")),
        Ok(Run::Open(add)) => std::process::exit(match open(add.map(String::from)).await {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("torlnk: {e}");
                1
            }
        }),
        Err(e) => {
            eprintln!("torlnk: {e}");
            std::process::exit(1);
        }
    }
}

async fn open(add: Option<String>) -> Result<(), engine::Error> {
    // Two windows on one engine state would corrupt it; the OS drops the lock if we crash.
    let dir = config::data_dir();
    config::private_dir(&dir)?;
    if let Some(c) = config::config_file().parent() {
        config::private_dir(c)?;
    }
    let lock = std::fs::File::create(dir.join("lock"))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            return Err("torlnk is already open in another window".into());
        }
        Err(std::fs::TryLockError::Error(e)) => {
            return Err(format!("could not lock {}: {e}", dir.display()).into());
        }
    }
    let cfg = config::load();
    let engine = engine::Engine::start(cfg.download_dir.clone()).await?;
    tui::run(engine, cfg, add).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(args: &[&str]) -> Result<Run<'static>, String> {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        // Leaked so the borrowed Run can outlive this helper; fine in a test.
        route(Vec::leak(args))
    }

    #[test]
    fn routes() {
        assert_eq!(r(&[]), Ok(Run::Open(None)));
        for a in ["-h", "--help", "help"] {
            assert_eq!(r(&[a]), Ok(Run::Help));
        }
        // Help wins over whatever follows it.
        assert_eq!(r(&["--help", "x"]), Ok(Run::Help));
        for a in ["-v", "--version"] {
            assert_eq!(r(&[a]), Ok(Run::Version));
        }
        let Ok(Run::Search(rest)) = r(&["search", "dune", "--category", "movies"]) else {
            panic!("search should route");
        };
        assert_eq!(rest, ["dune", "--category", "movies"]);
        assert_eq!(r(&["search"]), Ok(Run::Search(&[])));
        assert_eq!(r(&["update"]), Ok(Run::Update));
    }

    #[test]
    fn rejects_unknown_and_bad_input() {
        let e = r(&["--daemon"]).unwrap_err();
        assert!(e.starts_with("unknown argument '--daemon'") && e.contains("usage:"));
        // Anything after a magnet is not understood either.
        let hex = "abcdef0123456789abcdef0123456789abcdef01";
        assert!(r(&[hex, "extra"]).unwrap_err().contains("unknown argument"));
        assert!(
            r(&["not-a-magnet"])
                .unwrap_err()
                .contains("is not a magnet link")
        );
        assert_eq!(r(&[hex]), Ok(Run::Open(Some(hex))));
    }
}
