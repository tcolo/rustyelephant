fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // the default of 1 MB is less than what STACK in src/lib.rs lets
    // statements use
    if std::env::var("CARGO_CFG_TARGET_FAMILY").is_ok_and(|f| f == "wasm") {
        println!("cargo:rustc-link-arg-cdylib=-zstack-size=4194304");
    }
}
