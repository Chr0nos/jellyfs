//! Serde structs for the Jellyfin API, limited to the fields jellyfs reads.
//! Checked against `docs/openapi.json` (Jellyfin 12.4.0).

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
    pub item_type: Option<String>,
    #[serde(default)]
    pub is_folder: bool,
    /// `movies`, `tvshows`, `homevideos`, … ; null for mixed libraries.
    pub collection_type: Option<String>,
    pub production_year: Option<i32>,
    pub index_number: Option<i32>,
    pub index_number_end: Option<i32>,
    pub parent_index_number: Option<i32>,
    /// `FileSystem`, `Remote`, `Virtual`, `Offline`.
    pub location_type: Option<String>,
    pub date_created: Option<String>,
    pub path: Option<String>,
    #[serde(default)]
    pub media_sources: Vec<MediaSource>,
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
    /// `File`, `Http`, …
    pub protocol: Option<String>,
}

/// Major version of a `Version` string such as `12.4.0`.
pub fn major_version(version: &str) -> Option<u32> {
    version.trim().split('.').next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn major() {
        assert_eq!(major_version("12.4.0"), Some(12));
        assert_eq!(major_version("10.11.5"), Some(10));
        assert_eq!(major_version("garbage"), None);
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
