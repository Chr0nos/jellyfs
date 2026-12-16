//! Tests against a real Jellyfin server. Ignored by default; run with
//! `JELLYFS_TEST_SERVER=… JELLYFS_TEST_USERNAME=… JELLYFS_TEST_PASSWORD_FILE=… \
//!  cargo test --test real_server -- --ignored --nocapture`

use std::collections::HashSet;
use std::time::Duration;

use jellyfs::jellyfin::model::{BaseItem, CollectionType, ItemKind, QueryResult};
use jellyfs::jellyfin::{ClientConfig, JellyfinClient};

async fn client() -> JellyfinClient {
    let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
    let server = jellyfs::cli::parse_server_url(&var("JELLYFS_TEST_SERVER")).unwrap();
    let password =
        jellyfs::password::from_file(var("JELLYFS_TEST_PASSWORD_FILE").as_ref()).unwrap();
    let dir = jellyfs::state::state_dir().unwrap();
    let c = JellyfinClient::new(ClientConfig {
        server,
        username: var("JELLYFS_TEST_USERNAME"),
        password,
        device_name: jellyfs::state::hostname(),
        device_id: jellyfs::state::load_or_create_device_id(&dir).unwrap(),
        connect_timeout: Duration::from_secs(10),
        read_timeout: Duration::from_secs(60),
        retries: 1,
    })
    .unwrap();
    c.public_info().await.unwrap();
    c.login().await.unwrap();
    c
}

/// Every item under `parent`, recursively, without a type filter (light fields).
async fn all_recursive(c: &JellyfinClient, parent: &str) -> Vec<BaseItem> {
    let user = c.user_id().unwrap();
    let mut out = Vec::new();
    loop {
        let q = [
            ("userId", user.clone()),
            ("parentId", parent.to_string()),
            ("recursive", "true".to_string()),
            ("enableImages", "false".to_string()),
            ("enableUserData", "false".to_string()),
            ("startIndex", out.len().to_string()),
            ("limit", "2000".to_string()),
        ];
        let page: QueryResult<BaseItem> = c.get_json("/Items", &q).await.unwrap();
        let n = page.items.len();
        out.extend(page.items);
        if n == 0 || out.len() as u64 >= page.total_record_count {
            return out;
        }
    }
}

async fn check_library_query(c: &JellyfinClient, collection: CollectionType, item_type: ItemKind) {
    let views = c.user_views().await.unwrap();
    let libs: Vec<_> = views
        .iter()
        .filter(|v| v.collection_type == Some(collection))
        .collect();
    assert!(!libs.is_empty(), "no {collection:?} library on this server");
    for lib in libs {
        let items = c.items(&lib.id, Some(item_type), false).await.unwrap();
        let ids: HashSet<_> = items.iter().map(|i| i.id.clone()).collect();
        assert_eq!(
            ids.len(),
            items.len(),
            "{}: duplicate ids across pages",
            lib.name
        );
        assert!(
            items.iter().all(|i| i.item_type == Some(item_type)),
            "{}: unexpected item types",
            lib.name
        );
        let expected: HashSet<_> = all_recursive(c, &lib.id)
            .await
            .into_iter()
            .filter(|i| i.item_type == Some(item_type))
            .map(|i| i.id)
            .collect();
        println!(
            "{} [{collection:?}]: {} {item_type:?} via includeItemTypes, {} via unfiltered recursive",
            lib.name,
            ids.len(),
            expected.len()
        );
        assert_eq!(ids, expected, "{}: result sets differ", lib.name);
    }
}

#[tokio::test]
#[ignore = "needs a real Jellyfin server"]
async fn movie_libraries_query() {
    let c = client().await;
    check_library_query(&c, CollectionType::Movies, ItemKind::Movie).await;
    c.logout().await.unwrap();
}

#[tokio::test]
#[ignore = "needs a real Jellyfin server"]
async fn tvshow_libraries_query() {
    let c = client().await;
    check_library_query(&c, CollectionType::TvShows, ItemKind::Show).await;
    c.logout().await.unwrap();
}
