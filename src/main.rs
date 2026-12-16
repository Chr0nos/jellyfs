use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::Parser;
use tracing::warn;
use tracing_subscriber::EnvFilter;

use jellyfs::cli::{CheckArgs, Cli, Command, CommonArgs};
use jellyfs::jellyfin::{ClientConfig, JellyfinClient};
use jellyfs::{password, state};

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Err(e) = init_logging(cli.command.common()) {
        eprintln!("jellyfs: error: {e:#}");
        return ExitCode::FAILURE;
    }
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("jellyfs: error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// `--log-level`/`JELLYFS_LOG` applies to jellyfs only (dependencies stay at
/// `warn`); otherwise `RUST_LOG` is used as-is; otherwise `info`.
fn init_logging(common: &CommonArgs) -> Result<()> {
    let filter = match (&common.log_level, std::env::var("RUST_LOG")) {
        (Some(level), _) => {
            let level = level.trim().to_ascii_lowercase();
            if !["error", "warn", "info", "debug", "trace"].contains(&level.as_str()) {
                bail!("invalid log level `{level}` (expected error, warn, info, debug or trace)");
            }
            EnvFilter::try_new(format!("warn,jellyfs={level}"))?
        }
        (None, Ok(rust_log)) if !rust_log.is_empty() => {
            EnvFilter::try_new(rust_log).context("invalid RUST_LOG")?
        }
        _ => EnvFilter::new("warn,jellyfs=info"),
    };
    tracing_subscriber::fmt()
        .compact()
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .init();
    Ok(())
}

fn run(cli: Cli) -> Result<()> {
    let common = cli.command.common().clone();
    let host = common.server.host_str().unwrap_or_default().to_string();
    if common.server.scheme() == "http" && !is_local(&host) {
        warn!(server = %common.server, "plain http: the password and token travel unencrypted");
    }
    // Read the password before anything else (and before any fork later on).
    let password =
        password::read_password(common.password_file.as_deref(), &common.username, &host)?;

    let state_dir = state::state_dir()?;
    let device_id = state::load_or_create_device_id(&state_dir)?;
    let client = JellyfinClient::new(ClientConfig {
        server: common.server.clone(),
        username: common.username.clone(),
        password,
        device_name: state::hostname(),
        device_id,
        connect_timeout: Duration::from_secs(common.connect_timeout),
        read_timeout: Duration::from_secs(common.read_timeout),
        retries: common.retries,
    })?;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("cannot start the tokio runtime")?;

    match cli.command {
        Command::Check(args) => rt.block_on(check(&client, &args)),
        Command::Tree(_) => bail!("`tree` is not implemented yet (milestone M1)"),
        Command::Mount(_) => bail!("`mount` is not implemented yet (milestone M2)"),
    }
}

fn is_local(host: &str) -> bool {
    let h = host.trim_start_matches('[').trim_end_matches(']');
    h == "localhost"
        || h.parse::<std::net::IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
}

async fn check(client: &JellyfinClient, _args: &CheckArgs) -> Result<()> {
    let public = client.public_info().await?;
    println!(
        "Server:    {} ({} {})",
        client.base_url(),
        public.server_name.as_deref().unwrap_or("?"),
        public.version.as_deref().unwrap_or("?")
    );
    client.login().await?;
    let result = check_logged_in(client).await;
    if let Err(e) = client.logout().await {
        warn!(error = e.chain(), "logout failed");
    }
    result
}

async fn check_logged_in(client: &JellyfinClient) -> Result<()> {
    let info = client.system_info().await?;
    println!(
        "Login:     ok (user id {})",
        client.user_id().unwrap_or_default()
    );
    println!("Version:   {}", info.version.as_deref().unwrap_or("?"));
    let views = client.user_views().await?;
    println!("Libraries: {}", views.len());
    for v in &views {
        let kind = v.collection_type.as_deref().unwrap_or("mixed");
        let note = match kind {
            "movies" | "tvshows" | "homevideos" | "mixed" | "folders" => "",
            _ => "  (not exposed in V1)",
        };
        println!("  - {} [{kind}] id={}{note}", v.name, v.id);
    }
    Ok(())
}
