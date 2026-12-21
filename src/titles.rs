//! The seam between "name these items in another language" and wherever the
//! translated titles actually come from.
//!
//! Jellyfin's API cannot answer that question: the server stores one name per
//! item, in the language its metadata was refreshed in, and offers no way to
//! ask for another. So jellyfs asks something else, behind this trait.
//!
//! [`crate::imdb::Index`] is the implementation today: a local index built
//! from IMDb's title-aliases dump, so a listing never waits on the network.
//! Resolving titles over the network was tried first and does not survive a
//! library in the thousands — one request per item, on the `readdir` path,
//! behind a rate limit. Nothing above this trait would change if that were
//! tried again: [`crate::tree::load_children`] and the metadata cache hold a
//! `&dyn TitleSource`, never a concrete source.

use std::collections::HashMap;

use futures::future::BoxFuture;

use crate::jellyfin::model::BaseItem;

pub trait TitleSource: Send + Sync {
    /// Titles of `items` in `lang`, keyed by Jellyfin item id.
    ///
    /// An item the source cannot answer is simply absent from the map, and the
    /// caller keeps Jellyfin's `Name`. Implementations must not turn a failure
    /// into an error: an unreachable source means fewer translations, not a
    /// broken listing.
    fn titles<'a>(
        &'a self,
        items: &'a [BaseItem],
        lang: &'a str,
    ) -> BoxFuture<'a, HashMap<String, String>>;
}
