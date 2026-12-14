mod alloc;
mod compile;
mod config;
mod engine;
mod host;
mod metrics;
mod pool;
mod server;

use anyhow::{Context as _, Result};
use clap::{Parser, Subcommand};
use std::{path::PathBuf, sync::Arc, time::Duration};

#[derive(Parser)]
#[command(name = "wicklet", version, about = "A small runtime for Hono apps")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Start all sockets and services
    Serve {
        config: PathBuf,
        /// Recreate a service's runtimes when its bundle changes
        #[arg(long)]
        watch: bool,
    },
    /// Load every bundle, validate bindings, then exit
    Check { config: PathBuf },
    /// Write one binary with the configuration and bundles embedded
    Compile {
        config: PathBuf,
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Run a bundle once (migrations, tests)
    Run {
        file: PathBuf,
        /// Take bindings from this configuration
        #[arg(long, requires = "service")]
        config: Option<PathBuf>,
        /// Service whose bindings are passed as `env`
        #[arg(long, requires = "config")]
        service: Option<String>,
    },
}

/// `run`: evaluate a module, then call its default export, if a function.
async fn run_once(file: PathBuf, config: Option<PathBuf>, service: Option<String>) -> Result<()> {
    let source = std::fs::read_to_string(&file)
        .with_context(|| format!("cannot read {}", file.display()))?;
    let registry = Arc::new(pool::Registry::default());
    let main = tokio::runtime::Handle::current();
    let (service, base) = match (config, service) {
        (Some(path), Some(name)) => {
            let app = server::App::Files(path.clone());
            let loaded = app.load()?;
            // Service bindings need the other services running.
            registry.replace(server::build_pools(&loaded, &registry).await?);
            let service = loaded
                .config
                .services
                .into_iter()
                .find(|s| s.name == name)
                .with_context(|| format!("no service named `{name}`"))?;
            (service, server::base_of(&path))
        }
        _ => {
            let service = config::Config::parse("[[service]]\nname = \"run\"\nentry = \"run.js\"\nmemory_limit_mb = 256\ntimeout_ms = 300000\n")?
                .services
                .remove(0);
            (service, PathBuf::from("."))
        }
    };
    let grants = pool::grants(&service, &base, &registry, &main)?;
    // The engine needs its own thread and current-thread runtime.
    let task = tokio::task::spawn_blocking(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let engine = engine::Engine::new(
                    grants,
                    &engine::Script::Source(source.into()),
                    service.memory_limit_mb << 20,
                    Duration::from_millis(service.timeout_ms),
                    Arc::default(),
                    false,
                )
                .await?;
                if engine.unhealthy() {
                    anyhow::bail!("script failed with an uncaught error");
                }
                Ok(())
            })
    });
    task.await?
}

// QuickJS allocates through Rust's allocator: about 30 % of request CPU.
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        // I/O only: JS runs on the instance threads.
        .worker_threads(2)
        .max_blocking_threads(16)
        .enable_all()
        .build()?;
    runtime.block_on(async {
        // A compiled binary serves its embedded application.
        if let Some(app) = compile::embedded()? {
            return server::serve(app, false).await;
        }
        match Cli::parse().command {
            Command::Serve { config, watch } => {
                server::serve(server::App::Files(config), watch).await
            }
            Command::Check { config } => {
                let loaded = server::App::Files(config).load()?;
                let registry = Arc::new(pool::Registry::default());
                server::build_pools(&loaded, &registry).await?;
                println!("OK: {} service(s) loaded", loaded.config.services.len());
                Ok(())
            }
            Command::Compile { config, output } => {
                compile::compile(&config, &output).await?;
                println!("wrote {}", output.display());
                Ok(())
            }
            Command::Run {
                file,
                config,
                service,
            } => run_once(file, config, service).await,
        }
    })
}
