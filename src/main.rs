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

state: config.json and engine state follow the Node torlink's folders;
TORLINK_STATE_DIR moves them all under one folder.";

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        // Exit at once: a source cut off at the deadline may still hold a DNS
        // lookup that would keep the runtime from shutting down.
        Some("search") => std::process::exit(search::run(&args[1..]).await),
        Some("-h" | "--help" | "help") => println!("{HELP}"),
        Some("update") => {
            if let Err(e) = update::run().await {
                eprintln!("torlnk: update failed: {e}");
                std::process::exit(1);
            }
        }
        Some("-v" | "--version") => println!("torlnk {}", env!("CARGO_PKG_VERSION")),
        Some(a) if a.starts_with('-') || args.len() > 1 => {
            eprintln!("torlnk: unknown argument '{a}'\n\n{HELP}");
            std::process::exit(1);
        }
        add => std::process::exit(match open(add.map(String::from)).await {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("torlnk: {e}");
                1
            }
        }),
    }
}

async fn open(add: Option<String>) -> Result<(), engine::Error> {
    if let Some(a) = &add
        && tui::parse_input(a).is_none()
    {
        return Err(format!("'{a}' is not a magnet link, info hash or .torrent file").into());
    }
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
