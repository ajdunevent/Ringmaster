fn main() {
    // Reruns, and so changes, whenever anything in this crate or the protocol crates does.
    for dir in ["src", "../ringconn/src", "../colmi/src", "../ultrahuman/src"] {
        println!("cargo:rerun-if-changed={dir}");
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    println!("cargo:rustc-env=RINGMASTER_BUILD={}-{now:x}", std::env::var("CARGO_PKG_VERSION").unwrap_or_default());
}
