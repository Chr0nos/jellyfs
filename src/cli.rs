//! Command-line arguments. Every setting is an argument; some also come from
//! environment variables. There is deliberately no password flag or variable.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use reqwest::Url;

#[derive(Debug, Parser)]
#[command(
    name = "jellyfs",
    version,
    about = "Mount a Jellyfin library as a read-only FUSE filesystem"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Mount the filesystem.
    Mount(MountArgs),
    /// Test the connection and login, then list the libraries.
    Check(CheckArgs),
    /// Print the virtual tree without mounting.
    Tree(TreeArgs),
}

impl Command {
    pub fn common(&self) -> &CommonArgs {
        match self {
            Command::Mount(a) => &a.common,
            Command::Check(a) => &a.common,
            Command::Tree(a) => &a.common,
        }
    }
}

/// Arguments shared by every command.
#[derive(Debug, Clone, Args)]
pub struct CommonArgs {
    /// Jellyfin server URL (http:// is assumed when no scheme is given).
    #[arg(long, env = "JELLYFS_SERVER", value_parser = parse_server_url)]
    pub server: Url,

    /// Jellyfin user to log in as.
    #[arg(long, env = "JELLYFS_USERNAME")]
    pub username: String,

    /// File whose first line is the password. Otherwise the password is read from stdin.
    #[arg(long, env = "JELLYFS_PASSWORD_FILE")]
    pub password_file: Option<PathBuf>,

    /// Log level, `error` to `trace` [default: RUST_LOG, else info].
    #[arg(long, env = "JELLYFS_LOG")]
    pub log_level: Option<String>,

    /// Connection timeout, in seconds.
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u64).range(1..))]
    pub connect_timeout: u64,

    /// Read timeout, in seconds; also the overall deadline per operation.
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(1..))]
    pub read_timeout: u64,

    /// Retries on network errors and 5xx responses.
    #[arg(long, default_value_t = 3)]
    pub retries: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ReadEndpoint {
    /// `GET /Videos/{id}/stream?static=true`
    Stream,
    /// `GET /Items/{id}/Download`
    Download,
}

#[derive(Debug, Clone, Args)]
pub struct MountArgs {
    #[command(flatten)]
    pub common: CommonArgs,

    /// Existing empty folder to mount on.
    pub mountpoint: PathBuf,

    /// Stay attached to the terminal.
    #[arg(long)]
    pub foreground: bool,

    /// Allow other users to access the mount (needs `user_allow_other` in /etc/fuse.conf).
    #[arg(long)]
    pub allow_other: bool,

    /// Only expose this library (name or id). Repeatable.
    #[arg(long = "library")]
    pub libraries: Vec<String>,

    /// Route used to read file bytes.
    #[arg(long, value_enum, default_value_t = ReadEndpoint::Stream)]
    pub read_endpoint: ReadEndpoint,

    /// Metadata cache TTL, in seconds.
    #[arg(long, default_value_t = 300)]
    pub metadata_ttl: u64,

    /// Block cache unit, in KiB.
    #[arg(long, default_value_t = 4096, value_parser = clap::value_parser!(u64).range(4..))]
    pub block_size: u64,

    /// Block cache budget, in MiB.
    #[arg(long, default_value_t = 512)]
    pub cache_size: u64,

    /// Blocks fetched ahead on sequential reads.
    #[arg(long, default_value_t = 2)]
    pub readahead: u32,

    /// Maximum concurrent downloads.
    #[arg(long, default_value_t = 8, value_parser = clap::value_parser!(u32).range(1..))]
    pub max_fetches: u32,
}

#[derive(Debug, Clone, Args)]
pub struct CheckArgs {
    #[command(flatten)]
    pub common: CommonArgs,
}

#[derive(Debug, Clone, Args)]
pub struct TreeArgs {
    #[command(flatten)]
    pub common: CommonArgs,

    /// Maximum depth to print.
    #[arg(long)]
    pub depth: Option<usize>,

    /// Only print this library (name or id). Repeatable.
    #[arg(long = "library")]
    pub libraries: Vec<String>,
}

/// Parse the server URL, defaulting to `http://` and dropping a trailing slash
/// so that a reverse-proxy base path (`https://host/jellyfin/`) is kept.
pub fn parse_server_url(s: &str) -> Result<Url, String> {
    let s = s.trim();
    let with_scheme = if s.contains("://") {
        s.to_string()
    } else {
        format!("http://{s}")
    };
    let mut url = Url::parse(&with_scheme).map_err(|e| format!("invalid URL: {e}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!(
            "unsupported scheme `{}`, use http or https",
            url.scheme()
        ));
    }
    if url.host().is_none() {
        return Err("URL has no host".into());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("URL must not contain a query or fragment".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("URL must not contain credentials; use --username".into());
    }
    let path = url.path().trim_end_matches('/').to_string();
    url.set_path(&path);
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(args)
    }

    #[test]
    fn mount_defaults() {
        let cli = parse(&[
            "jellyfs",
            "mount",
            "--server",
            "https://jf.example/",
            "--username",
            "alice",
            "/mnt/jf",
        ])
        .unwrap();
        let Command::Mount(m) = cli.command else {
            panic!("not mount")
        };
        assert_eq!(m.common.server.as_str(), "https://jf.example/");
        assert_eq!(m.common.connect_timeout, 10);
        assert_eq!(m.common.read_timeout, 30);
        assert_eq!(m.common.retries, 3);
        assert_eq!(m.read_endpoint, ReadEndpoint::Stream);
        assert_eq!(m.metadata_ttl, 300);
        assert_eq!(m.block_size, 4096);
        assert_eq!(m.cache_size, 512);
        assert_eq!(m.readahead, 2);
        assert_eq!(m.max_fetches, 8);
        assert!(!m.foreground && !m.allow_other);
        assert!(m.libraries.is_empty());
    }

    #[test]
    fn repeatable_library_and_endpoint() {
        let cli = parse(&[
            "jellyfs",
            "mount",
            "--server",
            "h:8096",
            "--username",
            "a",
            "--library",
            "Movies",
            "--library",
            "Shows",
            "--read-endpoint",
            "download",
            "/m",
        ])
        .unwrap();
        let Command::Mount(m) = cli.command else {
            panic!("not mount")
        };
        assert_eq!(m.libraries, ["Movies", "Shows"]);
        assert_eq!(m.read_endpoint, ReadEndpoint::Download);
    }

    #[test]
    fn no_password_flag() {
        let err = parse(&[
            "jellyfs",
            "check",
            "--server",
            "h",
            "--username",
            "a",
            "--password",
            "x",
        ])
        .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
    }

    #[test]
    fn server_and_username_required() {
        assert!(
            parse(&["jellyfs", "check", "--username", "a"]).is_err()
                || std::env::var("JELLYFS_SERVER").is_ok()
        );
        assert!(
            parse(&["jellyfs", "check", "--server", "h"]).is_err()
                || std::env::var("JELLYFS_USERNAME").is_ok()
        );
    }

    #[test]
    fn server_url_normalization() {
        assert_eq!(
            parse_server_url("192.0.2.1:8096").unwrap().as_str(),
            "http://192.0.2.1:8096/"
        );
        assert_eq!(
            parse_server_url("https://jf.example.org/")
                .unwrap()
                .as_str(),
            "https://jf.example.org/"
        );
        assert_eq!(
            parse_server_url("https://host/jellyfin/").unwrap().as_str(),
            "https://host/jellyfin"
        );
        assert!(parse_server_url("ftp://host").is_err());
        assert!(parse_server_url("http://u:p@host").is_err());
        assert!(parse_server_url("http://host/?a=b").is_err());
    }
}
