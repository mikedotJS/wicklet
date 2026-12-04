use rquickjs::{module::WriteOptions, Context, Module, Runtime};
use std::{env, fs, path::PathBuf};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/js/runtime.js");

    // The runtime layer ships as QuickJS bytecode: parsing it at startup costs
    // about as much as the rest of a cold start.
    let source = fs::read("src/js/runtime.js")?;
    let runtime = Runtime::new()?;
    let context = Context::full(&runtime)?;
    let bytecode = context.with(|ctx| {
        Module::declare(ctx, "runtime.js", source)?.write(WriteOptions {
            strip_source: true,
            ..WriteOptions::default()
        })
    })?;
    fs::write(
        PathBuf::from(env::var("OUT_DIR")?).join("runtime.qjsc"),
        bytecode,
    )?;

    // `compile` adds a Mach-O load command (libsui). Without spare header room
    // it overwrites the first function of `__text`.
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-link-arg-bins=-Wl,-headerpad,0x1000");
    }
    Ok(())
}
