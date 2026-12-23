mod config;
mod engine;
mod search;
mod sources;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        // Exit at once: a source cut off at the deadline may still hold a DNS
        // lookup that would keep the runtime from shutting down.
        Some("search") => std::process::exit(search::run(&args[1..]).await),
        _ => {
            let cfg = config::load();
            println!("torlink: downloads go to {}", cfg.download_dir.display());
        }
    }
}
