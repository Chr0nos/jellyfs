//! Command-line arguments. Every setting is an argument; some also come from
//! environment variables. There is deliberately no password flag or variable.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use reqwest::Url;

use crate::tree::Naming;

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
    /// Prepare the local IMDb title index that `--media-title-lang` reads.
    Titles(TitlesArgs),
}

impl Command {
    /// The arguments shared by every command. `titles` talks to no server,
    /// so it has none.
    pub fn common(&self) -> Option<&CommonArgs> {
        match self {
            Command::Mount(a) => Some(&a.common),
            Command::Check(a) => Some(&a.common),
            Command::Tree(a) => Some(&a.common),
            Command::Titles(_) => None,
        }
    }

    /// The naming arguments, for the two commands that name things.
    pub fn naming(&self) -> Option<&NamingArgs> {
        match self {
            Command::Mount(a) => Some(&a.naming),
            Command::Tree(a) => Some(&a.naming),
            Command::Check(_) | Command::Titles(_) => None,
        }
    }
}

/// `jellyfs titles`: fetch IMDb's title-aliases dump and build the index
/// `--media-title-lang` reads. Nothing here touches a Jellyfin server.
#[derive(Debug, Clone, Args)]
pub struct TitlesArgs {
    #[command(subcommand)]
    pub action: TitlesAction,
}

#[derive(Debug, Clone, Subcommand)]
pub enum TitlesAction {
    /// Download the dump (~504 MiB) into the state directory. One time.
    Download,
    /// Scan the dump and write one index per language given.
    Build {
        /// Language to index; repeatable (`fr`, `en`, `de`).
        #[arg(long, required = true, value_parser = parse_lang)]
        lang: Vec<String>,
    },
    /// Show the dump and the built indexes, with their sizes.
    List,
    /// Remove the built indexes; `--dump` also removes the download.
    Clean {
        /// Also remove the downloaded dump (~504 MiB).
        #[arg(long)]
        dump: bool,
    },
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
    #[cfg_attr(
        windows,
        arg(help = "Drive letter (e.g. J:) or a folder that does not exist yet, to mount on")
    )]
    pub mountpoint: PathBuf,

    /// Run in the background: return once the mount is live, log to
    /// ~/.local/state/jellyfs/jellyfs.log. Default: stay in the foreground.
    #[cfg(unix)]
    #[arg(short = 'd', long)]
    pub detach: bool,

    /// Allow other users to access the mount (needs `user_allow_other` in /etc/fuse.conf).
    #[cfg(unix)]
    #[arg(long)]
    pub allow_other: bool,

    /// Only expose this library (name or id). Repeatable.
    #[arg(long = "library")]
    pub libraries: Vec<String>,

    #[command(flatten)]
    pub naming: NamingArgs,

    /// Route used to read file bytes.
    #[arg(long, value_enum, default_value_t = ReadEndpoint::Stream)]
    pub read_endpoint: ReadEndpoint,

    /// Metadata cache TTL, in seconds.
    #[arg(long, default_value_t = 300)]
    pub metadata_ttl: u64,

    /// Block cache unit, e.g. 4M, 1MiB, 512k (a plain number is in KiB), 4 KiB to 64 MiB.
    #[arg(long, default_value = "4MiB", value_parser = parse_block_size)]
    pub block_size: u64,

    /// Block cache budget in memory, e.g. 512M, 4G, 4gb (a plain number is in MiB).
    #[arg(long, default_value = "512MiB", value_parser = parse_cache_size)]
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

    #[command(flatten)]
    pub naming: NamingArgs,
}

#[derive(Debug, Clone, Args)]
pub struct NamingArgs {
    /// Name folders and files as they are on the server's disk instead of
    /// from Jellyfin's metadata (libraries keep their Jellyfin names).
    #[arg(long)]
    pub original_names: bool,

    /// Name movies, series and episodes with their title in this language
    /// (e.g. `fr`, `fr-FR`), looked up in the local IMDb index. Incompatible
    /// with --original-names. Build the index first with `jellyfs titles`.
    #[arg(long, value_parser = parse_lang, conflicts_with = "original_names")]
    pub media_title_lang: Option<String>,
}

impl NamingArgs {
    pub fn naming(&self) -> Naming {
        if self.original_names {
            Naming::Original
        } else {
            Naming::Jellyfin
        }
    }

    /// The language `--media-title-lang` asks for, if any.
    pub fn title_lang(&self) -> Option<&str> {
        self.media_title_lang.as_deref()
    }
}

/// A language code: `fr`, `fr-FR`, `en-US`, `pt-BR`, `zh-CN`. Canonicalised to
/// a lower-case language and an upper-case region.
pub fn parse_lang(s: &str) -> Result<String, String> {
    let t = s.trim();
    let mut parts = t.split('-');
    let lang = parts.next().unwrap_or_default();
    if !(2..=3).contains(&lang.len()) || !lang.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Err(format!(
            "`{s}` is not a language code (expected 2 or 3 letters, e.g. fr, eng)"
        ));
    }
    let lang = lang.to_ascii_lowercase();
    let Some(region) = parts.next() else {
        return Ok(lang);
    };
    if parts.next().is_some() {
        return Err(format!(
            "`{s}` has too many parts (expected <lang> or <lang>-<REGION>)"
        ));
    }
    let ok = (region.len() == 2 && region.bytes().all(|b| b.is_ascii_alphabetic()))
        || (region.len() == 3 && region.bytes().all(|b| b.is_ascii_digit()));
    if !ok {
        return Err(format!(
            "`{region}` is not a region code (expected 2 letters or 3 digits, e.g. FR, 001)"
        ));
    }
    Ok(format!("{lang}-{}", region.to_ascii_uppercase()))
}

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;

/// Parse a size such as `4G`, `4gb`, `4 GiB`, `512m`, `64k` or `1048576b` into
/// bytes. Units are binary whatever the spelling (`gb` = `GiB`, as for memory
/// sizes); a plain number is in `default_unit` bytes.
pub fn parse_size(s: &str, default_unit: u64) -> Result<u64, String> {
    let t = s.trim().to_ascii_lowercase().replace(['_', ' '], "");
    let split = t
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let mult = match unit {
        "" => default_unit,
        "b" => 1,
        "k" | "kb" | "kib" => KIB,
        "m" | "mb" | "mib" => MIB,
        "g" | "gb" | "gib" => 1024 * MIB,
        "t" | "tb" | "tib" => 1024 * 1024 * MIB,
        _ => return Err(format!("unknown size unit `{unit}` (use k, M, G or T)")),
    };
    let value: f64 = num
        .parse()
        .map_err(|_| format!("`{s}` is not a size (e.g. 512M, 4G)"))?;
    if !value.is_finite() || value < 0.0 {
        return Err(format!("`{s}` is not a size"));
    }
    let bytes = value * mult as f64;
    if bytes > u64::MAX as f64 {
        return Err(format!("`{s}` is too large"));
    }
    Ok(bytes.round() as u64)
}

/// `--block-size`: 4 KiB to 64 MiB, plain number in KiB.
pub fn parse_block_size(s: &str) -> Result<u64, String> {
    let v = parse_size(s, KIB)?;
    if !(4 * KIB..=64 * MIB).contains(&v) {
        return Err("block size must be between 4 KiB and 64 MiB".into());
    }
    Ok(v)
}

/// `--cache-size`: plain number in MiB, at least 1 MiB.
pub fn parse_cache_size(s: &str) -> Result<u64, String> {
    let v = parse_size(s, MIB)?;
    if v < MIB {
        return Err("cache size must be at least 1 MiB".into());
    }
    Ok(v)
}

/// Bytes as a short human-readable size (`512 MiB`, `4 GiB`, `1.5 GiB`).
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u + 1 < UNITS.len() {
        v /= 1024.0;
        u += 1;
    }
    if v.fract() == 0.0 {
        format!("{v:.0} {}", UNITS[u])
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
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

/// `J:`-style drive letter (a Windows mount point).
pub fn is_drive_letter(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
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
        assert_eq!(m.block_size, 4 * MIB);
        assert_eq!(m.cache_size, 512 * MIB);
        assert_eq!(m.readahead, 2);
        assert_eq!(m.max_fetches, 8);
        #[cfg(unix)]
        assert!(!m.detach && !m.allow_other);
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
    fn sizes() {
        let g = 1024 * MIB;
        assert_eq!(parse_size("4gb", MIB), Ok(4 * g));
        assert_eq!(parse_size("4G", MIB), Ok(4 * g));
        assert_eq!(parse_size("4 GiB", MIB), Ok(4 * g));
        assert_eq!(parse_size("1.5g", MIB), Ok(3 * g / 2));
        assert_eq!(parse_size("512", MIB), Ok(512 * MIB));
        assert_eq!(parse_size("512m", MIB), Ok(512 * MIB));
        assert_eq!(parse_size("64k", MIB), Ok(64 * KIB));
        assert_eq!(parse_size("100b", MIB), Ok(100));
        assert_eq!(parse_size("4096", KIB), Ok(4 * MIB));
        assert!(parse_size("4x", MIB).is_err());
        assert!(parse_size("gb", MIB).is_err());
        assert!(parse_size("-1g", MIB).is_err());
        assert_eq!(parse_cache_size("4gb"), Ok(4 * g));
        assert!(parse_cache_size("100k").is_err());
        assert_eq!(parse_block_size("4096"), Ok(4 * MIB)); // old meaning: KiB
        assert_eq!(parse_block_size("1M"), Ok(MIB));
        assert!(parse_block_size("1k").is_err());
        assert!(parse_block_size("1g").is_err());
        assert_eq!(format_size(512 * MIB), "512 MiB");
        assert_eq!(format_size(4 * g), "4 GiB");
        assert_eq!(format_size(3 * g / 2), "1.5 GiB");
    }

    #[test]
    fn detach_and_sizes_on_command_line() {
        let mut args = vec![
            "jellyfs",
            "mount",
            "--server",
            "h",
            "--username",
            "a",
            "--cache-size",
            "4gb",
            "--block-size",
            "8M",
            "/m",
        ];
        let Command::Mount(m) = parse(&args).unwrap().command else {
            panic!("not mount")
        };
        args.insert(6, "-d");
        // `--detach` exists on Unix only.
        #[cfg(unix)]
        {
            let Command::Mount(d) = parse(&args).unwrap().command else {
                panic!("not mount")
            };
            assert!(d.detach && !m.detach);
        }
        #[cfg(not(unix))]
        assert!(parse(&args).is_err());
        assert_eq!(m.cache_size, 4 * 1024 * MIB);
        assert_eq!(m.block_size, 8 * MIB);
        assert!(
            parse(&[
                "jellyfs",
                "mount",
                "--server",
                "h",
                "--username",
                "a",
                "--cache-size",
                "lots",
                "/m"
            ])
            .is_err()
        );
    }

    #[test]
    fn drive_letters() {
        assert!(is_drive_letter("J:"));
        assert!(is_drive_letter("z:"));
        assert!(!is_drive_letter("J:\\"));
        assert!(!is_drive_letter("JJ"));
        assert!(!is_drive_letter("1:"));
        assert!(!is_drive_letter("C:\\media"));
    }

    #[test]
    fn language_codes() {
        assert_eq!(parse_lang("fr").unwrap(), "fr");
        assert_eq!(parse_lang(" FR ").unwrap(), "fr");
        assert_eq!(parse_lang("eng").unwrap(), "eng");
        assert_eq!(parse_lang("fr-FR").unwrap(), "fr-FR");
        assert_eq!(parse_lang("en-us").unwrap(), "en-US");
        assert_eq!(parse_lang("zh-CN").unwrap(), "zh-CN");
        assert_eq!(parse_lang("pt-BR").unwrap(), "pt-BR");
        assert!(parse_lang("").is_err());
        assert!(parse_lang("f").is_err());
        assert!(parse_lang("france").is_err());
        assert!(parse_lang("12").is_err());
        assert!(parse_lang("fr-X").is_err());
        assert!(parse_lang("fr-FR-XX").is_err());
    }

    fn tree_args(extra: &[&str]) -> Result<Cli, clap::Error> {
        let mut args = vec!["jellyfs", "tree", "--server", "h", "--username", "a"];
        args.extend(extra);
        Cli::try_parse_from(args)
    }

    #[test]
    fn media_title_lang_needs_no_credential() {
        // The titles come from a local index, so there is no key file to ask
        // for: the flag stands on its own.
        let cli = tree_args(&["--media-title-lang", "fr"]).unwrap();
        let Command::Tree(t) = cli.command else {
            panic!("not tree")
        };
        assert_eq!(t.naming.title_lang(), Some("fr"));
        assert_eq!(t.naming.naming(), Naming::Jellyfin);
    }

    #[test]
    fn media_title_lang_conflicts_with_original_names() {
        let err = tree_args(&["--media-title-lang", "fr", "--original-names"]).unwrap_err();
        assert_eq!(
            err.kind(),
            clap::error::ErrorKind::ArgumentConflict,
            "{err}"
        );
    }

    #[test]
    fn titles_needs_no_server_and_build_needs_a_language() {
        // `titles` talks to no Jellyfin server, so it takes no --server.
        assert!(Cli::try_parse_from(["jellyfs", "titles", "download"]).is_ok());
        let err = Cli::try_parse_from(["jellyfs", "titles", "build"]).unwrap_err();
        assert_eq!(
            err.kind(),
            clap::error::ErrorKind::MissingRequiredArgument,
            "{err}"
        );
        let cli =
            Cli::try_parse_from(["jellyfs", "titles", "build", "--lang", "fr", "--lang", "en"])
                .unwrap();
        let Command::Titles(t) = cli.command else {
            panic!("not titles")
        };
        assert!(matches!(
            t.action,
            TitlesAction::Build { ref lang } if lang == &["fr".to_string(), "en".to_string()]
        ));

        // `list` takes nothing; `clean` takes an optional `--dump`.
        let action = |args: &[&str]| {
            let cli = Cli::try_parse_from(args).unwrap();
            match cli.command {
                Command::Titles(t) => t.action,
                _ => panic!("not titles"),
            }
        };
        assert!(matches!(
            action(&["jellyfs", "titles", "list"]),
            TitlesAction::List
        ));
        assert!(matches!(
            action(&["jellyfs", "titles", "clean"]),
            TitlesAction::Clean { dump: false }
        ));
        assert!(matches!(
            action(&["jellyfs", "titles", "clean", "--dump"]),
            TitlesAction::Clean { dump: true }
        ));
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
