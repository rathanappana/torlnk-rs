// Exposes the target triple, so `torlnk update` knows which release binary is its own.
fn main() {
    println!(
        "cargo:rustc-env=TORLINK_TARGET={}",
        std::env::var("TARGET").unwrap()
    );
}
