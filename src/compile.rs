//! `compile`: one executable carrying the configuration and the bytecode of
//! every bundle.

use crate::{
    engine::{compile_bytecode, Script},
    server::{base_of, App},
};
use anyhow::{anyhow, Context as _, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

const SECTION: &str = "honort";

#[derive(Serialize, Deserialize)]
struct Payload {
    /// The TOML text, re-parsed at startup.
    config: String,
    /// `(service name, QuickJS bytecode)`.
    bundles: Vec<(String, Vec<u8>)>,
}

pub async fn compile(config_path: &Path, output: &Path) -> Result<()> {
    let (config, text) = crate::config::Config::load(config_path)?;
    let base = base_of(config_path);
    let mut bundles = Vec::new();
    for service in &config.services {
        let path = base.join(&service.entry);
        let source = std::fs::read_to_string(&path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        let bytecode = compile_bytecode("app.js", &source)
            .await
            .with_context(|| format!("service `{}`", service.name))?;
        bundles.push((service.name.clone(), bytecode));
    }
    let data = postcard::to_stdvec(&Payload {
        config: text,
        bundles,
    })?;
    let executable = std::fs::read(std::env::current_exe()?)?;
    let mut file = std::fs::File::create(output)
        .with_context(|| format!("cannot create {}", output.display()))?;
    inject(executable, data, &mut file)?;
    drop(file);
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(output, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn inject(executable: Vec<u8>, data: Vec<u8>, out: &mut std::fs::File) -> Result<()> {
    libsui::Macho::from(executable)
        .and_then(|m| m.write_section(SECTION, data))
        .and_then(|m| m.build_and_sign(out))
        .map_err(|e| anyhow!("cannot embed into the executable: {e}"))
}

#[cfg(not(target_os = "macos"))]
fn inject(executable: Vec<u8>, data: Vec<u8>, out: &mut std::fs::File) -> Result<()> {
    libsui::Elf::new(&executable)
        .append(SECTION, &data, out)
        .map_err(|e| anyhow!("cannot embed into the executable: {e}"))
}

/// The app embedded in the running executable, if any. Relative data paths
/// resolve against the executable's directory.
pub fn embedded() -> Result<Option<App>> {
    let Some(data) = libsui::find_section(SECTION)? else {
        return Ok(None);
    };
    let payload: Payload = postcard::from_bytes(data).context("corrupt embedded application")?;
    let config = crate::config::Config::parse(&payload.config)?;
    let executable = std::env::current_exe()?;
    Ok(Some(App::Embedded {
        config: Box::new(config),
        scripts: payload
            .bundles
            .into_iter()
            .map(|(name, bytes)| (name, Script::Bytecode(bytes.into())))
            .collect(),
        base: base_of(&executable),
    }))
}
