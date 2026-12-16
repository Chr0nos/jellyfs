//! Dev tool: log in like `jellyfs` and print the raw JSON of one GET request.
//! Usage: cargo run --example api_dump -- <server> <username> <password-file> <path> [key=value…]
//! `{userId}` in values is replaced by the logged-in user id.

use std::time::Duration;

use jellyfs::jellyfin::{ClientConfig, JellyfinClient};
use reqwest::Method;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    anyhow::ensure!(
        args.len() >= 4,
        "usage: api_dump <server> <user> <pwfile> <path> [k=v…]"
    );
    let password = jellyfs::password::from_file(args[2].as_ref())?;
    let dir = jellyfs::state::state_dir()?;
    let client = JellyfinClient::new(ClientConfig {
        server: jellyfs::cli::parse_server_url(&args[0]).map_err(anyhow::Error::msg)?,
        username: args[1].clone(),
        password,
        device_name: jellyfs::state::hostname(),
        device_id: jellyfs::state::load_or_create_device_id(&dir)?,
        connect_timeout: Duration::from_secs(10),
        read_timeout: Duration::from_secs(60),
        retries: 0,
    })?;
    client.login().await?;
    let uid = client.user_id().unwrap_or_default();
    let query: Vec<(String, String)> = args[4..]
        .iter()
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.to_string(), v.replace("{userId}", &uid)))
        .collect();
    let resp = client
        .send(Method::GET, &args[3], &|r| r.query(&query))
        .await?;
    eprintln!("status {}", resp.status());
    println!("{}", resp.text().await?);
    client.logout().await?;
    Ok(())
}
