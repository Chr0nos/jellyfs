//! Jellyfin items → named nodes and stable inodes.
//!
//! The naming part is pure (no network) and unit-tested; [`load_children`]
//! fetches a folder's items and turns them into ordered [`Entry`]s.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::SystemTime;

use tracing::warn;
use xxhash_rust::xxh3::{xxh3_64, xxh3_64_with_seed};

use crate::jellyfin::model::{
    BaseItem, CollectionType, ItemKind, LocationType, MediaKind, MediaProtocol, MediaSource,
    MediaType,
};
use crate::jellyfin::{ApiError, JellyfinClient};
use crate::titles::TitleSource;

pub const ROOT_INO: u64 = 1;
/// Maximum length of a file name, in bytes.
pub const NAME_MAX: usize = 255;

// ---------------------------------------------------------------------------
// Node model

/// How folders and files are named.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Naming {
    /// Built from Jellyfin's metadata: `Title (Year)`, `S01`, `S01E02 - Title`.
    #[default]
    Jellyfin,
    /// The names of the folders and files on the server's disk (from `Path`),
    /// falling back to [`Naming::Jellyfin`] for items without a path.
    Original,
}

/// Which file names the mount's operating system accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NameRules {
    /// Anything but `/` and NUL; names are case-sensitive.
    #[default]
    Unix,
    /// Also none of `< > : " \ | ? *` (replaced by their full-width
    /// look-alikes), no reserved device names (`CON`, `NUL`, `COM1`…), and
    /// names that differ only by case collide.
    Windows,
}

impl NameRules {
    /// The rules of the platform jellyfs was built for.
    pub fn native() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else {
            Self::Unix
        }
    }

    /// The key under which two names of one folder collide.
    pub fn fold(self, name: &str) -> String {
        match self {
            Self::Unix => name.to_string(),
            Self::Windows => name.to_lowercase(),
        }
    }
}

/// What a listing shows: the libraries kept at the root, the naming, and the
/// file name rules.
#[derive(Debug, Clone, Default)]
pub struct ListingOptions {
    /// Library names or ids to keep at the root; empty keeps them all.
    pub libraries: Vec<String>,
    pub naming: Naming,
    pub names: NameRules,
    /// Language `--media-title-lang` asks for. `None` keeps Jellyfin's names.
    pub title_lang: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibraryKind {
    Movies,
    TvShows,
    /// Artists, albums and tracks, browsed by parent like the disk layout.
    Music,
    /// `mixed` (null `CollectionType`), `homevideos`, `folders`: browsed by parent.
    Generic,
}

impl LibraryKind {
    /// `None` for library types out of scope (books, photos, playlists, …).
    pub fn from_collection_type(ct: Option<CollectionType>) -> Option<Self> {
        match ct {
            Some(CollectionType::Movies) => Some(Self::Movies),
            Some(CollectionType::TvShows) => Some(Self::TvShows),
            Some(CollectionType::Music) => Some(Self::Music),
            None
            | Some(
                CollectionType::HomeVideos | CollectionType::Folders | CollectionType::Unknown,
            ) => Some(Self::Generic),
            Some(CollectionType::Other) => None,
        }
    }
}

/// How a folder's children are obtained.
#[derive(Debug, Clone)]
pub enum DirKind {
    /// One folder per library.
    Root,
    Library {
        id: String,
        kind: LibraryKind,
    },
    /// A movie: its files come from the item's media sources. When the
    /// listing did not include them (`sources_loaded: false`, movie
    /// libraries), they are fetched the first time the folder is listed.
    Movie {
        item: Arc<BaseItem>,
        sources_loaded: bool,
    },
    Show {
        id: String,
        /// The show's folder name, which its episode files start with.
        name: String,
    },
    Season {
        id: String,
        index: Option<i32>,
        /// The show's folder name, which episode files start with.
        show: Option<String>,
    },
    /// Generic folder, children by `parentId`.
    Folder {
        id: String,
    },
    /// A music artist: its albums (and any loose tracks), by `parentId`.
    Artist {
        id: String,
    },
    /// A music album: its tracks, in `Disc N` folders when it has several discs.
    Album {
        id: String,
    },
    /// One disc of a multi-disc album.
    Disc {
        album_id: String,
        disc: i32,
    },
    /// One folder on disk of an album tagged as a single disc whose tracks
    /// sit in several folders (`Disk 1/`, `Disk 2/`…). `dir` is the server path.
    AlbumDir {
        album_id: String,
        dir: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileInfo {
    pub item_id: String,
    pub media_source_id: String,
    pub size: u64,
    pub media: MediaKind,
}

#[derive(Debug, Clone)]
pub enum EntryKind {
    Dir(DirKind),
    File(FileInfo),
}

/// One child of a folder, with its final (sanitized, unique) name.
#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    /// Inode key: the item id for a folder, `item_id:media_source_id` for a file.
    pub key: String,
    pub kind: EntryKind,
    pub mtime: Option<SystemTime>,
}

impl Entry {
    pub fn is_dir(&self) -> bool {
        matches!(self.kind, EntryKind::Dir(_))
    }

    pub fn size(&self) -> u64 {
        match &self.kind {
            EntryKind::File(f) => f.size,
            EntryKind::Dir(_) => 0,
        }
    }
}

/// A child before naming is finalized: the name is split in stem and
/// extension so collisions and truncation can keep the extension.
#[derive(Debug, Clone)]
struct Candidate {
    stem: String,
    ext: Option<String>,
    sort_name: String,
    id: String,
    key: String,
    kind: CandidateKind,
    mtime: Option<SystemTime>,
}

#[derive(Debug, Clone)]
enum CandidateKind {
    Dir(DirKind),
    /// `size: None` must be probed (or dropped) before finalizing.
    File {
        item_id: String,
        media_source_id: String,
        size: Option<u64>,
        media: MediaKind,
    },
}

// ---------------------------------------------------------------------------
// Sanitizing

/// Replace `/` with `∕` (U+2215), drop NUL and control characters, trim
/// spaces and dots at both ends. Never returns `""`, `.` or `..`.
pub fn sanitize(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| if c == '/' { '\u{2215}' } else { c })
        .collect();
    let trimmed = cleaned.trim_matches(|c: char| c == '.' || c.is_whitespace());
    if trimmed.is_empty() {
        "_".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Device names Windows reserves, whatever the case and extension.
const WINDOWS_RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "COM¹", "COM²", "COM³", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8",
    "LPT9", "LPT¹", "LPT²", "LPT³",
];

/// [`sanitize`], then under [`NameRules::Windows`] replace the characters
/// Windows forbids with their full-width look-alikes and append `_` to a
/// reserved device name (`CON` → `CON_`, `nul.txt` → `nul_.txt`).
pub fn sanitize_for(s: &str, rules: NameRules) -> String {
    let clean = sanitize(s);
    if rules == NameRules::Unix {
        return clean;
    }
    let mut out: String = clean
        .chars()
        .map(|c| match c {
            '<' => '\u{FF1C}',
            '>' => '\u{FF1E}',
            ':' => '\u{FF1A}',
            '"' => '\u{FF02}',
            '\\' => '\u{FF3C}',
            '|' => '\u{FF5C}',
            '?' => '\u{FF1F}',
            '*' => '\u{FF0A}',
            c => c,
        })
        .collect();
    let first = out.split('.').next().unwrap_or_default();
    let device = first.trim_end_matches(' ');
    if WINDOWS_RESERVED
        .iter()
        .any(|r| r.eq_ignore_ascii_case(device))
    {
        out.insert(device.len(), '_');
    }
    out
}

/// A usable extension: 1 to 10 ASCII alphanumeric characters.
fn valid_ext(e: &str) -> Option<String> {
    let e = e.trim();
    (!e.is_empty() && e.len() <= 10 && e.bytes().all(|b| b.is_ascii_alphanumeric()))
        .then(|| e.to_string())
}

/// Extension of `MediaSource.Path`, else the first element of `Container`.
pub fn source_ext(ms: &MediaSource) -> Option<String> {
    let from_path = ms.path.as_deref().and_then(|p| {
        let file = p.rsplit(['/', '\\']).next()?;
        let (stem, ext) = file.rsplit_once('.')?;
        if stem.is_empty() {
            None
        } else {
            valid_ext(ext)
        }
    });
    from_path.or_else(|| {
        ms.container
            .as_deref()
            .and_then(|c| c.split(',').next())
            .and_then(valid_ext)
    })
}

/// Truncate to at most `max` bytes without splitting a character.
fn truncate_bytes(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// `stem[ (n)][.ext]`, truncated to [`NAME_MAX`] bytes by shortening the stem.
pub fn build_name(stem: &str, ext: Option<&str>, n: usize) -> String {
    let suffix = if n > 1 {
        format!(" ({n})")
    } else {
        String::new()
    };
    let ext_part = ext.map(|e| format!(".{e}")).unwrap_or_default();
    let budget = NAME_MAX.saturating_sub(suffix.len() + ext_part.len());
    let mut stem = truncate_bytes(stem, budget)
        .trim_end_matches(|c: char| c == '.' || c.is_whitespace())
        .to_string();
    if stem.is_empty() {
        stem.push('_');
    }
    format!("{stem}{suffix}{ext_part}")
}

/// Sort candidates by (`SortName`, `Id`), then give each a unique name,
/// appending ` (2)`, ` (3)`… before the extension on collisions.
fn finalize(mut cands: Vec<Candidate>, rules: NameRules) -> Vec<Entry> {
    cands.sort_by(|a, b| {
        (a.sort_name.as_str(), a.id.as_str(), a.key.as_str()).cmp(&(
            b.sort_name.as_str(),
            b.id.as_str(),
            b.key.as_str(),
        ))
    });
    let mut used: HashSet<String> = HashSet::with_capacity(cands.len());
    let mut out = Vec::with_capacity(cands.len());
    for c in cands {
        let stem = sanitize_for(&c.stem, rules);
        let mut n = 1;
        let mut name = build_name(&stem, c.ext.as_deref(), n);
        while used.contains(&rules.fold(&name)) {
            n += 1;
            name = build_name(&stem, c.ext.as_deref(), n);
        }
        used.insert(rules.fold(&name));
        let kind = match c.kind {
            CandidateKind::Dir(DirKind::Show { id, .. }) => EntryKind::Dir(DirKind::Show {
                id,
                name: name.clone(),
            }),
            CandidateKind::Dir(d) => EntryKind::Dir(d),
            CandidateKind::File {
                item_id,
                media_source_id,
                size,
                media,
            } => EntryKind::File(FileInfo {
                item_id,
                media_source_id,
                size: size.unwrap_or(0),
                media,
            }),
        };
        out.push(Entry {
            name,
            key: c.key,
            kind,
            mtime: c.mtime,
        });
    }
    out
}

// ---------------------------------------------------------------------------
// Items → candidates

fn parse_date(s: Option<&str>) -> Option<SystemTime> {
    humantime::parse_rfc3339_weak(s?).ok()
}

fn sort_name(item: &BaseItem) -> String {
    item.sort_name
        .clone()
        .unwrap_or_else(|| item.name.to_lowercase())
}

fn is_virtual(item: &BaseItem) -> bool {
    item.location_type == Some(LocationType::Virtual)
}

/// `{Name} ({ProductionYear})`, or `{Name}`.
pub fn titled_name(item: &BaseItem) -> String {
    match item.production_year {
        Some(y) => format!("{} ({y})", item.name),
        None => item.name.clone(),
    }
}

/// Last component of a server path (`/` or `\\` separated), if not empty.
fn basename(path: &str) -> Option<&str> {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .filter(|b| !b.is_empty())
}

/// Folder that holds a server path: `/a/b/c.mkv` → `/a/b`.
fn parent_dir(path: &str) -> Option<&str> {
    path.trim_end_matches(['/', '\\'])
        .rsplit_once(['/', '\\'])
        .map(|(dir, _)| dir)
        .filter(|d| !d.is_empty())
}

/// Split a file name into stem and a usable extension.
fn split_ext(file: &str) -> (String, Option<String>) {
    match file.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => match valid_ext(ext) {
            Some(ext) => (stem.to_string(), Some(ext)),
            None => (file.to_string(), None),
        },
        _ => (file.to_string(), None),
    }
}

/// Name of the item's own folder or file on disk, for items that exist there.
fn original_name(item: &BaseItem) -> Option<String> {
    if is_virtual(item) {
        return None;
    }
    basename(item.path.as_deref()?).map(str::to_string)
}

/// Folder name of a movie under [`Naming::Original`]: the folder holding its
/// file, unless other movies of the listing share that folder (loose files),
/// then the file name without its extension.
fn original_movie_name(item: &BaseItem, shared_dirs: &HashSet<String>) -> Option<String> {
    let path = item.path.as_deref()?;
    match parent_dir(path) {
        Some(dir) if !shared_dirs.contains(dir) => basename(dir).map(str::to_string),
        _ => basename(path).map(|f| split_ext(f).0),
    }
}

/// Parent folders holding the files of more than one movie in `items`.
fn shared_movie_dirs(items: &[BaseItem]) -> HashSet<String> {
    let mut seen = HashSet::new();
    let mut shared = HashSet::new();
    for item in items {
        if item.item_type != Some(ItemKind::Movie) {
            continue;
        }
        if let Some(dir) = item.path.as_deref().and_then(parent_dir)
            && !seen.insert(dir.to_string())
        {
            shared.insert(dir.to_string());
        }
    }
    shared
}

/// `S{IndexNumber:02}` (`S00` for specials), else Jellyfin's `{Name}`.
pub fn season_name(item: &BaseItem) -> String {
    match item.index_number {
        Some(i) if i >= 0 => format!("S{i:02}"),
        _ => item.name.clone(),
    }
}

/// `{show} S01E02 - Name`, `{show} S01E09-E10 - Name`, or `{show} - Name`
/// when numbers are missing. `show` is the show's folder name (else the
/// episode's `SeriesName`, else nothing); `season_index` is used when the
/// episode has no `ParentIndexNumber`.
pub fn episode_stem(item: &BaseItem, season_index: Option<i32>, show: Option<&str>) -> String {
    let show = show
        .or(item.series_name.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let season = item.parent_index_number.or(season_index);
    let numbered = match (season, item.index_number) {
        (Some(s), Some(e)) if s >= 0 && e >= 0 => {
            let mut code = format!("S{s:02}E{e:02}");
            if let Some(end) = item.index_number_end.filter(|&end| end > e) {
                code.push_str(&format!("-E{end:02}"));
            }
            Some(code)
        }
        _ => None,
    };
    match (show, numbered) {
        (Some(show), Some(code)) => format!("{show} {code} - {}", item.name),
        (None, Some(code)) => format!("{code} - {}", item.name),
        (Some(show), None) => format!("{show} - {}", item.name),
        (None, None) => item.name.clone(),
    }
}

/// `01 - Title`, or `Title` without a track number.
pub fn track_stem(item: &BaseItem) -> String {
    match item.index_number {
        Some(i) if i >= 0 => format!("{i:02} - {}", item.name),
        _ => item.name.clone(),
    }
}

/// Usable sources of an item: protocol `File`, with an id.
fn usable_sources(item: &BaseItem) -> Vec<&MediaSource> {
    item.media_sources
        .iter()
        .filter(|ms| ms.protocol == Some(MediaProtocol::File) && ms.id.is_some())
        .collect()
}

/// One file candidate per usable source. With one source the stem is `base`;
/// with several, `base - {MediaSource.Name}` (fallback `base - v{n}`).
/// Under [`Naming::Original`], a source with a path is named after its file.
fn file_candidates(item: &BaseItem, base: &str, naming: Naming) -> Vec<Candidate> {
    let sources = usable_sources(item);
    let several = sources.len() > 1;
    let mtime = parse_date(item.date_created.as_deref());
    sources
        .into_iter()
        .enumerate()
        .filter_map(|(i, ms)| {
            let ms_id = ms.id.clone()?;
            let original = (naming == Naming::Original)
                .then(|| ms.path.as_deref().and_then(basename))
                .flatten()
                .map(split_ext);
            let (stem, ext) = match original {
                Some(name) => name,
                None => (generated_stem(several, ms, base, i), source_ext(ms)),
            };
            Some(Candidate {
                stem,
                ext,
                sort_name: sort_name(item),
                id: item.id.clone(),
                key: format!("{}:{ms_id}", item.id),
                kind: CandidateKind::File {
                    item_id: item.id.clone(),
                    media_source_id: ms_id,
                    size: ms.size,
                    media: MediaKind::of(item),
                },
                mtime,
            })
        })
        .collect()
}

/// Stem of a source's file under [`Naming::Jellyfin`].
fn generated_stem(several: bool, ms: &MediaSource, base: &str, i: usize) -> String {
    if !several {
        return base.to_string();
    }
    match ms.name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
        Some(n) => format!("{base} - {n}"),
        None => format!("{base} - v{}", i + 1),
    }
}

fn dir_candidate(item: &BaseItem, stem: String, kind: DirKind) -> Candidate {
    Candidate {
        stem,
        ext: None,
        sort_name: sort_name(item),
        id: item.id.clone(),
        key: item.id.clone(),
        kind: CandidateKind::Dir(kind),
        mtime: parse_date(item.date_created.as_deref()),
    }
}

/// What the listing an item comes from knows.
#[derive(Debug, Clone, Copy)]
struct ListingCtx<'a> {
    /// Index of the season being listed (for episodes without one).
    season_index: Option<i32>,
    /// Folder name of the show being listed (its seasons or episodes).
    show: Option<&'a str>,
    /// Whether the items were fetched with their media sources.
    sources_loaded: bool,
    naming: Naming,
    /// Folders shared by several movies of the listing ([`Naming::Original`]).
    shared_dirs: &'a HashSet<String>,
}

impl ListingCtx<'_> {
    fn original(&self) -> bool {
        self.naming == Naming::Original
    }

    /// The item's name on disk under [`Naming::Original`], else `generated`.
    fn dir_name(&self, item: &BaseItem, generated: String) -> String {
        self.original()
            .then(|| original_name(item))
            .flatten()
            .unwrap_or(generated)
    }
}

/// Candidates for one item listed in a folder. Missing (virtual) items that
/// would be files are skipped; virtual *seasons* are kept, since Jellyfin
/// creates them for real episodes that sit outside a season folder.
fn item_candidates(item: &BaseItem, ctx: ListingCtx) -> Vec<Candidate> {
    let season_index = ctx.season_index;
    let naming = ctx.naming;
    match item.item_type.unwrap_or(ItemKind::Other) {
        ItemKind::Movie => {
            if is_virtual(item) || (ctx.sources_loaded && usable_sources(item).is_empty()) {
                return Vec::new();
            }
            let name = ctx
                .original()
                .then(|| original_movie_name(item, ctx.shared_dirs))
                .flatten()
                .unwrap_or_else(|| titled_name(item));
            vec![dir_candidate(
                item,
                name,
                DirKind::Movie {
                    item: Arc::new(item.clone()),
                    sources_loaded: ctx.sources_loaded,
                },
            )]
        }
        ItemKind::Show => vec![dir_candidate(
            item,
            ctx.dir_name(item, titled_name(item)),
            DirKind::Show {
                id: item.id.clone(),
                // Set to the final folder name by `finalize`.
                name: String::new(),
            },
        )],
        ItemKind::Season => vec![dir_candidate(
            item,
            ctx.dir_name(item, season_name(item)),
            DirKind::Season {
                id: item.id.clone(),
                index: item.index_number,
                show: ctx.show.map(str::to_string),
            },
        )],
        ItemKind::Episode if !is_virtual(item) => {
            file_candidates(item, &episode_stem(item, season_index, ctx.show), naming)
        }
        ItemKind::Folder | ItemKind::CollectionFolder => vec![dir_candidate(
            item,
            ctx.dir_name(item, item.name.clone()),
            DirKind::Folder {
                id: item.id.clone(),
            },
        )],
        ItemKind::MusicArtist => vec![dir_candidate(
            item,
            ctx.dir_name(item, item.name.clone()),
            DirKind::Artist {
                id: item.id.clone(),
            },
        )],
        ItemKind::MusicAlbum => vec![dir_candidate(
            item,
            ctx.dir_name(item, titled_name(item)),
            DirKind::Album {
                id: item.id.clone(),
            },
        )],
        ItemKind::Audio if !is_virtual(item) => file_candidates(item, &track_stem(item), naming),
        // Books, photos, playlists, box sets: out of scope.
        k if k.is_out_of_scope() => Vec::new(),
        // Any other folder kind (AggregateFolder, kinds added by newer servers…)
        // is browsed as-is rather than hidden with its contents.
        _ if item.is_folder => vec![dir_candidate(
            item,
            ctx.dir_name(item, item.name.clone()),
            DirKind::Folder {
                id: item.id.clone(),
            },
        )],
        _ if !is_virtual(item) && item.media_type == Some(MediaType::Video) => {
            file_candidates(item, &item.name, naming)
        }
        _ => Vec::new(),
    }
}

/// Entries of a movie folder (files from its media sources). Pure: a source
/// without `Size` gets size 0 here; [`load_children`] probes it instead.
pub fn movie_entries(item: &BaseItem, naming: Naming) -> Vec<Entry> {
    finalize(
        file_candidates(item, &titled_name(item), naming),
        NameRules::Unix,
    )
}

/// Root entries: one folder per supported library, optionally filtered by
/// name (case-insensitive) or id (`opts.libraries`).
pub fn library_entries(views: &[BaseItem], opts: &ListingOptions) -> Vec<Entry> {
    let filter = &opts.libraries;
    let cands = views
        .iter()
        .filter(|v| {
            filter.is_empty()
                || filter
                    .iter()
                    .any(|f| f == &v.id || f.to_lowercase() == v.name.to_lowercase())
        })
        .filter_map(|v| {
            let kind = LibraryKind::from_collection_type(v.collection_type)?;
            Some(Candidate {
                stem: v.name.clone(),
                ext: None,
                sort_name: v.name.to_lowercase(),
                id: v.id.clone(),
                key: v.id.clone(),
                kind: CandidateKind::Dir(DirKind::Library {
                    id: v.id.clone(),
                    kind,
                }),
                mtime: parse_date(v.date_created.as_deref()),
            })
        })
        .collect();
    finalize(cands, opts.names)
}

/// Entries for items listed under a folder (pure; sizes must be known).
pub fn entries_from_items(
    items: &[BaseItem],
    season_index: Option<i32>,
    naming: Naming,
) -> Vec<Entry> {
    finalize(
        candidates(items, season_index, None, true, naming),
        NameRules::Unix,
    )
}

/// Candidates for all items of one listing.
fn candidates(
    items: &[BaseItem],
    season_index: Option<i32>,
    show: Option<&str>,
    sources_loaded: bool,
    naming: Naming,
) -> Vec<Candidate> {
    let shared_dirs = match naming {
        Naming::Original => shared_movie_dirs(items),
        Naming::Jellyfin => HashSet::new(),
    };
    let ctx = ListingCtx {
        season_index,
        show,
        sources_loaded,
        naming,
        shared_dirs: &shared_dirs,
    };
    items.iter().flat_map(|i| item_candidates(i, ctx)).collect()
}

/// Disc numbers of an album's tracks, when there is more than one.
fn album_discs(tracks: &[BaseItem]) -> Option<BTreeSet<i32>> {
    let discs: BTreeSet<i32> = tracks
        .iter()
        .filter_map(|t| t.parent_index_number)
        .collect();
    (discs.len() > 1).then_some(discs)
}

/// Folder on disk holding a track's file.
fn track_dir(t: &BaseItem) -> Option<&str> {
    t.media_sources
        .iter()
        .find_map(|ms| ms.path.as_deref())
        .or(t.path.as_deref())
        .and_then(parent_dir)
}

/// The one folder on disk holding all of `tracks`, if there is one.
fn common_dir(tracks: &[&BaseItem]) -> Option<String> {
    let mut dirs = tracks.iter().map(|t| track_dir(t));
    let first = dirs.next()??;
    dirs.all(|d| d == Some(first)).then(|| first.to_string())
}

/// Folders on disk of an album's tracks, when there is more than one.
fn album_dirs(tracks: &[BaseItem]) -> Option<BTreeSet<&str>> {
    let dirs: BTreeSet<&str> = tracks.iter().filter_map(track_dir).collect();
    (dirs.len() > 1).then_some(dirs)
}

/// Candidates of an album tagged as one disc whose tracks sit in several
/// folders on disk: one folder per disk folder, named as on disk.
fn album_dir_candidates(
    album_id: &str,
    tracks: &[BaseItem],
    dirs: &BTreeSet<&str>,
    naming: Naming,
) -> Vec<Candidate> {
    let loose: Vec<BaseItem> = tracks
        .iter()
        .filter(|t| track_dir(t).is_none())
        .cloned()
        .collect();
    let mut out = candidates(&loose, None, None, true, naming);
    for dir in dirs {
        let key = format!("{album_id}:dir:{dir}");
        let stem = basename(dir).unwrap_or(dir).to_string();
        out.push(Candidate {
            sort_name: stem.to_lowercase(),
            stem,
            ext: None,
            id: key.clone(),
            key,
            kind: CandidateKind::Dir(DirKind::AlbumDir {
                album_id: album_id.to_string(),
                dir: dir.to_string(),
            }),
            mtime: tracks
                .iter()
                .filter(|t| track_dir(t) == Some(dir))
                .filter_map(|t| parse_date(t.date_created.as_deref()))
                .min(),
        });
    }
    out
}

/// Candidates of an album folder: its tracks, or with several discs one
/// `Disc N` folder per disc (plus the tracks without a disc number).
/// Under [`Naming::Original`], a disc folder takes the name of the folder
/// holding its tracks on disk when each disc has its own. An album tagged as
/// one disc whose tracks sit in several folders on disk shows those folders.
fn album_candidates(album_id: &str, tracks: &[BaseItem], naming: Naming) -> Vec<Candidate> {
    let Some(discs) = album_discs(tracks) else {
        return match album_dirs(tracks) {
            Some(dirs) => album_dir_candidates(album_id, tracks, &dirs, naming),
            None => candidates(tracks, None, None, true, naming),
        };
    };
    let loose: Vec<BaseItem> = tracks
        .iter()
        .filter(|t| t.parent_index_number.is_none())
        .cloned()
        .collect();
    let mut out = candidates(&loose, None, None, true, naming);
    let groups: Vec<(i32, Vec<&BaseItem>)> = discs
        .iter()
        .map(|&d| {
            let ts = tracks
                .iter()
                .filter(|t| t.parent_index_number == Some(d))
                .collect();
            (d, ts)
        })
        .collect();
    let dirs: Vec<Option<String>> = match naming {
        Naming::Original => groups.iter().map(|(_, ts)| common_dir(ts)).collect(),
        Naming::Jellyfin => vec![None; groups.len()],
    };
    // Disc folders on disk only make sense if every disc has its own folder.
    let distinct: HashSet<&String> = dirs.iter().flatten().collect();
    let own_dirs = distinct.len() == groups.len();
    for ((disc, ts), dir) in groups.iter().zip(&dirs) {
        let generated = format!("Disc {disc}");
        let stem = dir
            .as_deref()
            .filter(|_| own_dirs)
            .and_then(basename)
            .map(str::to_string)
            .unwrap_or(generated);
        let key = format!("{album_id}:disc{disc}");
        out.push(Candidate {
            stem,
            ext: None,
            sort_name: format!("disc {disc:06}"),
            id: key.clone(),
            key,
            kind: CandidateKind::Dir(DirKind::Disc {
                album_id: album_id.to_string(),
                disc: *disc,
            }),
            mtime: ts
                .iter()
                .filter_map(|t| parse_date(t.date_created.as_deref()))
                .min(),
        });
    }
    out
}

/// Entries of an album folder (pure; sizes must be known).
pub fn album_entries(album_id: &str, tracks: &[BaseItem], naming: Naming) -> Vec<Entry> {
    finalize(album_candidates(album_id, tracks, naming), NameRules::Unix)
}

// ---------------------------------------------------------------------------
// Loading

/// Fetch and name the children of `dir`. `opts.libraries` applies to the root.
///
/// `source` is where `--media-title-lang` gets its titles; `None` keeps
/// Jellyfin's names.
pub async fn load_children(
    client: &JellyfinClient,
    dir: &DirKind,
    opts: &ListingOptions,
    source: Option<&dyn TitleSource>,
) -> Result<Vec<Entry>, ApiError> {
    let lang = opts.title_lang.as_deref();
    let (items, season_index, show, sources_loaded) = match dir {
        DirKind::Root => {
            let views = client.user_views().await?;
            return Ok(library_entries(&views, opts));
        }
        DirKind::Movie {
            item,
            sources_loaded,
        } => {
            // A movie library lists its movies without media sources, so the
            // folder fetches them here. The fetched item is new, hence its
            // title is resolved again — a lookup in the local index, which is
            // as cheap as the first one.
            let owned;
            let item = if *sources_loaded {
                item.as_ref()
            } else {
                let fetched = client.item_with_sources(&item.id).await?;
                owned = localized(vec![fetched], source, lang).await.remove(0);
                &owned
            };
            let mut cands = file_candidates(item, &titled_name(item), opts.naming);
            probe_missing_sizes(client, &mut cands).await;
            return Ok(finalize(cands, opts.names));
        }
        DirKind::Library {
            id,
            kind: LibraryKind::Movies,
        } => {
            // Movie libraries are listed without media sources (an order of
            // magnitude faster); each movie folder fetches its own.
            let items = client.items(id, Some(ItemKind::Movie), false).await?;
            (items, None, None, false)
        }
        DirKind::Library {
            id,
            kind: LibraryKind::TvShows,
        } => {
            // Shows have no media sources: the light query is enough.
            let items = client.items(id, Some(ItemKind::Show), false).await?;
            (items, None, None, true)
        }
        DirKind::Library {
            id,
            kind: LibraryKind::Generic | LibraryKind::Music,
        }
        | DirKind::Folder { id }
        | DirKind::Artist { id } => {
            let items = client.items(id, None, true).await?;
            (items, None, None, true)
        }
        DirKind::Show { id, name } => {
            let items = client.items(id, None, true).await?;
            (items, None, Some(name.as_str()), true)
        }
        DirKind::Season { id, index, show } => {
            let items = client.items(id, None, true).await?;
            (items, *index, show.as_deref(), true)
        }
        DirKind::Album { id } => {
            // No type filter: it would add `recursive=true`, with which Jellyfin
            // returns no tracks for some albums. An album's children are its tracks.
            let items = localized(client.items(id, None, true).await?, source, lang).await;
            let mut cands = album_candidates(id, &items, opts.naming);
            probe_missing_sizes(client, &mut cands).await;
            return Ok(finalize(cands, opts.names));
        }
        DirKind::Disc { album_id, disc } => {
            let mut items = client.items(album_id, None, true).await?;
            items.retain(|i| i.parent_index_number == Some(*disc));
            (items, None, None, true)
        }
        DirKind::AlbumDir { album_id, dir } => {
            let mut items = client.items(album_id, None, true).await?;
            items.retain(|i| track_dir(i) == Some(dir.as_str()));
            (items, None, None, true)
        }
    };
    let items = localized(items, source, lang).await;
    let mut cands = candidates(&items, season_index, show, sources_loaded, opts.naming);
    probe_missing_sizes(client, &mut cands).await;
    Ok(finalize(cands, opts.names))
}

/// Replace each item's `Name` with its title in `lang`, when `source` has one.
///
/// Everything else is left alone on purpose. `SortName` still comes from
/// Jellyfin, so the listing order does not change with the language; `Path`,
/// used by [`Naming::Original`], is untouched; and an item the source cannot
/// answer keeps its Jellyfin name.
async fn localized(
    items: Vec<BaseItem>,
    source: Option<&dyn TitleSource>,
    lang: Option<&str>,
) -> Vec<BaseItem> {
    let (Some(source), Some(lang)) = (source, lang) else {
        return items;
    };
    let titles = source.titles(&items, lang).await;
    if titles.is_empty() {
        return items;
    }
    items
        .into_iter()
        .map(|mut item| {
            if let Some(title) = titles.get(&item.id) {
                item.name = title.clone();
            }
            item
        })
        .collect()
}

/// For files without `Size`, ask the server with `Range: bytes=0-0`; drop the
/// file (with a warning) if that fails.
async fn probe_missing_sizes(client: &JellyfinClient, cands: &mut Vec<Candidate>) {
    let mut failed: HashSet<String> = HashSet::new();
    for c in cands.iter_mut() {
        if let CandidateKind::File {
            item_id,
            media_source_id,
            size: size @ None,
            media,
        } = &mut c.kind
        {
            match client.probe_size(*media, item_id, media_source_id).await {
                Ok(s) => *size = Some(s),
                Err(e) => {
                    warn!(
                        item_id,
                        media_source_id,
                        error = e.chain(),
                        "no size, skipping file"
                    );
                    failed.insert(c.key.clone());
                }
            }
        }
    }
    cands.retain(|c| !failed.contains(&c.key));
}

// ---------------------------------------------------------------------------
// Inodes

/// Stable inode for a key and salt; never 0 or 1 (reserved).
pub fn hash_key(key: &str, salt: u64) -> u64 {
    let h = if salt == 0 {
        xxh3_64(key.as_bytes())
    } else {
        xxh3_64_with_seed(key.as_bytes(), salt)
    };
    remap_reserved(h)
}

/// Inodes 0 (invalid) and 1 (root) are never handed out for a key.
pub fn remap_reserved(h: u64) -> u64 {
    if h <= ROOT_INO { h + 2 } else { h }
}

/// Inode ↔ key table. Inodes are hashes of the key, so they are the same
/// across mounts; a collision is resolved by rehashing with a salt.
#[derive(Debug)]
pub struct InodeTable {
    by_ino: HashMap<u64, String>,
    by_key: HashMap<String, u64>,
}

impl Default for InodeTable {
    fn default() -> Self {
        Self::new()
    }
}

impl InodeTable {
    pub fn new() -> Self {
        let mut t = Self {
            by_ino: HashMap::new(),
            by_key: HashMap::new(),
        };
        t.by_ino.insert(ROOT_INO, String::new());
        t.by_key.insert(String::new(), ROOT_INO);
        t
    }

    /// Inode for `key`, allocating it on first use.
    pub fn assign(&mut self, key: &str) -> u64 {
        self.assign_with(key, hash_key)
    }

    fn assign_with(&mut self, key: &str, hash: impl Fn(&str, u64) -> u64) -> u64 {
        if let Some(&ino) = self.by_key.get(key) {
            return ino;
        }
        let mut salt = 0;
        loop {
            let ino = hash(key, salt);
            match self.by_ino.get(&ino) {
                None => {
                    self.by_ino.insert(ino, key.to_string());
                    self.by_key.insert(key.to_string(), ino);
                    return ino;
                }
                Some(other) => {
                    warn!(
                        ino,
                        key,
                        other = other.as_str(),
                        salt,
                        "inode collision, rehashing"
                    );
                    salt += 1;
                }
            }
        }
    }

    pub fn key(&self, ino: u64) -> Option<&str> {
        self.by_ino.get(&ino).map(String::as_str)
    }

    pub fn ino(&self, key: &str) -> Option<u64> {
        self.by_key.get(key).copied()
    }

    /// Forget an inode (node vanished on the server). The root is never removed.
    pub fn remove(&mut self, ino: u64) {
        if ino == ROOT_INO {
            return;
        }
        if let Some(key) = self.by_ino.remove(&ino) {
            self.by_key.remove(&key);
        }
    }

    pub fn len(&self) -> usize {
        self.by_ino.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_ino.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, kind: ItemKind, name: &str) -> BaseItem {
        BaseItem {
            id: id.into(),
            name: name.into(),
            sort_name: None,
            item_type: Some(kind),
            is_folder: matches!(
                kind,
                ItemKind::Show | ItemKind::Season | ItemKind::Folder | ItemKind::CollectionFolder
            ),
            collection_type: None,
            production_year: None,
            index_number: None,
            index_number_end: None,
            parent_index_number: None,
            location_type: Some(LocationType::FileSystem),
            date_created: Some("2022-05-05T14:52:57.5546072Z".into()),
            path: None,
            media_type: matches!(kind, ItemKind::Movie | ItemKind::Episode | ItemKind::Video)
                .then_some(MediaType::Video),
            series_name: None,
            media_sources: Vec::new(),
            provider_ids: None,
        }
    }

    fn src(id: &str, name: Option<&str>, path: &str, size: Option<u64>) -> MediaSource {
        MediaSource {
            id: Some(id.into()),
            name: name.map(Into::into),
            path: Some(path.into()),
            container: Some("mkv".into()),
            size,
            protocol: Some(MediaProtocol::File),
        }
    }

    fn names(e: &[Entry]) -> Vec<&str> {
        e.iter().map(|e| e.name.as_str()).collect()
    }

    fn sorted_names(e: Vec<Entry>) -> Vec<String> {
        let mut v: Vec<String> = e.into_iter().map(|e| e.name).collect();
        v.sort();
        v
    }

    // --- naming table ---

    #[test]
    fn library_names_and_filter() {
        let mut movies = item("L1", ItemKind::CollectionFolder, "Movies");
        movies.collection_type = Some(CollectionType::Movies);
        let mut shows = item("L2", ItemKind::CollectionFolder, "Shows");
        shows.collection_type = Some(CollectionType::TvShows);
        let mixed = item("L3", ItemKind::CollectionFolder, "Home/videos");
        let mut books = item("L4", ItemKind::CollectionFolder, "Books");
        books.collection_type = Some(CollectionType::Other);
        let mut music = item("L5", ItemKind::CollectionFolder, "Music");
        music.collection_type = Some(CollectionType::Music);
        let views = [movies, shows, mixed, books, music];
        let e = library_entries(&views, &ListingOptions::default());
        assert_eq!(
            names(&e),
            ["Home\u{2215}videos", "Movies", "Music", "Shows"]
        );
        assert!(matches!(
            e[2].kind,
            EntryKind::Dir(DirKind::Library {
                kind: LibraryKind::Music,
                ..
            })
        ));
        assert!(matches!(
            e[0].kind,
            EntryKind::Dir(DirKind::Library {
                kind: LibraryKind::Generic,
                ..
            })
        ));
        let e = library_entries(
            &views,
            &ListingOptions {
                libraries: vec!["shows".into(), "L1".into()],
                ..Default::default()
            },
        );
        assert_eq!(names(&e), ["Movies", "Shows"]);
    }

    #[test]
    fn movie_folder_and_single_file() {
        let mut m = item("m1", ItemKind::Movie, "Dune");
        m.production_year = Some(2021);
        m.media_sources = vec![src("s1", Some("dune"), "/x/Dune.2021.mkv", Some(100))];
        let e = entries_from_items(&[m.clone()], None, Naming::Jellyfin);
        assert_eq!(names(&e), ["Dune (2021)"]);
        assert_eq!(e[0].key, "m1");
        let files = movie_entries(&m, Naming::Jellyfin);
        assert_eq!(names(&files), ["Dune (2021).mkv"]);
        assert_eq!(files[0].key, "m1:s1");
        assert_eq!(files[0].size(), 100);
    }

    #[test]
    fn movie_without_year() {
        let mut m = item("m1", ItemKind::Movie, "Alien");
        m.media_sources = vec![src("s1", None, "/x/a.mp4", Some(1))];
        assert_eq!(
            names(&entries_from_items(&[m.clone()], None, Naming::Jellyfin)),
            ["Alien"]
        );
        assert_eq!(names(&movie_entries(&m, Naming::Jellyfin)), ["Alien.mp4"]);
    }

    #[test]
    fn movie_several_sources() {
        let mut m = item("m1", ItemKind::Movie, "Alien");
        m.production_year = Some(1979);
        m.media_sources = vec![
            src("s1", Some("Director's Cut"), "/x/a1.mkv", Some(1)),
            src("s2", Some("Theatrical"), "/x/a2.mkv", Some(2)),
            src("s3", None, "/x/a3.avi", Some(3)),
        ];
        let got = sorted_names(movie_entries(&m, Naming::Jellyfin));
        assert_eq!(
            got,
            [
                "Alien (1979) - Director's Cut.mkv",
                "Alien (1979) - Theatrical.mkv",
                "Alien (1979) - v3.avi"
            ]
        );
    }

    #[test]
    fn series_and_seasons() {
        let mut s = item("se", ItemKind::Show, "The Expanse");
        s.production_year = Some(2015);
        let mut s1 = item("s1", ItemKind::Season, "Saison 1");
        s1.index_number = Some(1);
        let mut s0 = item("s0", ItemKind::Season, "Spéciaux");
        s0.index_number = Some(0);
        let unknown = item("sx", ItemKind::Season, "Saison inconnue");
        assert_eq!(
            names(&entries_from_items(&[s], None, Naming::Jellyfin)),
            ["The Expanse (2015)"]
        );
        let e = entries_from_items(&[s1, s0, unknown], None, Naming::Jellyfin);
        let got = sorted_names(e.clone());
        assert_eq!(got, ["S00", "S01", "Saison inconnue"]);
        let season = e.iter().find(|e| e.name == "S01").unwrap();
        assert!(matches!(
            &season.kind,
            EntryKind::Dir(DirKind::Season { index: Some(1), .. })
        ));
    }

    #[test]
    fn episodes() {
        let mut e1 = item("e1", ItemKind::Episode, "Dulcinea");
        e1.parent_index_number = Some(1);
        e1.index_number = Some(1);
        e1.media_sources = vec![src("x1", Some("a"), "/s/e1.mkv", Some(1))];
        let mut e9 = item("e9", ItemKind::Episode, "Critical Mass");
        e9.parent_index_number = Some(1);
        e9.index_number = Some(9);
        e9.index_number_end = Some(10);
        e9.media_sources = vec![src("x9", None, "/s/e9.mkv", Some(1))];
        let mut nonum = item("en", ItemKind::Episode, "Bonus clip");
        nonum.media_sources = vec![src("xn", None, "/s/clip.mp4", Some(1))];
        let mut noparent = item("ep", ItemKind::Episode, "Fallback");
        noparent.index_number = Some(3);
        noparent.media_sources = vec![src("xp", None, "/s/p.mkv", Some(1))];
        let mut multi = item("em", ItemKind::Episode, "Pilot");
        multi.parent_index_number = Some(1);
        multi.index_number = Some(1);
        multi.media_sources = vec![
            src("m1", Some("1080p"), "/s/p1.mkv", Some(1)),
            src("m2", None, "/s/p2.mkv", Some(1)),
        ];
        let got = sorted_names(entries_from_items(
            &[e1, e9, nonum, noparent, multi],
            Some(2),
            Naming::Jellyfin,
        ));
        assert_eq!(
            got,
            [
                "Bonus clip.mp4",
                "S01E01 - Dulcinea.mkv",
                "S01E01 - Pilot - 1080p.mkv",
                "S01E01 - Pilot - v2.mkv",
                "S01E09-E10 - Critical Mass.mkv",
                "S02E03 - Fallback.mkv",
            ]
        );
    }

    #[test]
    fn generic_folder_and_video() {
        let f = item("f", ItemKind::Folder, "Holidays");
        let mut v = item("v", ItemKind::Video, "Beach");
        v.media_sources = vec![src("vs", None, "/h/beach.MP4", Some(1))];
        let audio = {
            let mut a = item("a", ItemKind::Audio, "Song");
            a.media_type = Some(MediaType::Other);
            a.media_sources = vec![src("as", None, "/h/song.mp3", Some(1))];
            a
        };
        let mut boxset = item("b", ItemKind::BoxSet, "Collection");
        boxset.is_folder = true;
        let mut future = item("u", ItemKind::Other, "Future folder kind");
        future.is_folder = true;
        let mut unknown_file = item("w", ItemKind::Other, "Unknown non-video");
        unknown_file.media_type = None;
        let got = sorted_names(entries_from_items(
            &[f, v, audio, boxset, future, unknown_file],
            None,
            Naming::Jellyfin,
        ));
        assert_eq!(
            got,
            ["Beach.MP4", "Future folder kind", "Holidays", "Song.mp3"]
        );
    }

    #[test]
    fn episodes_start_with_the_show_folder_name() {
        // Two shows with the same title and year: the second folder gets " (2)",
        // and that final name is what its seasons and episodes carry.
        let mut a = item("a", ItemKind::Show, "The Expanse");
        a.production_year = Some(2015);
        let b = BaseItem {
            id: "b".into(),
            ..a.clone()
        };
        let shows = entries_from_items(&[a, b], None, Naming::Jellyfin);
        let folders: Vec<_> = shows
            .iter()
            .map(|e| match &e.kind {
                EntryKind::Dir(DirKind::Show { name, .. }) => (e.name.as_str(), name.as_str()),
                k => panic!("{k:?}"),
            })
            .collect();
        assert_eq!(
            folders,
            [
                ("The Expanse (2015)", "The Expanse (2015)"),
                ("The Expanse (2015) (2)", "The Expanse (2015) (2)")
            ]
        );

        let mut ep = item("e", ItemKind::Episode, "Dulcinea");
        ep.index_number = Some(1);
        ep.series_name = Some("The Expanse".into());
        assert_eq!(
            episode_stem(&ep, Some(1), Some("The Expanse (2015)")),
            "The Expanse (2015) S01E01 - Dulcinea"
        );
        // Without a folder name: SeriesName, then nothing.
        assert_eq!(
            episode_stem(&ep, Some(1), None),
            "The Expanse S01E01 - Dulcinea"
        );
        ep.series_name = None;
        assert_eq!(episode_stem(&ep, Some(1), None), "S01E01 - Dulcinea");
        ep.index_number = None;
        assert_eq!(
            episode_stem(&ep, Some(1), Some("X (2015)")),
            "X (2015) - Dulcinea"
        );
    }

    // --- original names ---

    fn with_path(mut i: BaseItem, path: &str) -> BaseItem {
        i.path = Some(path.into());
        i
    }

    #[test]
    fn original_names_for_shows_seasons_and_episodes() {
        let o = Naming::Original;
        let mut show = with_path(
            item("s", ItemKind::Show, "2 Broke Girls"),
            "/v/Series/2BG (2011)",
        );
        show.production_year = Some(2011);
        assert_eq!(names(&entries_from_items(&[show], None, o)), ["2BG (2011)"]);

        let mut s1 = with_path(
            item("s1", ItemKind::Season, "Saison 1"),
            "/v/Series/2BG/Season.1",
        );
        s1.index_number = Some(1);
        // A virtual season has no folder of its own: generated name.
        let mut s2 = with_path(item("s2", ItemKind::Season, "Saison 2"), "/v/Series/2BG");
        s2.index_number = Some(2);
        s2.location_type = Some(LocationType::Virtual);
        let mut s3 = item("s3", ItemKind::Season, "Saison 3");
        s3.index_number = Some(3);
        assert_eq!(
            sorted_names(entries_from_items(&[s1, s2, s3], None, o)),
            ["S02", "S03", "Season.1"]
        );

        let mut ep = item("e", ItemKind::Episode, "Pilote");
        ep.index_number = Some(1);
        ep.media_sources = vec![src(
            "m",
            None,
            "/v/Series/2BG/S01/2BG.S01E01.x265.mkv",
            Some(1),
        )];
        let mut nopath = item("n", ItemKind::Episode, "Second");
        nopath.index_number = Some(2);
        let mut ms = src("m2", None, "", Some(1));
        ms.path = None;
        nopath.media_sources = vec![ms];
        assert_eq!(
            sorted_names(entries_from_items(&[ep, nopath], Some(1), o)),
            ["2BG.S01E01.x265.mkv", "S01E02 - Second.mkv"]
        );
    }

    #[test]
    fn original_names_for_movies() {
        let o = Naming::Original;
        let own = with_path(
            item("a", ItemKind::Movie, "(S)ex List"),
            "/v/Movies/Whats your number/Whats your number.mkv",
        );
        // Two loose files in the same folder: named after their files.
        let loose1 = with_path(
            item("b", ItemKind::Movie, "Au plus profond"),
            "/v/Docs/The Deepest Breath (2023).mkv",
        );
        let loose2 = with_path(
            item("c", ItemKind::Movie, "Blackfish"),
            "/v/Docs/Blackfish.mkv",
        );
        let nopath = item("d", ItemKind::Movie, "No path");
        let ctx_items = [own.clone(), loose1, loose2, nopath].map(|mut m| {
            m.media_sources = vec![src("x", None, "/x.mkv", Some(1))];
            m
        });
        assert_eq!(
            sorted_names(entries_from_items(&ctx_items, None, o)),
            [
                "Blackfish",
                "No path",
                "The Deepest Breath (2023)",
                "Whats your number"
            ]
        );

        let mut m = own;
        m.media_sources = vec![
            src(
                "m1",
                Some("Director's Cut"),
                "/v/Movies/W/W - DC.mkv",
                Some(1),
            ),
            src(
                "m2",
                Some("Theatrical"),
                "/v/Movies/W/W.Theatrical.m2ts",
                Some(1),
            ),
        ];
        assert_eq!(
            sorted_names(movie_entries(&m, o)),
            ["W - DC.mkv", "W.Theatrical.m2ts"]
        );
        // The default naming is unchanged.
        assert_eq!(
            sorted_names(movie_entries(&m, Naming::Jellyfin)),
            [
                "(S)ex List - Director's Cut.mkv",
                "(S)ex List - Theatrical.m2ts"
            ]
        );
    }

    #[test]
    fn original_names_for_folders_and_paths() {
        let f = with_path(
            item("f", ItemKind::Folder, "Holidays"),
            "D:\\Videos\\Vacances 2019\\",
        );
        assert_eq!(
            names(&entries_from_items(&[f], None, Naming::Original)),
            ["Vacances 2019"]
        );
        assert_eq!(basename("/a/b/"), Some("b"));
        assert_eq!(basename("/"), None);
        assert_eq!(parent_dir("/a/b.mkv"), Some("/a"));
        assert_eq!(parent_dir("b.mkv"), None);
        assert_eq!(split_ext("a.b.mkv"), ("a.b".into(), Some("mkv".into())));
        assert_eq!(split_ext(".hidden"), (".hidden".into(), None));
        assert_eq!(split_ext("Movie 1.5 beta"), ("Movie 1.5 beta".into(), None));
    }

    // --- filtering ---

    #[test]
    fn skips_virtual_and_remote() {
        let mut virt = item("v", ItemKind::Episode, "Missing");
        virt.location_type = Some(LocationType::Virtual);
        virt.index_number = Some(1);
        let mut remote = item("r", ItemKind::Movie, "Remote");
        let mut rs = src("rs", None, "http://x/y.strm", Some(1));
        rs.protocol = Some(MediaProtocol::Other);
        remote.media_sources = vec![rs];
        assert!(entries_from_items(&[virt, remote], None, Naming::Jellyfin).is_empty());
        // A virtual season is kept: it can hold real episodes.
        let mut vs = item("vs", ItemKind::Season, "Saison 1");
        vs.location_type = Some(LocationType::Virtual);
        vs.index_number = Some(1);
        assert_eq!(
            names(&entries_from_items(&[vs], None, Naming::Jellyfin)),
            ["S01"]
        );
    }

    #[test]
    fn mixed_source_protocols() {
        let mut m = item("m", ItemKind::Movie, "Mixed");
        let mut http = src("h", Some("web"), "http://x", Some(1));
        http.protocol = Some(MediaProtocol::Other);
        m.media_sources = vec![src("f", Some("disk"), "/a.mkv", Some(1)), http];
        // Only one usable source left: single-source naming.
        assert_eq!(names(&movie_entries(&m, Naming::Jellyfin)), ["Mixed.mkv"]);
    }

    // --- extensions ---

    #[test]
    fn extensions() {
        let mut ms = src("s", None, "/a/b.c/Movie.mkv", None);
        assert_eq!(source_ext(&ms).as_deref(), Some("mkv"));
        ms.path = Some("/a/b.c/NoExt".into());
        ms.container = Some("mov,mp4,m4a".into());
        assert_eq!(source_ext(&ms).as_deref(), Some("mov"));
        ms.path = Some("/a/.hidden".into());
        assert_eq!(source_ext(&ms).as_deref(), Some("mov"));
        ms.path = None;
        ms.container = None;
        assert_eq!(source_ext(&ms), None);
        ms.path = Some("C:\\x\\film.avi".into());
        assert_eq!(source_ext(&ms).as_deref(), Some("avi"));
    }

    // --- sanitizing ---

    #[test]
    fn sanitizing() {
        assert_eq!(sanitize("AC/DC"), "AC\u{2215}DC");
        assert_eq!(sanitize("a\0b\nc\u{7f}"), "abc");
        assert_eq!(sanitize("  ..Hidden.. "), "Hidden");
        assert_eq!(sanitize("."), "_");
        assert_eq!(sanitize(".."), "_");
        assert_eq!(sanitize("   "), "_");
        assert_eq!(sanitize("Mr. Robot"), "Mr. Robot");
    }

    #[test]
    fn windows_name_rules() {
        let win = |s| sanitize_for(s, NameRules::Windows);
        assert_eq!(win("Star Wars: Episode IV"), "Star Wars\u{FF1A} Episode IV");
        assert_eq!(
            win(r#"a<b>c"d\e|f?g*h"#),
            "a\u{FF1C}b\u{FF1E}c\u{FF02}d\u{FF3C}e\u{FF5C}f\u{FF1F}g\u{FF0A}h"
        );
        assert_eq!(win("AC/DC"), "AC\u{2215}DC");
        assert_eq!(win("Con"), "Con_");
        assert_eq!(win("nul.txt"), "nul_.txt");
        assert_eq!(win("COM1 . x"), "COM1_ . x");
        assert_eq!(win("Console"), "Console");
        assert_eq!(win("Why?."), "Why\u{FF1F}");
        // Unix rules leave all of these alone.
        assert_eq!(
            sanitize_for("Star Wars: Episode IV?", NameRules::Unix),
            "Star Wars: Episode IV?"
        );
        assert_eq!(sanitize_for("Con", NameRules::Unix), "Con");
    }

    #[test]
    fn windows_names_collide_ignoring_case() {
        let views: Vec<BaseItem> = serde_json::from_value(serde_json::json!([
            {"Id": "L1", "Name": "Films", "CollectionType": "movies"},
            {"Id": "L2", "Name": "films", "CollectionType": "movies"},
            {"Id": "L3", "Name": "What?", "CollectionType": "movies"}
        ]))
        .unwrap();
        let names = |rules| {
            let opts = ListingOptions {
                names: rules,
                ..Default::default()
            };
            library_entries(&views, &opts)
                .into_iter()
                .map(|e| e.name)
                .collect::<Vec<_>>()
        };
        assert_eq!(names(NameRules::Unix), ["Films", "films", "What?"]);
        assert_eq!(
            names(NameRules::Windows),
            ["Films", "films (2)", "What\u{FF1F}"]
        );
    }

    #[test]
    fn truncation_keeps_extension_and_chars() {
        let long = "é".repeat(200); // 400 bytes
        let n = build_name(&long, Some("mkv"), 1);
        assert!(n.len() <= NAME_MAX, "{}", n.len());
        assert!(n.ends_with(".mkv"));
        assert!(n.trim_end_matches(".mkv").chars().all(|c| c == 'é'));
        let n2 = build_name(&long, Some("mkv"), 2);
        assert!(n2.len() <= NAME_MAX && n2.ends_with(" (2).mkv"));
        let ascii = "a".repeat(300);
        assert_eq!(build_name(&ascii, None, 1).len(), NAME_MAX);
    }

    #[test]
    fn collisions_are_stable() {
        let mk = |id: &str, sort: &str| {
            let mut m = item(id, ItemKind::Movie, "Same");
            m.sort_name = Some(sort.into());
            m.media_sources = vec![src(&format!("{id}s"), None, "/a.mkv", Some(1))];
            m
        };
        let a = mk("b-id", "same");
        let b = mk("a-id", "same");
        let c = mk("c-id", "aaa");
        let e1 = entries_from_items(&[a.clone(), b.clone(), c.clone()], None, Naming::Jellyfin);
        let e2 = entries_from_items(&[c, b, a], None, Naming::Jellyfin);
        let pairs = |e: &[Entry]| {
            e.iter()
                .map(|e| (e.key.clone(), e.name.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(pairs(&e1), pairs(&e2));
        assert_eq!(
            pairs(&e1),
            [
                ("c-id".to_string(), "Same".to_string()),
                ("a-id".to_string(), "Same (2)".to_string()),
                ("b-id".to_string(), "Same (3)".to_string()),
            ]
        );
    }

    #[test]
    fn collision_with_existing_suffix() {
        let mut a = item("1", ItemKind::Folder, "X (2)");
        a.sort_name = Some("a".into());
        let mut b = item("2", ItemKind::Folder, "X");
        b.sort_name = Some("b".into());
        let mut c = item("3", ItemKind::Folder, "X");
        c.sort_name = Some("c".into());
        assert_eq!(
            names(&entries_from_items(&[a, b, c], None, Naming::Jellyfin)),
            ["X (2)", "X", "X (3)"]
        );
    }

    #[test]
    fn mtime_parsed() {
        let mut m = item("m", ItemKind::Movie, "M");
        m.media_sources = vec![src("s", None, "/a.mkv", Some(1))];
        let e = movie_entries(&m, Naming::Jellyfin);
        let t = e[0].mtime.unwrap();
        let secs = t.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs();
        assert_eq!(secs, 1_651_762_377);
    }

    // --- real fixtures ---

    fn fixture(name: &str) -> Vec<BaseItem> {
        let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
        let json = std::fs::read_to_string(path).unwrap();
        let r: crate::jellyfin::model::QueryResult<BaseItem> = serde_json::from_str(&json).unwrap();
        r.items
    }

    #[test]
    fn fixture_movies() {
        let items = fixture("movies.json");
        assert_eq!(items.len(), 4);
        // The remote (.strm) movie is skipped; the one without Size is kept.
        let e = entries_from_items(&items, None, Naming::Jellyfin);
        let got: Vec<&str> = names(&e);
        assert_eq!(got.len(), 3, "{got:?}");
        assert!(got.contains(&"Example Hero (2012)"));
        assert!(!got.iter().any(|n| n.starts_with("Sample Three")));
        let hero = items.iter().find(|i| i.name == "Example Hero").unwrap();
        let files = sorted_names(movie_entries(hero, Naming::Jellyfin));
        assert_eq!(
            files,
            [
                "Example Hero (2012) - UHD 2160p.mkv",
                "Example Hero (2012) - standard.mkv",
            ]
        );
        let nosize = items.iter().find(|i| i.name == "Sample Two").unwrap();
        assert_eq!(nosize.media_sources[0].size, None);
    }

    #[test]
    fn fixture_episodes_and_seasons() {
        let eps = fixture("episodes.json");
        assert_eq!(eps.len(), 3);
        let e = entries_from_items(&eps, Some(1), Naming::Jellyfin);
        assert_eq!(
            names(&e),
            [
                "Example Show S01E01 - Pilot.mkv",
                "Example Show S01E02 - Second Episode.mkv"
            ]
        );
        let seasons = entries_from_items(&fixture("seasons.json"), None, Naming::Jellyfin);
        assert_eq!(seasons.len(), 6);
        assert_eq!(seasons[0].name, "S01");
    }

    #[test]
    fn fixture_music_root_and_album() {
        let root = entries_from_items(&fixture("music_root.json"), None, Naming::Jellyfin);
        let got: Vec<_> = root
            .iter()
            .map(|e| match &e.kind {
                EntryKind::Dir(DirKind::Artist { .. }) => format!("artist {}", e.name),
                EntryKind::Dir(DirKind::Album { .. }) => format!("album {}", e.name),
                k => panic!("{k:?}"),
            })
            .collect();
        assert_eq!(
            got,
            [
                "artist Example Band",
                "album Example Soundtrack (2021)",
                "artist Sample Artist"
            ]
        );

        // Two discs: one folder per disc, named after the disc number or,
        // with original names, after each disc's folder on disk.
        let tracks = fixture("album_tracks.json");
        let album = "00000000000000000000000000000203";
        let discs = album_entries(album, &tracks, Naming::Jellyfin);
        assert_eq!(names(&discs), ["Disc 1", "Disc 2"]);
        assert_eq!(discs[1].key, format!("{album}:disc2"));
        assert!(matches!(
            &discs[1].kind,
            EntryKind::Dir(DirKind::Disc { disc: 2, album_id }) if album_id == album
        ));
        assert_eq!(
            names(&album_entries(album, &tracks, Naming::Original)),
            ["Disk 1", "Disk 2"]
        );

        // A disc folder lists that disc's tracks.
        let disc2: Vec<BaseItem> = tracks
            .iter()
            .filter(|t| t.parent_index_number == Some(2))
            .cloned()
            .collect();
        let files = entries_from_items(&disc2, None, Naming::Jellyfin);
        assert_eq!(
            sorted_names(files.clone()),
            ["01 - Second Wind.flac", "02 - Closing Theme.flac"]
        );
        assert!(matches!(
            &files[0].kind,
            EntryKind::File(f) if f.media == MediaKind::Audio && f.size > 0
        ));
    }

    #[test]
    fn single_disc_albums_and_loose_tracks() {
        let track = |id: &str, name: &str, disc: Option<i32>, n: Option<i32>, path: &str| {
            let mut t = item(id, ItemKind::Audio, name);
            t.media_type = Some(MediaType::Audio);
            t.parent_index_number = disc;
            t.index_number = n;
            t.media_sources = vec![src(id, None, path, Some(1))];
            t
        };
        // One disc: tracks straight in the album folder.
        let one = [
            track("a", "Intro", Some(1), Some(1), "/m/A/1-intro.mp3"),
            track("b", "Outro", Some(1), None, "/m/A/x.mp3"),
        ];
        assert_eq!(
            sorted_names(album_entries("al", &one, Naming::Jellyfin)),
            ["01 - Intro.mp3", "Outro.mp3"]
        );
        assert_eq!(
            sorted_names(album_entries("al", &one, Naming::Original)),
            ["1-intro.mp3", "x.mp3"]
        );
        // Two discs whose tracks share a folder on disk: generated disc names,
        // and a track without a disc number stays at the album level.
        let two = [
            track("c", "One", Some(1), Some(1), "/m/B/01.flac"),
            track("d", "Two", Some(2), Some(1), "/m/B/02.flac"),
            track("e", "Bonus", None, None, "/m/B/bonus.flac"),
        ];
        assert_eq!(
            sorted_names(album_entries("al", &two, Naming::Original)),
            ["Disc 1", "Disc 2", "bonus.flac"]
        );
        assert_eq!(
            sorted_names(album_entries("al", &two, Naming::Jellyfin)),
            ["Bonus.flac", "Disc 1", "Disc 2"]
        );
        // One disc in the tags, several folders on disk: the disk folders.
        let spread = [
            track("f", "A", Some(1), Some(1), "/m/C/Disk 1/01 - A.flac"),
            track("g", "B", Some(1), Some(1), "/m/C/Disk 2/01 - B.flac"),
        ];
        for naming in [Naming::Jellyfin, Naming::Original] {
            let e = album_entries("al", &spread, naming);
            assert_eq!(names(&e), ["Disk 1", "Disk 2"]);
            assert_eq!(e[1].key, "al:dir:/m/C/Disk 2");
            assert!(matches!(
                &e[1].kind,
                EntryKind::Dir(DirKind::AlbumDir { dir, .. }) if dir == "/m/C/Disk 2"
            ));
        }
        // Video files keep the video route.
        let mut v = item("v", ItemKind::Video, "Clip");
        v.media_sources = vec![src("vs", None, "/m/clip.mkv", Some(1))];
        assert!(matches!(
            &entries_from_items(&[v], None, Naming::Jellyfin)[0].kind,
            EntryKind::File(f) if f.media == MediaKind::Video
        ));
    }

    #[test]
    fn fixture_user_views() {
        let views = fixture("user_views.json");
        let e = library_entries(&views, &ListingOptions::default());
        // boxsets and playlists are not exposed.
        assert_eq!(e.len(), views.len() - 2);
        assert!(e.iter().any(|e| e.name == "Documentaries"));
    }

    // --- inodes ---

    #[test]
    fn inodes_stable_and_reserved() {
        let mut t1 = InodeTable::new();
        let mut t2 = InodeTable::new();
        let a = t1.assign("item-a");
        let b = t1.assign("item-a:src");
        assert_ne!(a, b);
        assert_eq!(t1.assign("item-a"), a);
        assert_eq!(t2.assign("item-a:src"), b);
        assert_eq!(t2.assign("item-a"), a);
        assert_eq!(t1.key(a), Some("item-a"));
        assert_eq!(t1.ino("item-a:src"), Some(b));
        assert_eq!(t1.ino(""), Some(ROOT_INO));
        for i in 0..10_000 {
            let ino = hash_key(&format!("k{i}"), 0);
            assert!(ino > ROOT_INO);
        }
    }

    #[test]
    fn inode_zero_and_one_remapped() {
        assert_eq!(remap_reserved(0), 2);
        assert_eq!(remap_reserved(1), 3);
        assert_eq!(remap_reserved(2), 2);
        assert_eq!(remap_reserved(u64::MAX), u64::MAX);
    }

    #[test]
    fn forced_collision_rehashes() {
        let mut t = InodeTable::new();
        let fixed = |key: &str, salt: u64| if salt == 0 { 42 } else { hash_key(key, salt) };
        let a = t.assign_with("a", fixed);
        let b = t.assign_with("b", fixed);
        assert_eq!(a, 42);
        assert_ne!(b, 42);
        assert_eq!(t.assign_with("b", fixed), b);
        t.remove(a);
        assert_eq!(t.key(42), None);
        t.remove(ROOT_INO);
        assert_eq!(t.key(ROOT_INO), Some(""));
    }

    // --- translated titles ---

    /// A title source answering from a fixed map, for the naming tests.
    struct FakeTitles(HashMap<String, String>);

    impl TitleSource for FakeTitles {
        fn titles<'a>(
            &'a self,
            items: &'a [BaseItem],
            _lang: &'a str,
        ) -> futures::future::BoxFuture<'a, HashMap<String, String>> {
            Box::pin(async move {
                items
                    .iter()
                    .filter_map(|i| self.0.get(&i.id).map(|t| (i.id.clone(), t.clone())))
                    .collect()
            })
        }
    }

    #[tokio::test]
    async fn titles_replace_names_and_leave_order_alone() {
        // SortName stays Jellyfin's, so the order below is the order the
        // server gave — not the alphabetical order of the translated names.
        let mut a = item("a", ItemKind::Movie, "Inception");
        a.sort_name = Some("Inception".into());
        let mut b = item("b", ItemKind::Movie, "Interstellar");
        b.sort_name = Some("Zzz".into());

        let source = FakeTitles(HashMap::from([
            ("a".to_string(), "Origins".to_string()),
            ("b".to_string(), "Interstellaire".to_string()),
        ]));
        let items = localized(vec![a, b], Some(&source), Some("fr")).await;
        let got: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(got, ["Origins", "Interstellaire"]);
        assert_eq!(items[0].sort_name.as_deref(), Some("Inception"));
        assert_eq!(items[1].sort_name.as_deref(), Some("Zzz"));
    }

    #[tokio::test]
    async fn untranslated_items_keep_their_jellyfin_name() {
        // The source knows nothing about this item.
        let source = FakeTitles(HashMap::new());
        let items = localized(
            vec![item("a", ItemKind::Movie, "Inception")],
            Some(&source),
            Some("fr"),
        )
        .await;
        assert_eq!(items[0].name, "Inception");
        // No source at all: nothing is asked, nothing changes.
        let items = localized(
            vec![item("a", ItemKind::Movie, "Inception")],
            None,
            Some("fr"),
        )
        .await;
        assert_eq!(items[0].name, "Inception");
        // No language either: the flag is off.
        let items = localized(vec![item("a", ItemKind::Movie, "Inception")], None, None).await;
        assert_eq!(items[0].name, "Inception");
    }

    #[tokio::test]
    async fn translated_titles_reach_the_names_built_from_them() {
        let mut ep = item("e", ItemKind::Episode, "Winter Is Coming");
        ep.index_number = Some(1);
        ep.media_sources = vec![src("es", None, "/x/e.mkv", Some(1))];
        let source = FakeTitles(HashMap::from([(
            "e".to_string(),
            "L'hiver vient".to_string(),
        )]));
        let items = localized(vec![ep], Some(&source), Some("fr")).await;
        // The show name a season folder is stored under comes from the TV
        // library listing, which went through the same step.
        let cands = candidates(
            &items,
            Some(1),
            Some("Le Trône de fer"),
            true,
            Naming::Jellyfin,
        );
        let entries = finalize(cands, NameRules::Unix);
        assert_eq!(entries.len(), 1);
        assert!(
            entries[0].name.starts_with("Le Trône de fer"),
            "{}",
            entries[0].name
        );
        assert!(
            entries[0].name.contains("L'hiver vient"),
            "{}",
            entries[0].name
        );
    }
}
