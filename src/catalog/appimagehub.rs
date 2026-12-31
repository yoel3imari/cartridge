use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use crate::catalog::models::{AppImageHubFeed, AppImageHubFeedRaw, FeedItem};
use crate::error::{CartridgeError, Result};
use crate::util::xdg::XdgPaths;

pub const FEED_URL: &str = "https://appimage.github.io/feed.json";
pub const CACHE_TTL: Duration = Duration::from_secs(86400); // 24 hours

pub struct AppImageHubCatalog {
    xdg: XdgPaths,
}

impl Default for AppImageHubCatalog {
    fn default() -> Self {
        Self::new()
    }
}

impl AppImageHubCatalog {
    pub fn new() -> Self {
        Self {
            xdg: XdgPaths::new(),
        }
    }

    pub fn cache_file_path(&self) -> PathBuf {
        self.xdg.cache_dir().join("appimagehub_feed.json")
    }

    /// Load catalog from cache if valid, or download fresh copy
    pub async fn load_or_fetch(&self, force_refresh: bool) -> Result<AppImageHubFeed> {
        let cache_path = self.cache_file_path();

        if !force_refresh
            && cache_path.exists()
            && let Ok(metadata) = fs::metadata(&cache_path)
            && let Ok(modified) = metadata.modified()
            && let Ok(elapsed) = SystemTime::now().duration_since(modified)
            && elapsed < CACHE_TTL
            && let Ok(content) = fs::read_to_string(&cache_path)
            && let Ok(raw) = serde_json::from_str::<AppImageHubFeedRaw>(&content)
        {
            return Ok(AppImageHubFeed::from_raw(raw));
        }

        self.fetch_and_cache().await
    }

    /// Explicitly fetch fresh catalog and write to cache
    pub async fn fetch_and_cache(&self) -> Result<AppImageHubFeed> {
        self.xdg.ensure_dirs()?;
        let cache_path = self.cache_file_path();

        let client = reqwest::Client::builder()
            .user_agent("cartridge/0.1.0")
            .timeout(Duration::from_secs(30))
            .build()?;

        let response = crate::util::retry::send_with_retry(|| client.get(FEED_URL))
            .await
            .map_err(|e| e.into_catalog("Failed to download AppImageHub feed"))?;

        if !response.status().is_success() {
            return Err(CartridgeError::Catalog(format!(
                "Failed to fetch feed, HTTP status: {}",
                response.status()
            )));
        }

        let body = response.text().await.map_err(|e| {
            CartridgeError::Catalog(format!("Failed to read feed response body: {e}"))
        })?;

        // Cache the raw content to disk
        let _ = fs::write(&cache_path, &body);

        let raw: AppImageHubFeedRaw = serde_json::from_str(&body).map_err(|e| {
            CartridgeError::Catalog(format!("Failed to parse AppImageHub feed JSON: {e}"))
        })?;

        Ok(AppImageHubFeed::from_raw(raw))
    }

    /// Find an item by exact or normalized name
    pub async fn find_item(&self, name: &str) -> Result<Option<FeedItem>> {
        let feed = self.load_or_fetch(false).await?;
        let name_lower = name.to_lowercase();

        for item in feed.items {
            if let Some(ref item_name) = item.name
                && item_name.to_lowercase() == name_lower
            {
                return Ok(Some(item));
            }
        }

        Ok(None)
    }
}
