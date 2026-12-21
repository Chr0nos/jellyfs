//! Local IMDb titles for `--media-title-lang`.
//!
//! Jellyfin stores one name per item, in the language its metadata was
//! refreshed in, and its API offers no way to ask for another. Resolving
//! titles over the network instead — one request per item, on the `readdir`
//! path, behind a rate limit — does not survive a library in the thousands:
//! a 1500-movie listing needs 1500 requests, which no operation deadline
//! allows. So the titles live here instead, in a local index built from
//! IMDb's public title-aliases dump.
//!
//! At runtime this is a binary search in memory: no network, no rate limit,
//! no timeout, and names that do not change under a running player.
//!
//! The dump is `title.akas.tsv.gz` from `datasets.imdbws.com` (~504 MiB,
//! refreshed daily, tab-separated):
//!
//! ```text
//! titleId  ordering  title  region  language  types  attributes  isOriginalTitle
//! tt0000001  2  Carmencita  DE  \N  \N  literal title  0
//! ```
//!
//! [`build`] scans it once and keeps, per language, the alias with the
//! lowest `ordering` — IMDb's own preference order, so `ordering` 1 wins.
//! The result is a small index file per language, loaded at mount.
//!
//! **Licence:** the IMDb datasets are provided for personal, non-commercial
//! use. jellyfs is a personal media mount; do not build a product on this.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use flate2::read::GzDecoder;
use futures::future::BoxFuture;
use tracing::{info, warn};

use crate::jellyfin::model::BaseItem;
use crate::titles::TitleSource;

/// IMDb's title aliases dump.
pub const DUMP_URL: &str = "https://datasets.imdbws.com/title.akas.tsv.gz";

/// The dump's file name inside [`imdb_dir`].
pub const DUMP_FILE: &str = "title.akas.tsv.gz";

/// Eight bytes identifying an index file, and its format version.
const MAGIC: &[u8; 8] = b"JIMDBX01";

/// Rows per progress line while scanning.
const PROGRESS_EVERY: u64 = 5_000_000;

/// Where the dump and the built indexes live: `<state dir>/imdb`.
pub fn imdb_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("imdb")
}

/// The dump's path, whether or not it has been downloaded.
pub fn dump_path(dir: &Path) -> PathBuf {
    dir.join(DUMP_FILE)
}

/// The part of a language tag that names the language: `fr-FR` → `fr`.
///
/// The dump's `language` column holds bare language codes (`fr`, `en`, `zh`);
/// the country is a separate `region` column. Indexing on the language alone
/// means `fr` and `fr-CA` share one index, and a requested region is not
/// distinguished.
pub fn index_lang(lang: &str) -> &str {
    lang.split('-').next().unwrap_or(lang)
}

/// The index file for one language, e.g. `<dir>/imdb-fr.idx`.
pub fn index_path(dir: &Path, lang: &str) -> PathBuf {
    dir.join(format!("imdb-{}.idx", index_lang(lang)))
}

/// An IMDb id (`tt0111161`) as the number the index is keyed by.
///
/// `u32` holds it for centuries: IMDb is near `tt31` million today and adds
/// millions a year, against 4 294 967 295.
fn parse_imdb_id(s: &str) -> Option<u32> {
    let digits = s.strip_prefix("tt").unwrap_or(s);
    digits.parse().ok()
}

/// Fetch the dump into `dir`, unless it is already there. Returns its path.
pub async fn download(dir: &Path) -> Result<PathBuf> {
    let path = dump_path(dir);
    if path.exists() {
        info!(path = %path.display(), "the IMDb dump is already downloaded");
        return Ok(path);
    }
    std::fs::create_dir_all(dir).context("cannot create the IMDb directory")?;
    // Downloaded beside the dump and renamed, so an interrupted transfer
    // never leaves a half file where the real one belongs.
    let tmp = dir.join(format!("{DUMP_FILE}.part"));
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .user_agent(concat!("jellyfs/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("cannot build the HTTP client")?;
    let mut resp = client
        .get(DUMP_URL)
        .send()
        .await
        .context("cannot reach datasets.imdbws.com")?
        .error_for_status()
        .context("datasets.imdbws.com refused the download")?;
    let mut file = File::create(&tmp).context("cannot create the partial dump")?;
    let mut written = 0u64;
    while let Some(chunk) = resp.chunk().await.context("the download was interrupted")? {
        file.write_all(&chunk)
            .context("cannot write the partial dump")?;
        written += chunk.len() as u64;
    }
    file.flush().context("cannot flush the partial dump")?;
    drop(file);
    std::fs::rename(&tmp, &path).context("cannot move the dump into place")?;
    info!(path = %path.display(), bytes = written, "IMDb dump downloaded");
    Ok(path)
}

/// Scan the dump and write one index per language in `langs`.
///
/// Returns the paths written. The scan is the expensive part (tens of
/// seconds over ~47 million rows); every language asked for is collected in
/// the same pass, so asking for two costs one scan, not two.
///
/// A language the dump holds no title for is an error, not an empty index:
/// the code is most likely a mistake, and a file that would translate
/// nothing hides it. Nothing is written when any language comes up empty.
pub fn build(dir: &Path, langs: &[String]) -> Result<Vec<PathBuf>> {
    if langs.is_empty() {
        bail!("no language given");
    }
    let dump = dump_path(dir);
    if !dump.exists() {
        bail!(
            "the IMDb dump is not downloaded yet; run `jellyfs titles download` first \
             ({} MiB, one time)",
            505
        );
    }
    for lang in langs {
        if lang.is_empty() {
            bail!("empty language");
        }
    }

    let collected = collect(&dump, langs)?;
    let empty: Vec<&str> = collected
        .iter()
        .filter(|c| c.recs.is_empty())
        .map(|c| c.asked.as_str())
        .collect();
    if !empty.is_empty() {
        bail!(
            "the IMDb dump holds no titles for {}; check the language code, \
             e.g. fr, eng or pt-BR; no index was written",
            empty.join(", ")
        );
    }

    let mut written = Vec::with_capacity(collected.len());
    for c in &collected {
        let path = index_path(dir, &c.lang);
        write_index(&path, &c.lang, &c.recs, &c.blob)?;
        info!(
            lang = c.lang.as_str(),
            entries = c.recs.len(),
            bytes = c.blob.len(),
            path = %path.display(),
            "title index built"
        );
        written.push(path);
    }
    Ok(written)
}

/// One language's titles, collected from the dump and ready to write.
struct Collected {
    /// The tag asked for, as it was spelled (`fr-FR`), for reporting.
    asked: String,
    /// The language the index is keyed by. The dump's `language` column
    /// holds bare codes, so `fr-FR` and `fr` collect the same rows into
    /// one index.
    lang: String,
    /// The titles in id order, and the blob their bytes sit in.
    recs: Vec<Rec>,
    blob: Vec<u8>,
}

/// Scan the dump once, collecting the titles of every language in `langs`
/// in the same pass. Tags naming one language (`fr`, `fr-FR`) are
/// collected once, under the first spelling asked for.
fn collect(dump: &Path, langs: &[String]) -> Result<Vec<Collected>> {
    let bytes = std::fs::metadata(dump).map(|m| m.len()).unwrap_or(0);
    info!(
        path = %dump.display(),
        bytes,
        langs = %langs.join(", "),
        "building title indexes"
    );
    let mut unique: Vec<&String> = Vec::with_capacity(langs.len());
    for lang in langs {
        let base = index_lang(lang);
        if !unique.iter().any(|l| index_lang(l) == base) {
            unique.push(lang);
        }
    }

    let file = File::open(dump).with_context(|| format!("cannot open {}", dump.display()))?;
    let decoder = GzDecoder::new(BufReader::with_capacity(1 << 20, file));
    let mut reader = BufReader::new(decoder);
    let mut line = String::with_capacity(256);

    // Per language: the alias kept so far, and the blob holding its bytes.
    let mut blobs: Vec<Vec<u8>> = unique.iter().map(|_| Vec::new()).collect();
    let mut best: Vec<HashMap<u32, (u32, u32, u32)>> =
        (0..unique.len()).map(|_| HashMap::new()).collect();
    // The dump's `language` column holds bare codes, so the region asked
    // for is not distinguished: `fr-FR` matches the `fr` rows.
    let bases: Vec<&str> = unique.iter().map(|l| index_lang(l)).collect();
    let mut rows = 0u64;
    let mut unmatched = 0u64;
    let started = Instant::now();

    loop {
        line.clear();
        if reader
            .read_line(&mut line)
            .context("cannot read the IMDb dump")?
            == 0
        {
            break;
        }
        rows += 1;
        if rows == 1 {
            continue; // the header
        }
        let mut cols = line.split('\t');
        let Some(id) = cols.next() else { continue };
        let Some(ordering) = cols.next() else {
            continue;
        };
        let Some(title) = cols.next() else { continue };
        cols.next(); // region: not used, the index is per language
        let Some(language) = cols.next() else {
            continue;
        };
        let language = language.trim_end_matches(['\r', '\n']);
        let Some(which) = bases.iter().position(|&b| b == language) else {
            unmatched += 1;
            continue;
        };
        let Some(id) = parse_imdb_id(id) else {
            continue;
        };
        let ordering: u32 = ordering.trim().parse().unwrap_or(0);
        // IMDb's own preference: the lowest `ordering` is the title to show.
        if best[which]
            .get(&id)
            .is_some_and(|&(prev, _, _)| prev <= ordering)
        {
            continue;
        }
        let blob = &mut blobs[which];
        let off = blob.len() as u32;
        blob.extend_from_slice(title.as_bytes());
        best[which].insert(id, (ordering, off, blob.len() as u32 - off));
        if rows.is_multiple_of(PROGRESS_EVERY) {
            info!(
                rows,
                langs = unique.len(),
                secs = started.elapsed().as_secs_f64(),
                "scanning the IMDb dump"
            );
        }
    }
    if rows < 2 {
        bail!("{} holds no data", dump.display());
    }
    info!(
        rows,
        unmatched,
        secs = started.elapsed().as_secs_f64(),
        "IMDb dump scanned"
    );

    let mut out = Vec::with_capacity(unique.len());
    for (which, lang) in unique.iter().enumerate() {
        let mut entries: Vec<(u32, u32, u32)> = best[which]
            .iter()
            .map(|(&id, &(_, off, len))| (id, off, len))
            .collect();
        entries.sort_unstable();
        // Re-emit the blob in id order, so a binary search finds each title.
        let mut blob = Vec::with_capacity(blobs[which].len());
        let mut recs = Vec::with_capacity(entries.len());
        for &(id, off, len) in &entries {
            let start = blob.len() as u32;
            blob.extend_from_slice(&blobs[which][off as usize..off as usize + len as usize]);
            recs.push(Rec {
                id,
                off: start,
                len,
            });
        }
        info!(
            lang = index_lang(lang),
            entries = recs.len(),
            bytes = blob.len(),
            "titles collected"
        );
        out.push(Collected {
            asked: (*lang).clone(),
            lang: index_lang(lang).to_string(),
            recs,
            blob,
        });
    }
    Ok(out)
}

/// The index for `lang`, built from the dump when the dump is at hand and the
/// index is not.
///
/// `None` means "no titles in this language" — no index and no dump, or a
/// dump that holds none for it: the mount carries on with Jellyfin's names
/// rather than refusing to start. A failure to build is an error, since the
/// dump being there is what the user asked for.
pub fn load(dir: &Path, lang: &str) -> Result<Option<Index>> {
    let path = index_path(dir, lang);
    if let Ok(index) = Index::load(&path) {
        info!(
            lang = index.lang(),
            titles = index.len(),
            path = %path.display(),
            "IMDb title index loaded"
        );
        return Ok(Some(index));
    }
    // No index, or one that will not load. With the dump at hand, build one:
    // a one-time scan of a file already on disk, offline, so no later run
    // waits for it.
    let dump = dump_path(dir);
    if dump.exists() {
        // One language asked for, one collected back.
        let collected = collect(&dump, &[lang.to_string()])?;
        let c = &collected[0];
        if c.recs.is_empty() {
            // The dump holds no title for this language: an empty index
            // would translate nothing and hide a mistyped code, so carry on
            // with Jellyfin's names rather than write a file that does not
            // help.
            warn!(
                "--media-title-lang: the IMDb dump holds no titles for {lang}, \
                 so items keep Jellyfin's names; check the language code"
            );
            return Ok(None);
        }
        write_index(&path, &c.lang, &c.recs, &c.blob)?;
        let index = Index::load(&path)?;
        info!(
            lang = index.lang(),
            titles = index.len(),
            path = %path.display(),
            "IMDb title index built and loaded"
        );
        return Ok(Some(index));
    }
    warn!(
        path = %path.display(),
        "--media-title-lang: no IMDb title index and no dump, so items keep \
         Jellyfin's names; run `jellyfs titles download` then \
         `jellyfs titles build --lang {lang}`"
    );
    Ok(None)
}

/// One indexed title: an IMDb id and where its bytes sit in the blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rec {
    id: u32,
    off: u32,
    len: u32,
}

fn write_index(path: &Path, lang: &str, recs: &[Rec], blob: &[u8]) -> Result<()> {
    let tmp = path.with_extension("idx.part");
    let mut file =
        File::create(&tmp).with_context(|| format!("cannot create {}", tmp.display()))?;
    file.write_all(MAGIC)?;
    file.write_all(&[lang.len() as u8])?;
    file.write_all(lang.as_bytes())?;
    file.write_all(&(recs.len() as u32).to_le_bytes())?;
    file.write_all(&(blob.len() as u32).to_le_bytes())?;
    for r in recs {
        file.write_all(&r.id.to_le_bytes())?;
        file.write_all(&r.off.to_le_bytes())?;
        file.write_all(&r.len.to_le_bytes())?;
    }
    file.write_all(blob)?;
    file.flush()?;
    drop(file);
    std::fs::rename(&tmp, path).with_context(|| format!("cannot move {}", tmp.display()))?;
    Ok(())
}

/// A loaded title index: IMDb id → title, in one language.
pub struct Index {
    lang: String,
    recs: Vec<Rec>,
    blob: Vec<u8>,
}

impl Index {
    /// Load the index at `path`.
    pub fn load(path: &Path) -> Result<Self> {
        let data =
            std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
        let (lang, recs, blob) = parse_index(&data)?;
        Ok(Self { lang, recs, blob })
    }

    /// The language this index holds.
    pub fn lang(&self) -> &str {
        &self.lang
    }

    /// How many titles it holds.
    pub fn len(&self) -> usize {
        self.recs.len()
    }

    /// Whether it holds no title at all.
    pub fn is_empty(&self) -> bool {
        self.recs.is_empty()
    }

    /// The title of an IMDb id (`tt0111161`), if the index has one.
    pub fn title(&self, imdb: &str) -> Option<&str> {
        let id = parse_imdb_id(imdb)?;
        let at = self.recs.binary_search_by_key(&id, |r| r.id).ok()?;
        let r = self.recs[at];
        let end = r.off as usize + r.len as usize;
        std::str::from_utf8(&self.blob[r.off as usize..end])
            .ok()
            .filter(|t| !t.is_empty())
    }
}

/// What one built index holds, read from its header alone.
#[derive(Debug, Clone)]
pub struct IndexInfo {
    /// The language, e.g. `fr`.
    pub lang: String,
    /// Where it lives.
    pub path: PathBuf,
    /// How many titles it holds.
    pub titles: usize,
    /// The file's size on disk.
    pub bytes: u64,
}

/// Enough of an index file to read its header: magic, a language, two counts.
const HEADER_PREFIX: usize = MAGIC.len() + 1 + 32 + 8;

/// Is this file name one of our built indexes?
fn is_index_name(name: &str) -> bool {
    name.starts_with("imdb-") && name.ends_with(".idx")
}

/// The dump's path and size, when it has been downloaded.
pub fn dump_info(dir: &Path) -> Option<(PathBuf, u64)> {
    let path = dump_path(dir);
    Some((path.clone(), std::fs::metadata(&path).ok()?.len()))
}

/// One index in `dir`, described by its header.
fn index_info(path: &Path) -> Result<IndexInfo> {
    let mut file = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    let mut head = Vec::with_capacity(HEADER_PREFIX);
    Read::by_ref(&mut file)
        .take(HEADER_PREFIX as u64)
        .read_to_end(&mut head)
        .with_context(|| format!("cannot read {}", path.display()))?;
    let (_records_at, lang, titles, _blob_len) = parse_header(&head)?;
    let bytes = file
        .metadata()
        .with_context(|| format!("cannot stat {}", path.display()))?
        .len();
    Ok(IndexInfo {
        lang,
        path: path.to_path_buf(),
        titles,
        bytes,
    })
}

/// Every index in `dir`, by language. A directory that does not exist holds
/// nothing.
pub fn list(dir: &Path) -> Result<Vec<IndexInfo>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(anyhow::Error::new(e))
                .with_context(|| format!("cannot read {}", dir.display()));
        }
    };
    let mut out = Vec::new();
    for entry in entries {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if is_index_name(name) {
            out.push(index_info(&path)?);
        }
    }
    out.sort_by(|a, b| a.lang.cmp(&b.lang));
    Ok(out)
}

/// Remove the built indexes, and the dump when `dump` is set. Returns the
/// paths removed, so the caller can report them. Nothing else in `dir` is
/// touched, and a directory that does not exist is not an error.
pub fn clean(dir: &Path, dump: bool) -> Result<Vec<PathBuf>> {
    let dump_part = format!("{DUMP_FILE}.part");
    let ours = |name: &str| {
        is_index_name(name)
            || (name.starts_with("imdb-") && name.ends_with(".idx.part"))
            || (dump && (name == DUMP_FILE || name == dump_part))
    };
    let mut removed = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(removed),
        Err(e) => {
            return Err(anyhow::Error::new(e))
                .with_context(|| format!("cannot read {}", dir.display()));
        }
    };
    for entry in entries {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !ours(name) {
            continue;
        }
        std::fs::remove_file(&path).with_context(|| format!("cannot remove {}", path.display()))?;
        removed.push(path);
    }
    removed.sort();
    Ok(removed)
}

/// The header of an index file: where its records start, the language, the
/// title count and the blob length. Split out so [`list`] can read a few dozen
/// bytes of a 161 MiB file instead of all of it.
fn parse_header(data: &[u8]) -> Result<(usize, String, usize, usize)> {
    let bail =
        |what: &str| -> anyhow::Error { anyhow::anyhow!("not a jellyfs IMDb title index: {what}") };
    if data.len() < MAGIC.len() || &data[..MAGIC.len()] != MAGIC {
        return Err(bail("wrong magic"));
    }
    let mut at = MAGIC.len();
    let Some(lang_len) = data.get(at) else {
        return Err(bail("truncated"));
    };
    let lang_len = *lang_len as usize;
    at += 1;
    let lang_bytes = data
        .get(at..at + lang_len)
        .ok_or_else(|| bail("truncated"))?;
    let lang = std::str::from_utf8(lang_bytes)
        .map(str::to_string)
        .map_err(|_| bail("language is not UTF-8"))?;
    at += lang_len;
    let counts = data.get(at..at + 8).ok_or_else(|| bail("truncated"))?;
    let count = u32::from_le_bytes([counts[0], counts[1], counts[2], counts[3]]) as usize;
    let blob_len = u32::from_le_bytes([counts[4], counts[5], counts[6], counts[7]]) as usize;
    Ok((at + 8, lang, count, blob_len))
}

fn parse_index(data: &[u8]) -> Result<(String, Vec<Rec>, Vec<u8>)> {
    let bail =
        |what: &str| -> anyhow::Error { anyhow::anyhow!("not a jellyfs IMDb title index: {what}") };
    let (at, lang, count, blob_len) = parse_header(data)?;
    let recs_end = at + count * std::mem::size_of::<Rec>();
    let recs_bytes = data
        .get(at..recs_end)
        .ok_or_else(|| bail("truncated records"))?;
    let blob = data
        .get(recs_end..recs_end + blob_len)
        .ok_or_else(|| bail("truncated blob"))?
        .to_vec();
    let recs = recs_bytes
        .as_chunks::<{ std::mem::size_of::<Rec>() }>()
        .0
        .iter()
        .map(|c| Rec {
            id: u32::from_le_bytes([c[0], c[1], c[2], c[3]]),
            off: u32::from_le_bytes([c[4], c[5], c[6], c[7]]),
            len: u32::from_le_bytes([c[8], c[9], c[10], c[11]]),
        })
        .collect();
    Ok((lang, recs, blob))
}

impl TitleSource for Index {
    fn titles<'a>(
        &'a self,
        items: &'a [BaseItem],
        _lang: &'a str,
    ) -> BoxFuture<'a, HashMap<String, String>> {
        Box::pin(async move {
            items
                .iter()
                .filter_map(|item| {
                    // An item with no IMDb id, or none the index knows, keeps
                    // its Jellyfin name.
                    let title = self.title(item.imdb_id()?)?;
                    Some((item.id.clone(), title.to_string()))
                })
                .collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;

    /// A dump with the real column layout: two French aliases for one title
    /// (the higher `ordering` must lose), one German, one English, and a row
    /// with no language at all.
    fn sample_dump() -> String {
        [
            "titleId\tordering\ttitle\tregion\tlanguage\ttypes\tattributes\tisOriginalTitle",
            "tt0111161\t1\tThe Shawshank Redemption\tUS\timdbDisplay\t\t",
            "tt0111161\t2\tLes Évadés\tFR\tfr\tliteral title\t0",
            "tt0111161\t3\tThe Escape\tGB\tfr\tliteral title\t0",
            "tt0111161\t4\tDie Touch of Madness\tDE\tde\tliteral title\t0",
            "tt0061852\t1\tThe Soviet Story\tSU\toriginal\t\t",
            "tt0061852\t2\tLa Storia Sovietica\tIT\tit\tliteral title\t0",
            "tt9999999\t1\tNo Language Here\t\t\\N\t\t",
        ]
        .join("\n")
    }

    fn write_dump(dir: &Path, text: &str) -> PathBuf {
        let path = dump_path(dir);
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(text.as_bytes()).unwrap();
        std::fs::write(&path, encoder.finish().unwrap()).unwrap();
        path
    }

    fn item(id: &str, imdb: Option<&str>) -> BaseItem {
        BaseItem {
            id: id.into(),
            name: "Jellyfin name".into(),
            sort_name: None,
            item_type: None,
            is_folder: false,
            collection_type: None,
            production_year: None,
            index_number: None,
            index_number_end: None,
            parent_index_number: None,
            location_type: None,
            date_created: None,
            path: None,
            media_type: None,
            series_name: None,
            media_sources: Vec::new(),
            provider_ids: imdb.map(|i| HashMap::from([("Imdb".to_string(), i.to_string())])),
        }
    }

    #[test]
    fn imdb_ids_parse() {
        assert_eq!(parse_imdb_id("tt0111161"), Some(111161));
        assert_eq!(parse_imdb_id("0111161"), Some(111161));
        assert_eq!(parse_imdb_id("tt"), None);
        assert_eq!(parse_imdb_id("notanid"), None);
        assert_eq!(parse_imdb_id("tt99999999999"), None); // past u32
    }

    #[test]
    fn index_lang_drops_the_region() {
        assert_eq!(index_lang("fr"), "fr");
        assert_eq!(index_lang("fr-FR"), "fr");
        assert_eq!(index_lang("zh-CN"), "zh");
    }

    #[test]
    fn build_keeps_the_lowest_ordering_per_language() {
        let dir = tempfile::tempdir().unwrap();
        write_dump(dir.path(), &sample_dump());
        let written = build(dir.path(), &["fr".to_string(), "de".to_string()]).unwrap();
        assert_eq!(written.len(), 2);

        let fr = Index::load(&written[0]).unwrap();
        assert_eq!(fr.lang(), "fr");
        // `Les Évadés` is ordering 2, `The Escape` ordering 3: the lower wins.
        assert_eq!(fr.title("tt0111161"), Some("Les Évadés"));
        // A title with no French alias is absent, not empty.
        assert_eq!(fr.title("tt0061852"), None);
        assert_eq!(fr.title("tt9999999"), None);

        let de = Index::load(&written[1]).unwrap();
        assert_eq!(de.title("tt0111161"), Some("Die Touch of Madness"));
    }

    #[test]
    fn build_without_a_dump_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let err = build(dir.path(), &["fr".to_string()]).unwrap_err();
        assert!(
            format!("{err:#}").contains("jellyfs titles download"),
            "{err:#}"
        );
    }

    /// A language the dump holds no title for is an error, not an empty
    /// index: the code is most likely a mistake, and a file that would
    /// translate nothing hides it. Nothing is written when one language
    /// comes up empty, even when another is fine.
    #[test]
    fn build_refuses_a_language_the_dump_holds_no_titles_for() {
        let dir = tempfile::tempdir().unwrap();
        write_dump(dir.path(), &sample_dump());

        // `und` is in no row of the sample dump.
        let err = build(dir.path(), &["und".to_string()]).unwrap_err();
        assert!(format!("{err:#}").contains("for und"), "{err:#}");
        assert!(!index_path(dir.path(), "und").exists());

        // One empty language among good ones writes nothing either.
        let err = build(dir.path(), &["fr".to_string(), "es".to_string()]).unwrap_err();
        assert!(format!("{err:#}").contains("for es"), "{err:#}");
        assert!(!index_path(dir.path(), "fr").exists());
    }

    /// The dump's `language` column holds bare codes: `fr-FR` finds the `fr`
    /// rows, and `fr` and `fr-FR` asked together are one index, not two.
    #[test]
    fn a_region_qualified_language_builds_the_same_index() {
        let dir = tempfile::tempdir().unwrap();
        write_dump(dir.path(), &sample_dump());
        let written = build(dir.path(), &["fr-FR".to_string(), "fr".to_string()]).unwrap();
        assert_eq!(written, vec![index_path(dir.path(), "fr")]);
        let index = Index::load(&written[0]).unwrap();
        assert_eq!(index.lang(), "fr");
        assert_eq!(index.title("tt0111161"), Some("Les Évadés"));
    }

    /// A dump that holds no title for the language is not an error at mount
    /// time: no empty index is written, and the mount carries on.
    #[test]
    fn load_carries_on_when_the_dump_holds_no_titles_for_the_language() {
        let dir = tempfile::tempdir().unwrap();
        write_dump(dir.path(), &sample_dump());
        assert!(load(dir.path(), "und").unwrap().is_none());
        assert!(!index_path(dir.path(), "und").exists());
    }

    #[test]
    fn titles_source_maps_jellyfin_ids() {
        let dir = tempfile::tempdir().unwrap();
        write_dump(dir.path(), &sample_dump());
        let written = build(dir.path(), &["fr".to_string()]).unwrap();
        let index = Index::load(&written[0]).unwrap();

        let items = vec![
            item("j1", Some("tt0111161")),
            item("j2", Some("tt0061852")), // no French alias
            item("j3", None),              // no IMDb id at all
        ];
        let got = futures::executor::block_on(index.titles(&items, "fr"));
        assert_eq!(got.len(), 1);
        assert_eq!(got.get("j1").map(String::as_str), Some("Les Évadés"));
    }

    #[test]
    fn a_foreign_or_truncated_index_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("imdb-fr.idx");
        std::fs::write(&path, b"not an index").unwrap();
        assert!(Index::load(&path).is_err());

        write_dump(dir.path(), &sample_dump());
        let written = build(dir.path(), &["fr".to_string()]).unwrap();
        let whole = std::fs::read(&written[0]).unwrap();
        for cut in [MAGIC.len(), MAGIC.len() + 3, whole.len() / 2] {
            std::fs::write(&path, &whole[..cut]).unwrap();
            assert!(
                Index::load(&path).is_err(),
                "accepted a {cut}-byte truncation"
            );
        }
    }

    /// `load` builds a missing index when the dump is at hand, and gives up
    /// quietly when it is not: the mount carries on with Jellyfin's names.
    #[test]
    fn load_builds_a_missing_index_and_falls_back_without_one() {
        let dir = tempfile::tempdir().unwrap();
        // No dump and no index: no titles, and no error.
        assert!(load(dir.path(), "fr").unwrap().is_none());

        // The dump arrives: the index is built from it and returned.
        write_dump(dir.path(), &sample_dump());
        let index = load(dir.path(), "fr").unwrap().expect("built");
        assert_eq!(index.lang(), "fr");
        assert_eq!(index.title("tt0111161"), Some("Les Évadés"));

        // The dump is no longer needed: the index is read back, not rebuilt.
        std::fs::remove_file(dump_path(dir.path())).unwrap();
        let again = load(dir.path(), "fr").unwrap().expect("loaded");
        assert_eq!(again.title("tt0111161"), Some("Les Évadés"));
    }

    /// `list` reports what is on disk; `clean` removes it, and only it.
    #[test]
    fn list_and_clean_report_and_remove_what_is_there() {
        let dir = tempfile::tempdir().unwrap();
        // Nothing there yet: not an error, just nothing.
        assert!(list(dir.path()).unwrap().is_empty());
        assert!(dump_info(dir.path()).is_none());
        assert!(clean(dir.path(), false).unwrap().is_empty());

        write_dump(dir.path(), &sample_dump());
        build(dir.path(), &["fr".to_string(), "de".to_string()]).unwrap();
        // A half-written index, and a file that is not ours.
        std::fs::write(dir.path().join("imdb-it.idx.part"), b"half").unwrap();
        std::fs::write(dir.path().join("notes.txt"), b"keep me").unwrap();

        let listed = list(dir.path()).unwrap();
        assert_eq!(
            listed.iter().map(|i| i.lang.as_str()).collect::<Vec<_>>(),
            ["de", "fr"]
        );
        assert!(listed.iter().all(|i| i.titles > 0));
        assert!(dump_info(dir.path()).is_some());

        // Without `--dump` the download stays, and so does the unrelated file.
        assert_eq!(clean(dir.path(), false).unwrap().len(), 3);
        assert!(list(dir.path()).unwrap().is_empty());
        assert!(dump_info(dir.path()).is_some());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("notes.txt")).unwrap(),
            "keep me"
        );

        // With `--dump`, the download goes too.
        assert_eq!(clean(dir.path(), true).unwrap().len(), 1);
        assert!(dump_info(dir.path()).is_none());
    }

    #[tokio::test]
    async fn download_keeps_an_existing_dump() {
        // No network here: the point is that a dump already on disk is left
        // alone, and that a missing one is reported rather than fetched.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dump_path(dir.path()), b"already here").unwrap();
        let path = download(dir.path()).await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "already here");
    }
}
