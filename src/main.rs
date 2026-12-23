mod config;
mod engine;
mod search;
mod sources;
mod tui;

const HELP: &str = "torlnk: find and download torrents from your terminal

usage:
  torlnk                         open the TUI
  torlnk <magnet|infohash|file>  open the TUI and add it
  torlnk search <query> [--category games|movies|tv|anime] [--timeout 45s]
                                 print one JSON document of merged results

state: config.json and engine state follow the Node torlink's folders;
TORLINK_STATE_DIR moves them all under one folder.";

/// What the command line asks for.
#[derive(Debug, PartialEq)]
enum Run<'a> {
    Search(&'a [String]),
    Help,
    Version,
    /// Open the TUI, adding this magnet, info hash or .torrent first.
    Open(Option<&'a str>),
}

/// Route the arguments; Err is the message to print before exiting 1.
fn route(args: &[String]) -> Result<Run<'_>, String> {
    match args.first().map(String::as_str) {
        Some("search") => Ok(Run::Search(&args[1..])),
        Some("-h" | "--help" | "help") => Ok(Run::Help),
        Some("-v" | "--version") => Ok(Run::Version),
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
    let dir = config::data_dir().join("rs");
    std::fs::create_dir_all(&dir)?;
    let lock = std::fs::File::create(dir.join("lock"))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            return Err("torlink is already open in another window".into());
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
