# jellyfs

`jellyfs` mounts a [Jellyfin](https://jellyfin.org) library as a **read-only filesystem** on
Linux (FUSE) and Windows ([WinFsp](https://winfsp.dev)). Players (mpv, VLC, Kodi) and ordinary tools (`ls`, `cp`, `find`) see movies, episodes and
music as local files. Nothing is downloaded ahead of time, nothing is transcoded, and seeking is fast.

```
/mnt/jellyfin/
├── Movies/
│   ├── Dune (2021)/
│   │   └── Dune (2021).mkv
│   └── Alien (1979)/
│       ├── Alien (1979) - Director's Cut.mkv
│       └── Alien (1979) - Theatrical.mkv
├── Shows/
│   └── The Expanse (2015)/
│       ├── S00/
│       └── S01/
│           ├── The Expanse (2015) S01E01 - Dulcinea.mkv
│           └── The Expanse (2015) S01E09-E10 - Critical Mass.mkv
├── Music/
│   └── Daft Punk/
│       └── Discovery (2001)/
│           ├── 01 - One More Time.flac
│           └── 02 - Aerodynamic.flac
└── Home videos/
```

> **Status: V1 complete** (milestones M0 to M5, see [Roadmap](#roadmap)): `check`, `tree` and
> `mount`, in the foreground or in the background, with a block cache and read-ahead
> (~120 MiB/s on a gigabit LAN, seeks answered in ~150 ms).

## Contents

- [How it works](#how-it-works)
- [Requirements](#requirements)
- [Installation](#installation)
- [Usage](#usage)
- [Command-line reference](#command-line-reference)
- [Project organization](#project-organization)
- [Development](#development)
- [Roadmap](#roadmap)
- [License](#license)

## How it works

### The big picture

```mermaid
flowchart LR
    app["mpv / cp / ls"] -- "open, read, readdir" --> kernel["Linux kernel (FUSE)<br/>or Windows (WinFsp)"]
    kernel --> cb

    subgraph jellyfs["jellyfs process"]
        cb["filesystem callback"] --> hit{"In cache?"}
        hit -- yes --> reply["Reply to the kernel"]
        hit -- no --> task["tokio task"]
        task --> store["Store in cache"] --> reply
    end

    subgraph server["Jellyfin 10.9 or later"]
        api["REST API"]
    end

    task -- "folders: GET /Items?parentId=… (JSON)" --> api
    task -- "file data: GET /Videos or /Audio/{id}/stream (Range)" --> api
    reply --> kernel
```

Two ideas carry the whole design:

1. **The directory tree comes from the Jellyfin REST API.** The mount root holds one folder per
   library. Below that, folders and files are built from Jellyfin items (movies, series, seasons,
   episodes, artists, albums, tracks) and named after their metadata, not after the paths on the server's disk (unless
   `--original-names` is given).
2. **Every `read` becomes an HTTP `Range` request on the original file.** jellyfs asks for the
   original file (`static=true`), never a transcode, so the bytes you read are the bytes on the
   server.

### Authentication

jellyfs logs in as a normal Jellyfin user, so the server knows who is watching and shows a
`jellyfs` session for that user.

- `POST /Users/AuthenticateByName` with the username and password returns an access token.
- Every request carries exactly one credential header:
  `Authorization: MediaBrowser Client="jellyfs", Device="<hostname>", DeviceId="<id>", Version="<v>", Token="<token>"`.
  Jellyfin 12 disables the legacy `X-Emby-*` headers and the `api_key` parameter by default, and
  jellyfs never sends them.
- The `DeviceId` is generated once and stored in `~/.local/state/jellyfs/device_id`, so the server
  does not see a new device on every run.
- If the server answers `401` (token expired or revoked), jellyfs logs in again once with the
  password it holds in memory and replays the request. A second `401` becomes `EACCES`.
- On exit, `POST /Sessions/Logout` closes the session so sessions do not pile up on the server.

The password and token are wrapped in `secrecy::SecretString`, and the header value is marked
sensitive. Neither ever appears in logs, not even at `trace` level.

### Concurrency: the mount never freezes on the network

`fuser` delivers FUSE requests on a single thread. A blocking HTTP call there would freeze the
whole mount, including a plain `ls` in another terminal. So:

- the FUSE handler holds only an `Arc` to shared state and a tokio runtime handle;
- each callback that needs the network moves its reply object into a tokio task and returns
  immediately; the task replies to the kernel when the data arrives;
- data already in cache is answered directly in the callback, without spawning a task;
- no lock is held across a network `await`.

### Caches

- **Metadata cache.** Each folder's listing is loaded on the first `ls` or `lookup` and kept for
  `--metadata-ttl` seconds (300 by default). Two concurrent requests for the same folder send
  only one HTTP request. Nothing is preloaded at mount time.
- **Block cache.** Files are split into aligned blocks of `--block-size` (4 MiB by default),
  kept in memory with LRU eviction under a byte budget (`--cache-size`, 512 MiB by default).
  A block being downloaded is shared, so a second reader waits for it instead of downloading it
  again. Without this cache, every kernel `read` (about 128 KiB) would cost a round trip and video
  would stutter.
- **Read-ahead.** On sequential reads, the next `--readahead` blocks are fetched in the
  background. After a seek, read-ahead waits for a second sequential read. This keeps a player
  that probes the end of a file (an MKV index, for example) from triggering megabytes of useless
  downloads. `--max-fetches` caps concurrent downloads, and kernel reads have priority over
  read-ahead.
- **IMDb titles.** With `--media-title-lang`, titles are looked up in a local index built from
  IMDb's title-aliases dump (`jellyfs titles`, see [Naming rules](#naming-rules)). A listing is a
  binary search in memory, so the flag adds no request per item, no rate limit and no timeout.

### Naming rules

| Node | Name |
| --- | --- |
| Library | its Jellyfin name |
| Movie folder | `Name (Year)` |
| Movie file | `Name (Year).ext`, or `Name (Year) - <version>.ext` with several versions |
| Series folder | `Name (Year)` |
| Season folder | `S01` (`S00` for specials), or Jellyfin's season name when it has no number |
| Episode file | `<Series folder> S01E01 - Title.ext`; multi-episode `<Series folder> S01E09-E10 - Title.ext` |
| Artist folder | its Jellyfin name |
| Album folder | `Name (Year)` |
| Disc folder | `Disc 1`, `Disc 2`… when the tracks are tagged with several discs; when they are tagged as one disc but sit in several folders on disk (`Disk 1/`, `CD2/`…), those folders, named as on disk |
| Track file | `01 - Title.ext`, or `Title.ext` without a track number |
| Generic libraries (mixed, home videos) | folders as they are on the server |

`/` in names becomes `∕` (U+2215), and names are truncated to 255 bytes. Duplicate names in a
folder get ` (2)`, ` (3)`… before the extension. On Windows, the characters Windows forbids become
their full-width look-alikes (`Star Wars: Episode IV` → `Star Wars： Episode IV`, likewise
`< > " \ | ? *`), reserved device names get a `_` (`CON` → `CON_`), and names that differ only
by case count as duplicates, since Windows names ignore case. Inodes are stable hashes of the Jellyfin ids,
so a file keeps the same inode across mounts.

With `--original-names` (on `mount` and `tree`), folders and files take the names they have on
the server's disk, from Jellyfin's `Path`: `2.Broke.Girls.2011.S01E01.MULTi.1080p.mkv` rather
than `2 Broke Girls (2011) S01E01 - Pilot.mkv`. The layout stays the same (library, then one folder per movie or
series, then seasons), so:

- each movie still gets its own folder, named after the folder that holds its file; when several
  movies of a library share that folder (loose files), each is named after its file instead;
- libraries keep their Jellyfin names, since a library can span several folders;
- items without a path on disk (virtual seasons, sources without a path) keep the default name.

With `--media-title-lang <LANG>` (on `mount` and `tree`), movies, series and episodes are named
with their title in that language: `Le Trône de fer S01E01 - L'hiver vient.mkv` rather than
`Game of Thrones S01E01 - Winter Is Coming.mkv`. Jellyfin stores exactly one name per item, in
the language its metadata was refreshed in, and its API offers no way to ask for another, so
jellyfs reads each item's IMDb id from `ProviderIds` and looks the title up in a local index
built from IMDb's title-aliases dump. Build that index first:

```sh
jellyfs titles download               # once: ~504 MiB, then kept
jellyfs titles build --lang fr        # repeatable: --lang fr --lang en
```

The dump and the indexes live in jellyfs's state directory, under `imdb/`:
`~/.local/state/jellyfs/imdb/` on Linux (`$XDG_STATE_HOME`), and
`%LOCALAPPDATA%\jellyfs\data\imdb\` on Windows. The index is loaded once at mount and a listing
is then a binary search in memory, so the flag costs no network traffic and no time. French is
about 161 MiB for 5.5 million titles; the 504 MiB dump stays beside it, needed only to rebuild.
`titles list` shows what is there and how big.
It distinguishes languages, not regions: `fr` and `fr-FR` are the same index. `titles build`
refuses a language the dump holds no title for — an empty index would translate nothing and
hide a mistyped code. IMDb's datasets are for personal, non-commercial use. The flag is
incompatible with `--original-names`.

Everything else is left alone. The layout does not change, the libraries keep their Jellyfin
names, and the **ordering is untouched**: it still follows Jellyfin's `SortName`, not the
translated title, so switching language never reorders a folder. Items the index cannot answer —
no `ProviderIds.Imdb`, no title in that language — keep Jellyfin's `Name`, so a half-translated
library is still a working mount.

A mount that finds no index for that language builds one itself when the dump is already
downloaded — a one-time scan of a file on disk, about 17 seconds for French, no network — and
when the dump is missing, or holds no title for that language, it warns once and keeps
Jellyfin's names. Either way the mount works.

Music libraries follow Jellyfin's own tree, which mirrors the disk: artist folders, then their
albums; albums stored directly in the library stay at its root. Tracks are read from
`/Audio/{id}/stream?static=true` (or `/Items/{id}/Download`), so the bytes are the original file's.

Mixed libraries are shown by item type: movies as movie folders, series with the TV naming,
artists and albums as above, plain folders as they are, other videos and tracks as `{Name}.{ext}`.

Skipped: missing (virtual) episodes and remote or `.strm` sources. Virtual *seasons* are kept,
because Jellyfin creates them for real episodes stored outside a season folder. Books, audiobooks,
photos, playlists and collections are not exposed.

### Errors

| Situation | What the program sees |
| --- | --- |
| Unknown name, item deleted on the server | `ENOENT` |
| Any write (`touch`, `rm`, `echo >`, `mv`…) | `EROFS` "Read-only file system" |
| Network error, timeout, `5xx` after retries, server ignoring `Range` | `EIO` |
| Login rejected, access denied | `EACCES` |

Network errors and `5xx` are retried with backoff (200, 400, 800 ms, `--retries` times). Other
`4xx` codes are not retried. Each operation has a deadline (`--read-timeout`), so a slow or dead
server returns an error instead of hanging the program that reads.

## Requirements

- Linux with FUSE 3: the `fuse3` package (`fusermount3` must exist) and access to `/dev/fuse`;
  or Windows 10/11 (x64) with [WinFsp](https://winfsp.dev/rel/) installed.
- A Jellyfin server **10.9 or later** (10.9, 10.10, 10.11 and 12.x; 12.0 came right after 10.11). Older servers are refused with a clear message.
- A Rust stable toolchain to build, unless you use a release `.exe` (see [Windows](#windows)
  for building on or for Windows).
- Optional: for `--allow-other` (other users, such as a media-center account, reading the
  mount), uncomment `user_allow_other` in `/etc/fuse.conf`.

## Installation

On Arch Linux, `packaging/archlinux/PKGBUILD` builds the `jellyfs-git` package
(`/usr/bin/jellyfs`, depends on `fuse3`):

```sh
make archinstall            # the commit checked out here (HEAD), pushed or not
yay -Bi packaging/archlinux # the latest master on GitHub
```

`make archinstall` (and `make package`, which only builds) packages HEAD: uncommitted changes are
left out, with a warning. It works in `target/makepkg/`, so the tracked PKGBUILD stays untouched.

Elsewhere, with `make` (or plain Cargo):

```sh
git clone <repo-url> jellyfs
cd jellyfs
make                                   # cargo build --release
sudo make install                      # /usr/local/bin/jellyfs; PREFIX= and DESTDIR= are honored
make install PREFIX=~/.local           # or for your user only
```

`make help` lists every target (`test`, `e2e`, `lint`, `check`, `package`, `uninstall`…).

### Windows

Install [WinFsp](https://winfsp.dev/rel/) once, then download `jellyfs-windows-x86_64.exe` from
the [GitHub releases](https://github.com/Chr0nos/jellyfs/releases). It is a single static
executable: no Visual C++ runtime to install.

To build it on Windows: install [rustup](https://rustup.rs), Visual Studio's C++ build tools and
LLVM (`winget install LLVM.LLVM`, needed by `winfsp-sys`'s bindings), then
`cargo build --release`, which gives `target\release\jellyfs.exe`.

### Cross-building the Windows exe from Linux

1. Install [rustup](https://rustup.rs). On Arch, `sudo pacman -S rustup` replaces the `rust`
   package; then:

   ```sh
   rustup default stable
   ```

2. Install [llvm-mingw](https://github.com/mstorsjo/llvm-mingw), the Windows C toolchain. On
   Arch it is in the AUR and lands in `/opt/llvm-mingw/llvm-mingw-ucrt`:

   ```sh
   yay -S llvm-mingw-w64-toolchain-ucrt-bin
   ```

   Installed elsewhere (for example a release tarball unpacked in `~/llvm-mingw`)? Pass its
   folder to every `make windows*` command: `make windows LLVM_MINGW=~/llvm-mingw`.

3. Build:

   ```sh
   make windows        # adds the Rust target if missing, then builds
                       # → target/x86_64-pc-windows-gnullvm/release/jellyfs.exe (static)
   ```

Also available: `make windows-lint` (clippy on the Windows build, warnings as errors) and
`make windows-test` (the unit and integration tests of the Windows build, run under Wine; needs
`wine`). Wine cannot load the WinFsp driver, so the mount itself is only tested on real Windows,
by CI. Releases are built for `x86_64-pc-windows-msvc` on GitHub Actions instead.

## Usage

### Check the connection (available now)

```
$ jellyfs check --server https://jellyfin.example.org --username alice
Password for alice@jellyfin.example.org:
Server:    https://jellyfin.example.org (MyServer 12.4.0)
Login:     ok (user id 4f0c…)
Version:   12.4.0
Libraries: 3
  - Movies [movies] id=…
  - Shows [tv shows] id=…
  - Music [music] id=…
```

`check` exits with a non-zero code and a readable message if the server is unreachable, is not
Jellyfin, is older than 10.9, or rejects the credentials.

The server URL may be `http://` or `https://`, with an optional base path when Jellyfin sits
behind a reverse proxy (`https://example.org/jellyfin`). Without a scheme, `http://` is assumed.
jellyfs warns when the password would travel over plain HTTP to a non-local host.

### Giving the password

There is deliberately **no `--password` flag and no password environment variable**: the first
would show up in `ps` and shell history, the second in `/proc/<pid>/environ`. The password comes
from one of:

```sh
# 1. Interactive prompt (no echo) when stdin is a terminal
jellyfs check --server … --username alice

# 2. Piped from a password manager: the first line of stdin is read silently
pass show jellyfin/alice | jellyfs check --server … --username alice

# 3. A file: its first line is the password; jellyfs warns unless the mode is 0600
install -m600 /dev/null ~/.config/jellyfs.pw && $EDITOR ~/.config/jellyfs.pw
jellyfs check --server … --username alice --password-file ~/.config/jellyfs.pw
```

### Mount

```sh
mkdir -p /mnt/jellyfin
jellyfs mount --server https://jellyfin.example.org --username alice /mnt/jellyfin
# in another terminal:
mpv "/mnt/jellyfin/Movies/Dune (2021)/Dune (2021).mkv"
```

By default `mount` stays in the foreground and logs to the terminal. `Ctrl-C`, `SIGTERM` or
`fusermount3 -u /mnt/jellyfin` from elsewhere unmounts, logs out of Jellyfin and exits.

**On Windows**, mount on a free drive letter, or on a folder that does not exist yet (WinFsp
creates it):

```powershell
jellyfs.exe mount --server https://jellyfin.example.org --username alice J:
# then open J:\Movies in Explorer, or: mpv "J:\Movies\Dune (2021)\Dune (2021).mkv"
```

`Ctrl-C` unmounts. `--detach` and `--allow-other` exist on Linux only; on Windows, run it in its
own terminal or as a scheduled task. State — the device id, and the IMDb title index that
`--media-title-lang` reads — lives in `%LOCALAPPDATA%\jellyfs\data`.

**Background mode** (Linux). With `--detach` (`-d`), `mount` asks for the password, then returns once the
mount is live, printing the background process id. Errors (wrong password, server unreachable,
mount point busy) are still printed in the terminal, with exit code 1. Logs go to
`~/.local/state/jellyfs/jellyfs.log`. Unmount with `fusermount3 -u /mnt/jellyfin`.

```
$ jellyfs mount -d --server https://jellyfin.example.org --username alice /mnt/jellyfin
Password for alice@jellyfin.example.org:
mounted https://jellyfin.example.org/ on /mnt/jellyfin; unmount with `fusermount3 -u /mnt/jellyfin` (pid 4242, log: ~/.local/state/jellyfs/jellyfs.log)
```

**Cache size.** Sizes accept units: `--cache-size 4gb`, `--cache-size 1.5G`, `--block-size 8M`.
Units are binary (`gb` = GiB). A plain number keeps the old unit (MiB for `--cache-size`, KiB
for `--block-size`). The process uses about the cache size plus ~30 MiB.

```sh
jellyfs mount --server … --username alice --cache-size 4gb /mnt/jellyfin
```

### Print the tree without mounting (available now)

`tree` shows exactly the names and sizes the mount will expose, which makes it the tool for
debugging naming. It loads up to 8 folders at a time.

```
$ jellyfs tree --server … --username alice --library Shows --depth 3
/
└── Shows/
    └── The Expanse (2015)/
        ├── S00/
        └── S01/
$ jellyfs tree --server … --username alice --library Movies
/
└── Movies/
    └── Alien (1979)/
        ├── Alien (1979) - Director's Cut.mkv  [24.1 GiB]
        └── Alien (1979) - Theatrical.mkv  [21.9 GiB]

2 folders, 2 files, 46.0 GiB
```

`--depth N` stops N levels below the root. A folder that cannot be listed is shown as
`<error: …>` and makes the exit code non-zero.

### Running as a systemd user service

`~/.config/systemd/user/jellyfs.service`:

```ini
[Unit]
Description=Jellyfin FUSE mount
After=network-online.target

[Service]
Environment=JELLYFS_SERVER=https://jellyfin.example.org
Environment=JELLYFS_USERNAME=alice
# Either a 0600 file…
ExecStart=%h/.local/bin/jellyfs mount --password-file %h/.config/jellyfs.pw %h/media/jellyfin
# …or a systemd credential:
# LoadCredential=jellyfs.pw:%h/.config/jellyfs.pw
# ExecStart=%h/.local/bin/jellyfs mount --password-file ${CREDENTIALS_DIRECTORY}/jellyfs.pw %h/media/jellyfin
ExecStop=/usr/bin/fusermount3 -u %h/media/jellyfin
Restart=on-failure

[Install]
WantedBy=default.target
```

```sh
systemctl --user daemon-reload
systemctl --user enable --now jellyfs
```

### Keep `updatedb` out of the mount

`locate`'s nightly indexer would otherwise walk the whole library through the network. Add the
mount point to `PRUNEPATHS` in `/etc/updatedb.conf`:

```
PRUNEPATHS="/tmp /var/spool /media /mnt/jellyfin"
```

`fuse.jellyfin` can also go in `PRUNEFS`.

## Command-line reference

Shared by every command:

| Argument | Environment variable | Default | Meaning |
| --- | --- | --- | --- |
| `--server <URL>` | `JELLYFS_SERVER` | required | Jellyfin server URL |
| `--username <NAME>` | `JELLYFS_USERNAME` | required | Jellyfin user to log in as |
| `--password-file <PATH>` | `JELLYFS_PASSWORD_FILE` | stdin | First line is the password |
| `--log-level <LEVEL>` | `JELLYFS_LOG` | `RUST_LOG`, else `info` | `error`, `warn`, `info`, `debug`, `trace` |
| `--connect-timeout <S>` | | `10` | Connection timeout, seconds |
| `--read-timeout <S>` | | `30` | Read timeout and overall deadline per operation, seconds |
| `--retries <N>` | | `3` | Retries on network errors and `5xx` |

`mount` only:

| Argument | Default | Meaning |
| --- | --- | --- |
| `<MOUNTPOINT>` | required | Linux: existing empty folder. Windows: free drive letter (`J:`) or a folder that does not exist yet |
| `-d`, `--detach` | off | Linux only. Run in the background once the mount is live (default: foreground) |
| `--allow-other` | off | Linux only. Let other users read the mount (needs `user_allow_other`) |
| `--library <NAME>` | all | Only expose this library, by name or id; repeatable |
| `--original-names` | off | Name folders and files as on the server's disk (see [Naming rules](#naming-rules)) |
| `--media-title-lang <LANG>` | off | Name movies, series and episodes in this language, from the local IMDb index (`fr`, `fr-FR`, `pt-BR`…); incompatible with `--original-names`. Build the index with `jellyfs titles` |
| `--read-endpoint <stream\|download>` | `stream` | `/Videos/{id}/stream?static=true` or `/Items/{id}/Download` |
| `--metadata-ttl <S>` | `300` | How long a folder listing stays cached |
| `--block-size <SIZE>` | `4MiB` | Block cache unit, 4 KiB to 64 MiB (`8M`, `1MiB`; plain number = KiB) |
| `--cache-size <SIZE>` | `512MiB` | Block cache budget in memory (`4gb`, `1.5G`; plain number = MiB) |
| `--readahead <N>` | `2` | Blocks fetched ahead on sequential reads |
| `--max-fetches <N>` | `8` | Concurrent downloads |

`tree` only: `--depth <N>`, `--library <NAME>` (repeatable), `--original-names`,
`--media-title-lang`.

`titles` is a separate subcommand, for the local index `--media-title-lang` reads. It talks to no
Jellyfin server, so it takes no `--server`, no username and no password:

| Subcommand | What it does |
| --- | --- |
| `titles download` | Fetch `title.akas.tsv.gz` (~504 MiB) into the state directory's `imdb/` folder — `~/.local/state/jellyfs/imdb/` on Linux, `%LOCALAPPDATA%\jellyfs\data\imdb\` on Windows. Skipped when it is already there |
| `titles build --lang <LANG>` | Scan the dump and write one index per language; `--lang` is repeatable. Prints each index's path. A language the dump holds no title for is an error, and nothing is written |
| `titles list` | Show the dump and every built index — language, file, size, title count |
| `titles clean` | Remove the built indexes, keeping the dump so a rebuild stays offline. `--dump` also removes the download |

`--log-level` applies to jellyfs only, with dependencies kept at `warn`. `RUST_LOG` is used as-is
when `--log-level` is absent. At `debug`, each HTTP request is logged (method, path, status,
duration); at `trace`, each filesystem operation.

## Project organization

```
jellyfs/
├── Cargo.toml
├── build.rs                # Windows: delay-load WinFsp's DLL
├── .cargo/config.toml      # Windows: static C runtime
├── .github/workflows/      # CI (Linux, Windows with a WinFsp mount) and release (.exe)
├── LICENSE                 # MIT
├── Makefile                # build, test, lint, install, package shortcuts (`make help`)
├── README.md
├── src/
│   ├── main.rs             # binary: logging setup, password, runtime, command dispatch
│   ├── lib.rs              # library root: everything below is testable without the binary
│   ├── cli.rs              # clap arguments, env vars, server URL parsing
│   ├── password.rs         # password from --password-file or stdin (SecretString)
│   ├── state.rs            # state directory, stable device id, hostname
│   ├── daemon.rs           # --detach (Unix): fork, setsid, report the mount result to the parent
│   ├── jellyfin/
│   │   ├── mod.rs
│   │   ├── client.rs       # auth, retries, re-login on 401, paginated /Items, size probe
│   │   └── model.rs        # serde structs: trimmed BaseItemDto, MediaSourceInfo, SystemInfo
│   ├── tree.rs             # Jellyfin items → named nodes, sanitizing, collisions, inodes
│   ├── titles.rs           # --media-title-lang: the trait every title source implements
│   ├── imdb.rs             # local titles: IMDb dump download, index build, binary-search lookup
│   ├── meta_cache.rs       # inode → node table, folder listings with TTL, one load per folder
│   ├── block_cache.rs      # data blocks, LRU under a byte budget, shared downloads, read-ahead
│   └── fs/
│       ├── mod.rs          # Core: lookups, path resolution, handles, reads with read-ahead
│       ├── linux.rs        # JellyFsLinux: impl fuser::Filesystem, cached answers or tokio tasks
│       └── windows.rs      # JellyFsWindows: WinFsp FileSystemContext, mount and DLL loading
├── examples/
│   └── api_dump.rs         # dev tool: log in and print the raw JSON of one GET
├── packaging/
│   └── archlinux/PKGBUILD  # jellyfs-git package
└── tests/
    ├── fixtures/           # JSON trimmed from real Jellyfin 12.4 responses
    ├── integration.rs      # fake Jellyfin server (wiremock): auth, pagination, retries, probe
    ├── common/             # the fake Jellyfin server of the end-to-end tests
    ├── e2e.rs              # `--features e2e`: real FUSE mounts against the fake server
    ├── e2e_windows.rs      # `--features e2e` on Windows: a real WinFsp mount
    └── real_server.rs      # ignored by default: library queries against a real server
```

How the pieces depend on each other:

```
main.rs ──► cli, password, state ──► jellyfin::client ──► jellyfin::model
   │
   └──► fs::linux / fs::windows ──► fs::Core ──► meta_cache ──► tree ──► jellyfin::client
                                              └─► block_cache ─────────► jellyfin::client
```

- **`lib.rs` vs `main.rs`.** The library holds all logic and uses `thiserror` error types
  (`ApiError` maps itself to an errno for FUSE). The binary is thin glue using `anyhow` for
  readable error chains. This split lets `tests/integration.rs` drive the real client against a
  fake server.
- **`jellyfin/`** is the only module that speaks HTTP. The rest of the code sees typed results
  and `ApiError`.

## Development

Each milestone must pass these three checks before the next one starts (`make check` runs them):

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Tests come in three levels:

- **Unit tests** (in each module, no network): CLI parsing, password reading, URL normalization,
  header format, secrets absent from `Debug` output; later naming, inodes, block math and
  read-ahead detection.
- **Integration tests** (`tests/integration.rs`, wiremock fake server): login, wrong password,
  old server refused, non-Jellyfin URL, unreachable server, pagination, retries on `503`, no
  retry on `404`, re-login on `401`, size probe; later `Range` reads on a generated 50 MiB file.
- **Real-server tests** (`tests/real_server.rs`, ignored by default): check that the movie and
  series library queries return the same items as an unfiltered recursive listing:

  ```sh
  JELLYFS_TEST_SERVER=https://jellyfin.example.org JELLYFS_TEST_USERNAME=alice \
  JELLYFS_TEST_PASSWORD_FILE=~/.config/jellyfs.pw \
  cargo test --test real_server -- --ignored --nocapture
  ```
- **End-to-end tests** (`cargo test --features e2e --test e2e`, need `/dev/fuse` and
  `fusermount3`): the real binary mounted in a temporary folder against the fake server,
  checking `ls -R`, the SHA-256 of a file read with `cat`, a seek with `dd`, `touch`/`rm`/`echo >`/
  `mkdir` failing with "Read-only file system", and, with the server stopped, a read failing
  within `--read-timeout` + 5 s followed by a clean unmount. On Windows,
  `cargo test --features e2e --test e2e_windows` (needs WinFsp) mounts the real binary on a new
  folder and checks the listing (with a `:` turned into `：`), the SHA-256 of the file, a seek,
  a case-insensitive open and refused writes.

**CI and releases.** GitHub Actions runs the checks on Linux, and on Windows the tests plus the
WinFsp end-to-end test (`.github/workflows/ci.yml`). Pushing a tag such as `v0.2.0` builds the
static `jellyfs-windows-x86_64.exe` and attaches it, with a `SHA256SUMS` file, to a GitHub
release of that name (`.github/workflows/release.yml`).

To see what jellyfs sends, run with `--log-level debug`. Secrets are never printed, so the output
is safe to share.

## Roadmap

| Milestone | Content | Status |
| --- | --- | --- |
| M0 Foundation | CLI, password input, logging, `jellyfs check` | done |
| M1 Client and model | pagination, item queries, tree building and naming, `jellyfs tree` | done |
| M2 Mounted tree | `lookup`, `getattr`, `readdir`, `open`, `statfs`, metadata cache; `ls -R` works | done |
| M3 Direct reads | `read` with one `Range` request per call; choose the default read route | done |
| M4 Block cache | aligned blocks, LRU, in-flight dedup, read-ahead, fetch semaphore | done |
| M5 Polish | background mode (`--detach`), sizes with units, end-to-end tests, systemd example | done |
| Music | music libraries: artists, albums, disc folders, tracks read from `/Audio/{id}/stream` | done |
| Titles in another language | `--media-title-lang`, from a local IMDb index behind the `TitleSource` trait | done |
| Windows | WinFsp frontend, Windows-safe names, static `.exe` built and released by GitHub Actions | in progress |

Out of scope: writing, transcoding, books, audiobooks, photos, playlists, collections, external
subtitles, playback progress reporting, macOS (for now), and a persistent disk cache.

## License

MIT, see [LICENSE](LICENSE).
