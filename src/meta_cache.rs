//! Node table and folder listings with a TTL.
//!
//! Every known inode maps to a [`Node`] (parent, name, kind, size, mtime), so
//! `getattr` never needs the network. A folder's children are loaded lazily on
//! the first `lookup`/`readdir`, kept for `ttl`, then reloaded on the next
//! access. Concurrent loads of the same folder share one request.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

use thiserror::Error;
use tracing::debug;

use crate::jellyfin::{ApiError, JellyfinClient};
use crate::titles::TitleSource;
use crate::tree::{
    DirKind, Entry, EntryKind, InodeTable, ListingOptions, NameRules, ROOT_INO, load_children,
};

#[derive(Debug, Clone)]
pub struct Node {
    pub parent: u64,
    pub name: String,
    pub kind: EntryKind,
    pub mtime: Option<SystemTime>,
}

impl Node {
    pub fn is_dir(&self) -> bool {
        matches!(self.kind, EntryKind::Dir(_))
    }
}

/// One child in a listing, in display order.
#[derive(Debug, Clone)]
pub struct Child {
    pub ino: u64,
    pub name: String,
    pub is_dir: bool,
}

struct Listing {
    children: Arc<Vec<Child>>,
    by_name: HashMap<String, u64>,
    loaded_at: Instant,
}

#[derive(Default)]
struct State {
    inodes: InodeTable,
    nodes: HashMap<u64, Node>,
    listings: HashMap<u64, Listing>,
}

#[derive(Debug, Error)]
pub enum MetaError {
    #[error("no such file or directory")]
    NotFound,
    #[error("not a directory")]
    NotDir,
    #[error(transparent)]
    Api(#[from] ApiError),
}

impl MetaError {
    pub fn errno(&self) -> i32 {
        match self {
            MetaError::NotFound => libc::ENOENT,
            MetaError::NotDir => libc::ENOTDIR,
            MetaError::Api(e) => e.errno(),
        }
    }
}

/// Result of a cached lookup: `None` when the listing must be (re)loaded first.
pub type Cached<T> = Option<Result<T, MetaError>>;

pub struct MetaCache {
    client: Arc<JellyfinClient>,
    listing: ListingOptions,
    /// Where `--media-title-lang` gets its titles; `None` keeps Jellyfin's.
    title_source: Option<Arc<dyn TitleSource>>,
    ttl: Duration,
    state: RwLock<State>,
    /// One async mutex per folder being loaded (request deduplication).
    loading: Mutex<HashMap<u64, Arc<tokio::sync::Mutex<()>>>>,
}

impl MetaCache {
    pub fn new(
        client: Arc<JellyfinClient>,
        listing: ListingOptions,
        title_source: Option<Arc<dyn TitleSource>>,
        ttl: Duration,
    ) -> Self {
        let mut state = State::default();
        state.nodes.insert(
            ROOT_INO,
            Node {
                parent: ROOT_INO,
                name: String::new(),
                kind: EntryKind::Dir(DirKind::Root),
                mtime: None,
            },
        );
        Self {
            client,
            listing,
            title_source,
            ttl,
            state: RwLock::new(state),
            loading: Mutex::new(HashMap::new()),
        }
    }

    /// The title source as a trait object, for [`load_children`].
    fn titles(&self) -> Option<&dyn TitleSource> {
        self.title_source.as_deref()
    }

    pub fn client(&self) -> &Arc<JellyfinClient> {
        &self.client
    }

    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    pub fn node_count(&self) -> usize {
        self.state.read().map(|s| s.nodes.len()).unwrap_or(0)
    }

    /// The node for `ino`, without any network access.
    pub fn node(&self, ino: u64) -> Option<Node> {
        self.state.read().ok()?.nodes.get(&ino).cloned()
    }

    fn is_fresh(&self, l: &Listing) -> bool {
        l.loaded_at.elapsed() < self.ttl
    }

    /// `parent`'s child called `name`, if its listing is loaded and fresh.
    /// Under [`NameRules::Windows`] a name that differs only by case matches
    /// too (names are unique ignoring case there).
    pub fn cached_lookup(&self, parent: u64, name: &str) -> Cached<(u64, Node)> {
        let s = self.state.read().ok()?;
        let Some(p) = s.nodes.get(&parent) else {
            return Some(Err(MetaError::NotFound));
        };
        if !p.is_dir() {
            return Some(Err(MetaError::NotDir));
        }
        let l = s.listings.get(&parent).filter(|l| self.is_fresh(l))?;
        Some(
            l.by_name
                .get(name)
                .copied()
                .or_else(|| self.fold_lookup(l, name))
                .and_then(|ino| s.nodes.get(&ino).map(|n| (ino, n.clone())))
                .ok_or(MetaError::NotFound),
        )
    }

    /// Case-insensitive match under [`NameRules::Windows`].
    fn fold_lookup(&self, l: &Listing, name: &str) -> Option<u64> {
        let rules = self.listing.names;
        if rules == NameRules::Unix {
            return None;
        }
        let key = rules.fold(name);
        l.children
            .iter()
            .find(|c| rules.fold(&c.name) == key)
            .map(|c| c.ino)
    }

    /// `ino`'s children, if its listing is loaded and fresh.
    pub fn cached_children(&self, ino: u64) -> Cached<Arc<Vec<Child>>> {
        let s = self.state.read().ok()?;
        let Some(n) = s.nodes.get(&ino) else {
            return Some(Err(MetaError::NotFound));
        };
        if !n.is_dir() {
            return Some(Err(MetaError::NotDir));
        }
        let l = s.listings.get(&ino).filter(|l| self.is_fresh(l))?;
        Some(Ok(l.children.clone()))
    }

    /// Load `ino`'s children unless a fresh listing exists. Only one load per
    /// folder runs at a time; waiters reuse its result. A failed load keeps
    /// the previous listing and nodes.
    pub async fn ensure_loaded(&self, ino: u64) -> Result<(), MetaError> {
        let lock = {
            let mut map = self.loading.lock().map_err(|_| MetaError::NotFound)?;
            map.entry(ino).or_default().clone()
        };
        let _guard = lock.lock().await;
        let dir = {
            let s = self.state.read().map_err(|_| MetaError::NotFound)?;
            let node = s.nodes.get(&ino).ok_or(MetaError::NotFound)?;
            if s.listings.get(&ino).is_some_and(|l| self.is_fresh(l)) {
                return Ok(());
            }
            match &node.kind {
                EntryKind::Dir(d) => d.clone(),
                EntryKind::File(_) => return Err(MetaError::NotDir),
            }
        };
        let started = Instant::now();
        match load_children(&self.client, &dir, &self.listing, self.titles()).await {
            Ok(entries) => {
                debug!(
                    ino,
                    children = entries.len(),
                    ms = started.elapsed().as_millis() as u64,
                    "folder loaded"
                );
                self.apply(ino, entries);
                Ok(())
            }
            Err(e) => {
                if e.errno() == libc::ENOENT {
                    // The folder is gone on the server: make its parent reload.
                    self.invalidate_parent_of(ino);
                }
                Err(e.into())
            }
        }
    }

    /// Install a new listing for `parent` and drop the nodes that vanished.
    fn apply(&self, parent: u64, entries: Vec<Entry>) {
        let Ok(mut s) = self.state.write() else {
            return;
        };
        let old: HashSet<u64> = s
            .listings
            .get(&parent)
            .map(|l| l.children.iter().map(|c| c.ino).collect())
            .unwrap_or_default();
        let mut children = Vec::with_capacity(entries.len());
        let mut by_name = HashMap::with_capacity(entries.len());
        for e in entries {
            let ino = s.inodes.assign(&e.key);
            children.push(Child {
                ino,
                name: e.name.clone(),
                is_dir: e.is_dir(),
            });
            by_name.insert(e.name.clone(), ino);
            s.nodes.insert(
                ino,
                Node {
                    parent,
                    name: e.name,
                    kind: e.kind,
                    mtime: e.mtime,
                },
            );
        }
        let current: HashSet<u64> = children.iter().map(|c| c.ino).collect();
        for gone in old.difference(&current) {
            remove_subtree(&mut s, *gone, parent);
        }
        s.listings.insert(
            parent,
            Listing {
                children: Arc::new(children),
                by_name,
                loaded_at: Instant::now(),
            },
        );
    }

    /// Expire the listing of `ino`'s parent (the item vanished on the server).
    pub fn invalidate_parent_of(&self, ino: u64) {
        if let Ok(mut s) = self.state.write() {
            let parent = s.nodes.get(&ino).map(|n| n.parent);
            if let Some(p) = parent {
                s.listings.remove(&p);
            }
        }
    }
}

/// Remove `ino` and everything below it, if it still belongs to `parent`
/// (an item listed under two parents keeps its node).
fn remove_subtree(s: &mut State, ino: u64, parent: u64) {
    if ino == ROOT_INO || s.nodes.get(&ino).is_none_or(|n| n.parent != parent) {
        return;
    }
    let mut stack = vec![ino];
    while let Some(cur) = stack.pop() {
        if let Some(l) = s.listings.remove(&cur) {
            stack.extend(
                l.children
                    .iter()
                    .map(|c| c.ino)
                    .filter(|c| s.nodes.get(c).is_some_and(|n| n.parent == cur)),
            );
        }
        s.nodes.remove(&cur);
        s.inodes.remove(cur);
    }
}
