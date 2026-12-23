mod config;
mod engine;

fn main() {
    let cfg = config::load();
    println!("torlink: downloads go to {}", cfg.download_dir.display());
}
