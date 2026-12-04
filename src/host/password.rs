//! Argon2id binding.

use crate::config::Argon2Params;
use anyhow::{anyhow, bail, Result};
use argon2::{
    password_hash::{rand_core::OsRng, PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
    Algorithm, Argon2, Params, Version,
};
use std::sync::LazyLock;
use tokio::sync::Semaphore;

const MAX_PASSWORD_BYTES: usize = 4096;

/// Each hash allocates `memory_kib`; bounding concurrency bounds the spike.
static PERMITS: LazyLock<Semaphore> = LazyLock::new(|| {
    Semaphore::new(std::thread::available_parallelism().map_or(2, |n| n.get().min(4)))
});

fn engine(p: Argon2Params) -> Result<Argon2<'static>> {
    let params = Params::new(p.memory_kib, p.iterations, p.parallelism, None)
        .map_err(|e| anyhow!("invalid argon2 parameters: {e}"))?;
    Ok(Argon2::new(Algorithm::Argon2id, Version::V0x13, params))
}

pub fn validate(p: Argon2Params) -> Result<()> {
    engine(p).map(drop)
}

pub async fn hash(
    main: &tokio::runtime::Handle,
    password: String,
    params: Argon2Params,
) -> Result<String> {
    if password.len() > MAX_PASSWORD_BYTES {
        bail!("password too long");
    }
    let _permit = PERMITS.acquire().await?;
    main.spawn_blocking(move || {
        let salt = SaltString::generate(&mut OsRng);
        engine(params)?
            .hash_password(password.as_bytes(), &salt)
            .map(|h| h.to_string())
            .map_err(|e| anyhow!("hashing failed: {e}"))
    })
    .await?
}

/// Verifies with the parameters embedded in `phc`, within a cost ceiling so a
/// forged hash cannot exhaust the host.
pub async fn verify(
    main: &tokio::runtime::Handle,
    password: String,
    phc: String,
    configured: Argon2Params,
) -> Result<bool> {
    if password.len() > MAX_PASSWORD_BYTES {
        return Ok(false);
    }
    let _permit = PERMITS.acquire().await?;
    main.spawn_blocking(move || {
        let hash = PasswordHash::new(&phc).map_err(|e| anyhow!("invalid PHC string: {e}"))?;
        if hash.algorithm.as_str() != "argon2id" {
            bail!("not an argon2id hash");
        }
        let params = Params::try_from(&hash).map_err(|e| anyhow!("invalid PHC string: {e}"))?;
        if params.m_cost() > configured.memory_kib.max(65_536) * 4
            || params.t_cost() > configured.iterations.max(4) * 4
            || params.p_cost() > configured.parallelism.max(4) * 4
        {
            bail!("hash cost exceeds the allowed ceiling");
        }
        Ok(Argon2::default()
            .verify_password(password.as_bytes(), &hash)
            .is_ok())
    })
    .await?
}
