mod config;

fn main() {
    let cfg = config::load();
    println!("torlink: downloads go to {}", cfg.download_dir.display());
}
