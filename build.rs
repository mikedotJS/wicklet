fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // `compile` adds a Mach-O load command (libsui). Without spare header room
    // it overwrites the first function of `__text`.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-link-arg-bins=-Wl,-headerpad,0x1000");
    }
}
