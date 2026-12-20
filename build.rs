fn main() {
    // The release archive `axl-server`'s install hint names (src/cli/forward.rs).
    println!(
        "cargo:rustc-env=AXL_TARGET={}",
        std::env::var("TARGET").unwrap()
    );
    println!("cargo:rerun-if-changed=migrations");
}
