use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::Parser;
use tracing::warn;
use tracing_subscriber::EnvFilter;

use std::io::Write;
use std::sync::Arc;

use futures::FutureExt;
use futures::future::{BoxFuture, join_all};
use tokio::sync::Semaphore;

use jellyfs::cli::{
    CheckArgs, Cli, Command, CommonArgs, MountArgs, TitlesAction, TitlesArgs, TreeArgs,
};
use jellyfs::jellyfin::{ApiError, ClientConfig, JellyfinClient};
use jellyfs::titles::TitleSource;
use jellyfs::tree::{
    DirKind, Entry, EntryKind, LibraryKind, ListingOptions, NameRules, load_children,
};
use jellyfs::{imdb, password, state};

#[cfg(unix)]
use jellyfs::daemon::{self, Reporter};

/// Without `--detach` (Unix only) there is no waiting parent to report to.
#[cfg(not(unix))]
enum Reporter {}

#[cfg(not(unix))]
impl Reporter {
    fn err(self, _msg: &str) {
        match self {}
    }
}

/// Serve allocations of 1 MiB and more (cache blocks, HTTP bodies) with their
/// own mmap, so an evicted block goes back to the OS. glibc otherwise raises
/// its mmap threshold after the first free and serves later blocks from
/// per-thread heaps that it rarely trims: measured on a 4 GiB read with a
/// 512 MiB cache, peak RSS 772 MiB without this, 543 MiB with it.
fn tune_allocator() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: mallopt only changes allocator parameters; called before any thread starts.
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 1 << 20);
    }
}

fn main() -> ExitCode {
    tune_allocator();
    let cli = Cli::parse();
    #[cfg(unix)]
    let detach = matches!(&cli.command, Command::Mount(m) if m.detach);
    #[cfg(not(unix))]
    let detach = false;
    if let Err(e) = init_logging(cli.command.common(), detach) {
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
fn init_logging(common: Option<&CommonArgs>, detach: bool) -> Result<()> {
    let filter = match (
        common.and_then(|c| c.log_level.as_ref()),
        std::env::var("RUST_LOG"),
    ) {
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
    // After `--detach`, stderr becomes the log file: no colour codes there.
    tracing_subscriber::fmt()
        .compact()
        .with_ansi(!detach && std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .init();
    Ok(())
}

fn run(cli: Cli) -> Result<()> {
    let state_dir = state::state_dir()?;
    // `jellyfs titles` prepares the local index: no server, no password, no
    // runtime, and nothing to fork.
    if let Command::Titles(args) = cli.command {
        return titles_command(&state_dir, args);
    }

    let Some(common) = cli.command.common() else {
        bail!("internal error: a command without common arguments reached the server path");
    };
    let common = common.clone();
    let host = common.server.host_str().unwrap_or_default().to_string();
    if common.server.scheme() == "http" && !is_local(&host) {
        warn!(server = %common.server, "plain http: the password and token travel unencrypted");
    }
    // Read the password before anything else (and before any fork later on).
    let password =
        password::read_password(common.password_file.as_deref(), &common.username, &host)?;

    let device_id = state::load_or_create_device_id(&state_dir)?;

    // Background mode: check what can be checked here, then fork before any
    // thread, runtime or HTTP client exists. Only the child returns.
    #[cfg(unix)]
    let mut cli = cli;
    let mut reporter: Option<Reporter> = None;
    #[cfg(unix)]
    if let Command::Mount(args) = &mut cli.command
        && args.detach
    {
        check_mountpoint(&args.mountpoint)?;
        args.mountpoint = std::fs::canonicalize(&args.mountpoint)
            .with_context(|| format!("cannot resolve {}", args.mountpoint.display()))?;
        let log = state_dir.join("jellyfs.log");
        reporter =
            Some(daemon::detach(&log).with_context(|| {
                format!("cannot start in the background (log {})", log.display())
            })?);
        tracing::info!(pid = std::process::id(), "running in the background");
    }

    // `--media-title-lang`: the language asked for, answered by the local
    // IMDb index that `jellyfs titles` builds.
    let title_lang = cli
        .command
        .naming()
        .and_then(|n| n.title_lang())
        .map(str::to_string);

    let client = JellyfinClient::new(ClientConfig {
        server: common.server.clone(),
        username: common.username.clone(),
        password,
        device_name: state::hostname(),
        device_id,
        connect_timeout: Duration::from_secs(common.connect_timeout),
        read_timeout: Duration::from_secs(common.read_timeout),
        retries: common.retries,
    })?
    // Without `--media-title-lang` the `fields=` list stays byte-identical to
    // what jellyfs asked before the flag existed.
    .with_provider_ids(title_lang.is_some());

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("cannot start the tokio runtime")?;

    // One index for the whole run, behind the trait the tree walks against.
    let title_source: Option<Arc<dyn TitleSource>> = match &title_lang {
        Some(lang) => imdb::load(&imdb::imdb_dir(&state_dir), lang)?
            .map(|index| -> Arc<dyn TitleSource> { Arc::new(index) }),
        None => None,
    };

    match cli.command {
        Command::Check(args) => rt.block_on(check(&client, &args)),
        Command::Tree(args) => rt.block_on(tree(client, &args, title_source)),
        Command::Mount(args) => {
            let res = mount(client, &args, rt, &mut reporter, title_source);
            if let (Err(e), Some(r)) = (&res, reporter.take()) {
                r.err(&format!("{e:#}"));
            }
            res
        }
        // Returned to before the runtime is built.
        Command::Titles(_) => unreachable!("handled before the runtime is built"),
    }
}

/// `jellyfs titles`: fetch the dump and build the index `--media-title-lang`
/// reads, and report or remove what is on disk. Runs outside the tokio
/// runtime; the download is the only part that is async.
fn titles_command(state_dir: &std::path::Path, args: TitlesArgs) -> Result<()> {
    let dir = imdb::imdb_dir(state_dir);
    match args.action {
        TitlesAction::Download => {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .context("cannot start the tokio runtime")?;
            let path = rt.block_on(imdb::download(&dir))?;
            println!("{}", path.display());
        }
        TitlesAction::Build { lang } => {
            for path in imdb::build(&dir, &lang)? {
                println!("{}", path.display());
            }
        }
        TitlesAction::List => titles_list(&dir)?,
        TitlesAction::Clean { dump } => titles_clean(&dir, dump)?,
    }
    Ok(())
}

/// `jellyfs titles list`: what is on disk, and how much of it.
fn titles_list(dir: &std::path::Path) -> Result<()> {
    println!("imdb dir: {}", dir.display());
    match imdb::dump_info(dir) {
        Some((_, bytes)) => println!(
            "  {:<5} {:<22} {:>10}",
            "dump",
            imdb::DUMP_FILE,
            size(bytes)
        ),
        None => println!("  {:<5} {:<22} (not downloaded)", "dump", imdb::DUMP_FILE),
    }
    let indexes = imdb::list(dir)?;
    if indexes.is_empty() {
        println!(
            "  no index built; run `jellyfs titles download` then \
             `jellyfs titles build --lang fr`"
        );
        return Ok(());
    }
    for info in indexes {
        let name = info
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("?");
        println!(
            "  {:<5} {:<22} {:>10}  {:>12} titles",
            info.lang,
            name,
            size(info.bytes),
            info.titles
        );
    }
    Ok(())
}

/// `jellyfs titles clean`: remove the built indexes, and the dump with
/// `--dump`.
fn titles_clean(dir: &std::path::Path, dump: bool) -> Result<()> {
    let removed = imdb::clean(dir, dump)?;
    if removed.is_empty() {
        println!("nothing to remove in {}", dir.display());
        return Ok(());
    }
    for path in removed {
        println!("removed {}", path.display());
    }
    Ok(())
}

/// A byte count in MiB when it is big enough for that to mean anything.
fn size(bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else {
        format!("{bytes} B")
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
        let note = match LibraryKind::from_collection_type(v.collection_type) {
            Some(LibraryKind::Movies) => "movies",
            Some(LibraryKind::TvShows) => "tv shows",
            Some(LibraryKind::Music) => "music",
            Some(LibraryKind::Generic) => "browsed by folder",
            None => "not exposed",
        };
        println!("  - {} [{note}] id={}", v.name, v.id);
    }
    Ok(())
}

/// Concurrent folder loads during `tree`.
const TREE_CONCURRENCY: usize = 8;

struct Walked {
    entry: Entry,
    children: Option<Result<Vec<Walked>, ApiError>>,
}

/// Load `dir`'s children and, while `levels` allows, theirs. A failing
/// subfolder is reported in place; only the root failing is fatal.
fn walk(
    client: Arc<JellyfinClient>,
    dir: DirKind,
    filter: Arc<ListingOptions>,
    levels: Option<usize>,
    sem: Arc<Semaphore>,
    titles: Option<Arc<dyn TitleSource>>,
) -> BoxFuture<'static, Result<Vec<Walked>, ApiError>> {
    async move {
        let entries = {
            let source = titles.as_deref();
            let _permit = sem.acquire().await.ok();
            load_children(&client, &dir, &filter, source).await?
        };
        let below = levels.map(|l| l.saturating_sub(1));
        let futs = entries.into_iter().map(|entry| {
            let (client, filter, sem, titles) =
                (client.clone(), filter.clone(), sem.clone(), titles.clone());
            async move {
                let children = match (&entry.kind, below) {
                    (EntryKind::Dir(d), None) => {
                        Some(walk(client, d.clone(), filter, None, sem, titles).await)
                    }
                    (EntryKind::Dir(d), Some(l)) if l > 0 => {
                        Some(walk(client, d.clone(), filter, Some(l), sem, titles).await)
                    }
                    _ => None,
                };
                Walked { entry, children }
            }
        });
        Ok(join_all(futs).await)
    }
    .boxed()
}

#[derive(Default)]
struct Totals {
    dirs: u64,
    files: u64,
    bytes: u64,
    errors: u64,
}

fn print_tree(
    out: &mut impl Write,
    nodes: &[Walked],
    prefix: &str,
    totals: &mut Totals,
) -> std::io::Result<()> {
    for (i, node) in nodes.iter().enumerate() {
        let last = i + 1 == nodes.len();
        let (branch, next) = if last {
            ("└── ", "    ")
        } else {
            ("├── ", "│   ")
        };
        match &node.entry.kind {
            EntryKind::Dir(_) => {
                totals.dirs += 1;
                writeln!(out, "{prefix}{branch}{}/", node.entry.name)?;
            }
            EntryKind::File(f) => {
                totals.files += 1;
                totals.bytes += f.size;
                writeln!(
                    out,
                    "{prefix}{branch}{}  [{}]",
                    node.entry.name,
                    human_size(f.size)
                )?;
            }
        }
        match &node.children {
            Some(Ok(children)) => print_tree(out, children, &format!("{prefix}{next}"), totals)?,
            Some(Err(e)) => {
                totals.errors += 1;
                writeln!(out, "{prefix}{next}<error: {}>", e.chain())?;
            }
            None => {}
        }
    }
    Ok(())
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u + 1 < UNITS.len() {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

async fn tree(
    client: JellyfinClient,
    args: &TreeArgs,
    titles: Option<Arc<dyn TitleSource>>,
) -> Result<()> {
    client.public_info().await?;
    client.login().await?;
    let client = Arc::new(client);
    let filter = Arc::new(ListingOptions {
        libraries: args.libraries.clone(),
        naming: args.naming.naming(),
        names: NameRules::native(),
        title_lang: args.naming.title_lang().map(str::to_string),
    });
    let result = walk(
        client.clone(),
        DirKind::Root,
        filter,
        args.depth,
        Arc::new(Semaphore::new(TREE_CONCURRENCY)),
        titles,
    )
    .await;
    if let Err(e) = client.logout().await {
        warn!(error = e.chain(), "logout failed");
    }
    let nodes = result?;
    if nodes.is_empty() && !args.libraries.is_empty() {
        bail!("no supported library matches {:?}", args.libraries);
    }
    let mut totals = Totals::default();
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    let printed = writeln!(out, "/")
        .and_then(|_| print_tree(&mut out, &nodes, "", &mut totals))
        .and_then(|_| {
            writeln!(
                out,
                "\n{} folders, {} files, {}{}",
                totals.dirs,
                totals.files,
                human_size(totals.bytes),
                if totals.errors > 0 {
                    format!(", {} errors", totals.errors)
                } else {
                    String::new()
                }
            )
        })
        .and_then(|_| out.flush());
    match printed {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(e.into()),
        Ok(()) if totals.errors > 0 => bail!("{} folders could not be listed", totals.errors),
        Ok(()) => Ok(()),
    }
}

fn mount(
    client: JellyfinClient,
    args: &MountArgs,
    rt: tokio::runtime::Runtime,
    reporter: &mut Option<Reporter>,
    titles: Option<Arc<dyn TitleSource>>,
) -> Result<()> {
    use jellyfs::fs::{Core, FsConfig};
    use jellyfs::meta_cache::MetaCache;

    check_mountpoint(&args.mountpoint)?;

    // Fail before mounting if the server is unreachable or the login fails.
    let views = rt.block_on(async {
        client.public_info().await?;
        client.login().await?;
        client.user_views().await
    })?;
    let listing = ListingOptions {
        libraries: args.libraries.clone(),
        naming: args.naming.naming(),
        names: NameRules::native(),
        title_lang: args.naming.title_lang().map(str::to_string),
    };
    let libraries = jellyfs::tree::library_entries(&views, &listing);
    if libraries.is_empty() {
        bail!(
            "no supported library to mount (filter: {:?})",
            args.libraries
        );
    }

    let client = Arc::new(client);
    let meta = MetaCache::new(
        client.clone(),
        listing,
        titles,
        Duration::from_secs(args.metadata_ttl),
    );
    #[cfg(unix)]
    // SAFETY: getuid/getgid cannot fail.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    #[cfg(not(unix))]
    let (uid, gid) = (0, 0);
    let cfg = FsConfig {
        uid,
        gid,
        mount_time: std::time::SystemTime::now(),
        op_timeout: Duration::from_secs(args.common.read_timeout),
        block_size: u32::try_from(args.block_size).unwrap_or(u32::MAX),
        readahead: u64::from(args.readahead),
    };
    let blocks = jellyfs::block_cache::BlockCache::new(
        client.clone(),
        args.read_endpoint,
        args.block_size,
        args.cache_size,
        args.max_fetches as usize,
        rt.handle().clone(),
    );
    let core = Core::new(meta, blocks, cfg);
    let served = serve(core, args, &rt, reporter, libraries.len());
    if let Err(e) = rt.block_on(client.logout()) {
        warn!(error = e.chain(), "logout failed");
    }
    served
}

/// Check the mount point: an existing, empty directory.
#[cfg(unix)]
fn check_mountpoint(path: &std::path::Path) -> Result<()> {
    let meta = std::fs::metadata(path)
        .with_context(|| format!("mount point {} does not exist", path.display()))?;
    if !meta.is_dir() {
        bail!("mount point {} is not a directory", path.display());
    }
    let mut entries = std::fs::read_dir(path)
        .with_context(|| format!("cannot read mount point {}", path.display()))?;
    if entries.next().is_some() {
        bail!(
            "mount point {} is not empty (or something is already mounted there; \
             try `fusermount3 -u {}`)",
            path.display(),
            path.display()
        );
    }
    Ok(())
}

/// Mount with FUSE and serve until Ctrl-C, SIGTERM or an external unmount.
#[cfg(unix)]
fn serve(
    core: jellyfs::fs::Core,
    args: &MountArgs,
    rt: &tokio::runtime::Runtime,
    reporter: &mut Option<Reporter>,
    libraries: usize,
) -> Result<()> {
    use jellyfs::fs::linux::JellyFsLinux;

    let destroyed = Arc::new(tokio::sync::Notify::new());
    let fs = JellyFsLinux::new(core, rt.handle().clone(), destroyed.clone());

    let mut config = fuser::Config::default();
    config.mount_options = vec![
        fuser::MountOption::RO,
        fuser::MountOption::FSName("jellyfs".into()),
        fuser::MountOption::Subtype("jellyfin".into()),
        fuser::MountOption::DefaultPermissions,
        fuser::MountOption::NoAtime,
        fuser::MountOption::AutoUnmount,
    ];
    if args.allow_other {
        config.acl = fuser::SessionACL::All;
    }
    let session = fuser::spawn_mount(fs, &args.mountpoint, &config)
        .with_context(|| format!("cannot mount on {}", args.mountpoint.display()))?;
    tracing::info!(
        mountpoint = %args.mountpoint.display(),
        libraries,
        cache = %jellyfs::cli::format_size(args.cache_size),
        block = %jellyfs::cli::format_size(args.block_size),
        "mounted; unmount with `fusermount3 -u {}`{}",
        args.mountpoint.display(),
        if args.detach { "" } else { " or Ctrl-C" }
    );
    if let Some(r) = reporter.take() {
        r.ok(&format!(
            "mounted {} on {}; unmount with `fusermount3 -u {}`",
            args.common.server,
            args.mountpoint.display(),
            args.mountpoint.display()
        ));
    }

    // Wait for Ctrl-C, SIGTERM, or an external unmount.
    let signalled = rt.block_on(async {
        let mut term =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => true,
            _ = async { match term.as_mut() { Some(t) => { t.recv().await; } None => std::future::pending().await } } => true,
            _ = destroyed.notified() => false,
        }
    });
    let ended = if signalled {
        tracing::info!("signal received, unmounting");
        session.umount_and_join()
    } else {
        session.join()
    };
    if let Err(e) = ended {
        warn!(error = %e, "session ended with an error");
    }
    tracing::info!(mountpoint = %args.mountpoint.display(), "unmounted");
    Ok(())
}

/// Check the mount point: WinFsp creates it, so it must be a free drive
/// letter (`J:`) or a folder that does not exist yet, in an existing folder.
#[cfg(windows)]
fn check_mountpoint(path: &std::path::Path) -> Result<()> {
    let text = path.as_os_str().to_string_lossy();
    if jellyfs::cli::is_drive_letter(&text) {
        if std::path::Path::new(&format!("{text}\\")).exists() {
            bail!("drive {text} is already in use; pick a free drive letter");
        }
        return Ok(());
    }
    if path.exists() {
        bail!(
            "mount point {} already exists; give a free drive letter (e.g. J:) or a folder \
             that does not exist yet (WinFsp creates it)",
            path.display()
        );
    }
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() && !p.is_dir() => {
            bail!("folder {} does not exist", p.display())
        }
        _ => Ok(()),
    }
}

/// Mount with WinFsp and serve until Ctrl-C.
#[cfg(windows)]
fn serve(
    core: jellyfs::fs::Core,
    args: &MountArgs,
    rt: &tokio::runtime::Runtime,
    _reporter: &mut Option<Reporter>,
    libraries: usize,
) -> Result<()> {
    let mount = jellyfs::fs::windows::mount(
        core,
        rt.handle().clone(),
        &args.mountpoint,
        Duration::from_secs(args.metadata_ttl),
    )?;
    tracing::info!(
        mountpoint = %args.mountpoint.display(),
        libraries,
        cache = %jellyfs::cli::format_size(args.cache_size),
        block = %jellyfs::cli::format_size(args.block_size),
        "mounted; unmount with Ctrl-C"
    );
    rt.block_on(tokio::signal::ctrl_c())
        .context("cannot wait for Ctrl-C")?;
    tracing::info!("Ctrl-C received, unmounting");
    drop(mount);
    tracing::info!(mountpoint = %args.mountpoint.display(), "unmounted");
    Ok(())
}
