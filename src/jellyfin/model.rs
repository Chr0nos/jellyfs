//! Serde structs for the Jellyfin API, limited to the fields jellyfs reads.
//! Checked against the OpenAPI spec of Jellyfin 12.4.0 (`<server>/api-docs/openapi.json`);
//! the routes and fields used are the same from 10.9 on.

use serde::Deserialize;

/// `PublicSystemInfo` / `SystemInfo` (only the fields we use).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SystemInfo {
    pub version: Option<String>,
    pub server_name: Option<String>,
    pub product_name: Option<String>,
    pub id: Option<String>,
}

/// `AuthenticationResult`. Deliberately not `Debug`: it holds the token.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct AuthenticationResult {
    pub access_token: Option<String>,
    pub user: Option<UserDto>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct UserDto {
    pub id: String,
    pub name: Option<String>,
}

/// `BaseItemDtoQueryResult`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct QueryResult<T> {
    #[serde(default = "Vec::new")]
    pub items: Vec<T>,
    #[serde(default)]
    pub total_record_count: u64,
    #[serde(default)]
    pub start_index: u64,
}

/// Trimmed `BaseItemDto`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct BaseItem {
    pub id: String,
    #[serde(default)]
    pub name: String,
    pub sort_name: Option<String>,
    #[serde(rename = "Type")]
    pub item_type: Option<ItemKind>,
    #[serde(default)]
    pub is_folder: bool,
    /// Null for mixed libraries.
    pub collection_type: Option<CollectionType>,
    pub production_year: Option<i32>,
    pub index_number: Option<i32>,
    pub index_number_end: Option<i32>,
    pub parent_index_number: Option<i32>,
    pub location_type: Option<LocationType>,
    pub date_created: Option<String>,
    pub path: Option<String>,
    pub media_type: Option<MediaType>,
    pub series_name: Option<String>,
    #[serde(default)]
    pub media_sources: Vec<MediaSource>,
    /// External ids (`Imdb`, `Tmdb`, `Tvdb`…), only present when the listing
    /// asked for `fields=ProviderIds`.
    #[serde(default)]
    pub provider_ids: Option<std::collections::HashMap<String, String>>,
}

impl BaseItem {
    /// The item's IMDb id (`tt0111161`), when the listing carried provider
    /// ids. Jellyfin's TMDB provider sets `Imdb` on movies, series and
    /// episodes, which is what [`crate::imdb`] indexes by.
    pub fn imdb_id(&self) -> Option<&str> {
        let id = self.provider_ids.as_ref()?.get("Imdb")?.trim();
        (!id.is_empty()).then_some(id)
    }
}

/// Trimmed `MediaSourceInfo`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct MediaSource {
    pub id: Option<String>,
    pub name: Option<String>,
    pub path: Option<String>,
    pub container: Option<String>,
    pub size: Option<u64>,
    pub protocol: Option<MediaProtocol>,
}

// Enums from the Jellyfin OpenAPI spec, limited to the values jellyfs acts on. Any
// other value (including one a newer server adds) parses as `Other`.

/// `BaseItemKind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum ItemKind {
    Movie,
    /// A TV show (Jellyfin's `Series`).
    #[serde(rename = "Series")]
    Show,
    Season,
    Episode,
    Folder,
    CollectionFolder,
    Video,
    MusicArtist,
    MusicAlbum,
    Audio,
    // Out of scope: collections, playlists, photos, books, audiobooks.
    BoxSet,
    Playlist,
    PlaylistsFolder,
    ManualPlaylistsFolder,
    PhotoAlbum,
    AudioBook,
    Book,
    Photo,
    #[serde(other)]
    Other,
}

impl ItemKind {
    /// Kinds jellyfs does not show, even when they are folders.
    pub fn is_out_of_scope(self) -> bool {
        matches!(
            self,
            ItemKind::BoxSet
                | ItemKind::Playlist
                | ItemKind::PlaylistsFolder
                | ItemKind::ManualPlaylistsFolder
                | ItemKind::PhotoAlbum
                | ItemKind::AudioBook
                | ItemKind::Book
                | ItemKind::Photo
        )
    }

    /// The value to send in `includeItemTypes`.
    pub fn as_str(self) -> &'static str {
        match self {
            ItemKind::Movie => "Movie",
            ItemKind::Show => "Series",
            ItemKind::Season => "Season",
            ItemKind::Episode => "Episode",
            ItemKind::Folder => "Folder",
            ItemKind::CollectionFolder => "CollectionFolder",
            ItemKind::Video => "Video",
            ItemKind::BoxSet => "BoxSet",
            ItemKind::Playlist => "Playlist",
            ItemKind::PlaylistsFolder => "PlaylistsFolder",
            ItemKind::ManualPlaylistsFolder => "ManualPlaylistsFolder",
            ItemKind::MusicAlbum => "MusicAlbum",
            ItemKind::MusicArtist => "MusicArtist",
            ItemKind::PhotoAlbum => "PhotoAlbum",
            ItemKind::Audio => "Audio",
            ItemKind::AudioBook => "AudioBook",
            ItemKind::Book => "Book",
            ItemKind::Photo => "Photo",
            ItemKind::Other => "",
        }
    }
}

/// `CollectionType` of a library (`UserViews`). Mixed libraries have none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CollectionType {
    Movies,
    TvShows,
    Music,
    HomeVideos,
    Folders,
    Unknown,
    #[serde(other)]
    Other,
}

/// `LocationType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum LocationType {
    FileSystem,
    Remote,
    Virtual,
    Offline,
    #[serde(other)]
    Other,
}

/// `MediaProtocol` of a media source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum MediaProtocol {
    File,
    #[serde(other)]
    Other,
}

/// `MediaType` of an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum MediaType {
    Video,
    Audio,
    #[serde(other)]
    Other,
}

/// What a file's bytes are, which decides the streaming route
/// (`/Videos/{id}/stream` or `/Audio/{id}/stream`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MediaKind {
    #[default]
    Video,
    Audio,
}

impl MediaKind {
    pub fn of(item: &BaseItem) -> Self {
        if item.item_type == Some(ItemKind::Audio) || item.media_type == Some(MediaType::Audio) {
            Self::Audio
        } else {
            Self::Video
        }
    }
}

/// `(major, minor)` of a `Version` string such as `12.4.0`.
pub fn parse_version(version: &str) -> Option<(u32, u32)> {
    let mut parts = version.trim().split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some((major, minor))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(parse_version("12.4.0"), Some((12, 4)));
        assert_eq!(parse_version("10.11.5"), Some((10, 11)));
        assert_eq!(parse_version(" 12.0 "), Some((12, 0)));
        assert_eq!(parse_version("12"), None);
        assert_eq!(parse_version("garbage"), None);
    }

    #[test]
    fn enums_parse_known_and_unknown_values() {
        let json = r#"[
            {"Id":"1","Type":"Movie","LocationType":"Virtual","MediaType":"Video","CollectionType":"tvshows",
             "MediaSources":[{"Protocol":"File"},{"Protocol":"Http"}]},
            {"Id":"2","Type":"SomeFutureKind","LocationType":"Elsewhere","MediaType":"Hologram","CollectionType":"books"},
            {"Id":"3"}
        ]"#;
        let items: Vec<BaseItem> = serde_json::from_str(json).unwrap();
        assert_eq!(items[0].item_type, Some(ItemKind::Movie));
        assert_eq!(items[0].location_type, Some(LocationType::Virtual));
        assert_eq!(items[0].media_type, Some(MediaType::Video));
        assert_eq!(items[0].collection_type, Some(CollectionType::TvShows));
        assert_eq!(
            items[0].media_sources[0].protocol,
            Some(MediaProtocol::File)
        );
        assert_eq!(
            items[0].media_sources[1].protocol,
            Some(MediaProtocol::Other)
        );
        assert_eq!(items[1].item_type, Some(ItemKind::Other));
        assert_eq!(items[1].location_type, Some(LocationType::Other));
        assert_eq!(items[1].media_type, Some(MediaType::Other));
        assert_eq!(items[1].collection_type, Some(CollectionType::Other));
        assert_eq!(items[2].item_type, None);
    }

    #[test]
    fn item_kind_round_trip() {
        for k in [
            ItemKind::Movie,
            ItemKind::Show,
            ItemKind::Season,
            ItemKind::Episode,
            ItemKind::Folder,
            ItemKind::CollectionFolder,
            ItemKind::Video,
        ] {
            let parsed: ItemKind = serde_json::from_value(k.as_str().into()).unwrap();
            assert_eq!(parsed, k);
        }
    }

    #[test]
    fn parse_item_with_missing_fields() {
        let json = r#"{"Items":[{"Id":"abc","Name":"Mixed","IsFolder":true,"CollectionType":null,"Unknown":1}],"TotalRecordCount":1,"StartIndex":0}"#;
        let r: QueryResult<BaseItem> = serde_json::from_str(json).unwrap();
        assert_eq!(r.items.len(), 1);
        assert!(r.items[0].collection_type.is_none());
        assert!(r.items[0].media_sources.is_empty());
    }
}
