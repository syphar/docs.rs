use anyhow::{Context as _, Result};
use clap::{Parser, Subcommand};
use docs_rs_builder::{Config, RustwideBuilder, queue_builder};
use docs_rs_config::AppConfig as _;
use docs_rs_context::Context;
use docs_rs_database::builders;
use docs_rs_types::{KrateName, Version};
use docs_rs_utils::install_shutdown_signal_handlers;
use std::{sync::Arc, time::Duration};
use tokio::{runtime, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::warn;

/// Keeps this builder listed as running.
///
/// A separate task because the build loop blocks for whole builds.
fn spawn_heartbeat(
    ctx: &Context,
    config: &Config,
    shutdown_token: CancellationToken,
) -> Result<JoinHandle<()>> {
    let pool = ctx.pool()?.clone();
    let name = config.builder_name.clone();
    Ok(ctx.runtime().spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(30));
        loop {
            tokio::select! {
                _ = shutdown_token.cancelled() => break,
                _ = interval.tick() => {}
            }
            let result = async {
                let mut conn = pool.get_async().await?;
                builders::heartbeat(&mut conn, &name).await
            };
            if let Err(err) = result.await {
                warn!(?err, "builder heartbeat failed");
            }
        }
    }))
}

fn main() -> Result<()> {
    let logging_config = docs_rs_logging::Config::from_environment()?;
    docs_rs_rustwide::logging::init(logging_config.log_build_logs);
    let _guard =
        docs_rs_logging::init_with_config(&logging_config).context("error initializing logging")?;

    if let Err(err) = CommandLine::parse().handle_args() {
        eprintln!("error running builder: {:?}", err);
        drop(_guard);
        std::process::exit(1);
    }

    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(
    about = env!("CARGO_PKG_DESCRIPTION"),
    version = docs_rs_utils::BUILD_VERSION,
    rename_all = "kebab-case",
)]
enum CommandLine {
    /// Run a build-server
    Start,

    Build {
        #[command(subcommand)]
        subcommand: BuildSubcommand,
    },
}
impl CommandLine {
    fn handle_args(self) -> Result<()> {
        let runtime = runtime::Builder::new_multi_thread().enable_all().build()?;
        let config = Arc::new(Config::from_environment()?);
        let ctx = runtime.block_on(async {
            Context::builder()
                .with_runtime()
                .await?
                .with_meter_provider()?
                .with_pool()
                .await?
                .with_storage()
                .await?
                .with_maybe_cdn()?
                .with_build_queue()?
                .with_registry_api()
                .await?
                .with_repository_stats()?
                .with_build_limits()?
                .build()
        })?;

        match self {
            Self::Start => {
                // Only the long-running build server watches the shutdown token;
                // one-off commands keep the default Ctrl-C behaviour.
                // Installed before builder initialization, which can be slow.
                let shutdown_token = install_shutdown_signal_handlers(ctx.runtime())?;
                let mut builder = RustwideBuilder::init(config.clone(), &ctx)?;
                if !shutdown_token.is_cancelled() {
                    builder.register()?;
                    let heartbeat = spawn_heartbeat(&ctx, &config, shutdown_token.clone())?;

                    let result = queue_builder(&ctx, &config, builder, &shutdown_token);

                    shutdown_token.cancel();
                    ctx.runtime().block_on(async {
                        let _ = heartbeat.await;
                        let unregistered = async {
                            let mut conn = ctx.pool()?.get_async().await?;
                            builders::unregister(&mut conn, &config.builder_name).await
                        };
                        if let Err(err) = unregistered.await {
                            warn!(?err, "failed to unregister builder");
                        }
                    });
                    result?;
                }
            }
            Self::Build { subcommand } => subcommand.handle_args(ctx, config)?,
        }

        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
enum BuildSubcommand {
    /// Builds documentation for a crate
    Crate {
        /// Crate name
        #[arg(name = "CRATE_NAME")]
        crate_name: KrateName,

        /// Version of crate
        #[arg(name = "CRATE_VERSION")]
        crate_version: Version,
    },

    /// update the currently installed rustup toolchain
    UpdateToolchain {
        /// Update the toolchain only if no toolchain is currently installed
        #[arg(name = "ONLY_FIRST_TIME", long = "only-first-time")]
        only_first_time: bool,
    },

    /// Adds essential files for the installed version of rustc
    AddEssentialFiles,
}

impl BuildSubcommand {
    fn handle_args(self, ctx: Context, config: Arc<Config>) -> Result<()> {
        let rustwide_builder =
            || -> Result<RustwideBuilder> { RustwideBuilder::init(config.clone(), &ctx) };

        match self {
            Self::Crate {
                crate_name,
                crate_version,
            } => {
                let mut builder = rustwide_builder()?;

                builder.update_toolchain_and_add_essential_files()?;

                builder
                    .build_package(&crate_name, &crate_version)
                    .context("Building documentation failed")?;
            }

            Self::UpdateToolchain { only_first_time } => {
                let already_published = ctx.runtime().block_on({
                    let pool = ctx.pool()?;
                    async move {
                        let mut conn = pool
                            .get_async()
                            .await
                            .context("failed to get a database connection")?;

                        sqlx::query_scalar!(
                            r#"SELECT EXISTS(SELECT 1 FROM essential_files) AS "exists!""#
                        )
                        .fetch_one(&mut *conn)
                        .await
                        .map_err(anyhow::Error::from)
                    }
                })?;
                if only_first_time && already_published {
                    println!("update-toolchain was already called in the past, exiting");
                    return Ok(());
                }

                rustwide_builder()?.update_toolchain_and_add_essential_files()?;
            }

            Self::AddEssentialFiles => {
                rustwide_builder()?
                    .add_essential_files()
                    .context("failed to add essential files")?;
            }
        }

        Ok(())
    }
}
