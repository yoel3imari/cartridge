use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};

use crate::catalog::github::GitHubClient;
use crate::catalog::models::{GitHubRelease, GitHubReleaseAsset};
use crate::downloader::Downloader;
use crate::error::{CartridgeError, Result};
use crate::util::arch::current_arch;
use crate::util::xdg::XdgPaths;

/// GitHub repository that publishes cartridge releases.
pub const REPO: &str = "yoel3imari/cartridge";

/// Version compiled into this binary.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// How long a cached update check result is considered fresh.
pub const CHECK_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Cap on the automatic update check so it never noticeably delays a command.
const CHECK_TIMEOUT: Duration = Duration::from_secs(2);

/// Environment variable that disables the automatic update check.
pub const NO_UPDATE_CHECK_ENV: &str = "CARTRIDGE_NO_UPDATE_CHECK";

fn normalize_version(version: &str) -> &str {
    let trimmed = version.trim();
    trimmed.strip_prefix(['v', 'V']).unwrap_or(trimmed)
}

/// Parse a release tag (with or without a leading `v`) as semver.
pub fn parse_version(version: &str) -> Option<semver::Version> {
    semver::Version::parse(normalize_version(version)).ok()
}

/// True when `latest` is a strictly newer release than `current`.
pub fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(latest), Some(current)) => latest > current,
        _ => normalize_version(latest) != normalize_version(current),
    }
}

/// Pick the release archive matching the running architecture.
///
/// Static musl builds are preferred (matching `install.sh`), with a fallback
/// to any archive for the same architecture.
pub fn select_release_asset<'a>(
    release: &'a GitHubRelease,
    target: &str,
) -> Option<&'a GitHubReleaseAsset> {
    let suffix = format!("-{target}.tar.gz");
    if let Some(asset) = release
        .assets
        .iter()
        .find(|a| a.name.starts_with("cartridge-") && a.name.ends_with(&suffix))
    {
        return Some(asset);
    }

    let arch = target.split('-').next().unwrap_or(target);
    release.assets.iter().find(|a| {
        a.name.starts_with("cartridge-") && a.name.ends_with(".tar.gz") && a.name.contains(arch)
    })
}

/// Extract the expected hash for `file_name` from a `SHA256SUMS` file.
pub fn expected_sha256(sha256sums: &str, file_name: &str) -> Option<String> {
    sha256sums.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next()?.trim_start_matches('*');
        (name == file_name).then(|| hash.to_string())
    })
}

fn release_target() -> &'static str {
    match current_arch() {
        "x86_64" => "x86_64-unknown-linux-musl",
        "aarch64" => "aarch64-unknown-linux-musl",
        other => other,
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UpdateCheckCache {
    checked_at: u64,
    latest_version: Option<String>,
}

/// Minimal response shape for the lightweight update check.
#[derive(Debug, Deserialize)]
struct LatestTagResponse {
    tag_name: String,
}

pub struct SelfUpdater {
    xdg: XdgPaths,
    downloader: Downloader,
}

impl SelfUpdater {
    pub fn new() -> Self {
        Self {
            xdg: XdgPaths::new(),
            downloader: Downloader::new(),
        }
    }

    fn cache_path(&self) -> PathBuf {
        self.xdg.cache_dir().join("update_check.json")
    }

    /// Print a one-line notice to stderr when a newer cartridge release exists.
    ///
    /// Uses a 24-hour cached result; network checks only happen once per TTL,
    /// are capped at [`CHECK_TIMEOUT`], and are skipped for non-interactive
    /// invocations (no TTY on stderr) or when [`NO_UPDATE_CHECK_ENV`] is set.
    pub async fn notify_if_outdated(&self) {
        if std::env::var_os(NO_UPDATE_CHECK_ENV).is_some() {
            return;
        }
        if !std::io::stderr().is_terminal() {
            return;
        }

        if let Some(latest) = self.latest_available().await
            && is_newer(&latest, CURRENT_VERSION)
        {
            eprintln!(
                "💡 A new version of cart is available: {CURRENT_VERSION} -> {latest}. Run 'cart self-update' to upgrade."
            );
        }
    }

    /// Return the latest known version, refreshing the cache when stale.
    async fn latest_available(&self) -> Option<String> {
        let cache_path = self.cache_path();
        let cached = fs::read_to_string(&cache_path)
            .ok()
            .and_then(|content| serde_json::from_str::<UpdateCheckCache>(&content).ok());
        let now = unix_now();

        if let Some(ref cache) = cached
            && now.saturating_sub(cache.checked_at) < CHECK_TTL.as_secs()
        {
            return cache.latest_version.clone();
        }

        let fresh = self.quick_latest_version().await;
        let latest = fresh
            .clone()
            .or_else(|| cached.and_then(|c| c.latest_version));

        // Record the attempt even on failure so offline machines do not pay
        // the timeout on every command.
        let cache = UpdateCheckCache {
            checked_at: now,
            latest_version: fresh.or(latest.clone()),
        };
        if let Some(parent) = cache_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(&cache) {
            let _ = fs::write(&cache_path, json);
        }

        latest
    }

    /// Single-attempt, short-timeout query of the latest release tag.
    async fn quick_latest_version(&self) -> Option<String> {
        let client = reqwest::Client::builder()
            .user_agent(format!("cartridge/{CURRENT_VERSION}"))
            .timeout(CHECK_TIMEOUT)
            .build()
            .ok()?;

        let mut request = client.get(format!(
            "https://api.github.com/repos/{REPO}/releases/latest"
        ));
        if let Ok(token) = std::env::var("GITHUB_TOKEN")
            && !token.trim().is_empty()
        {
            request = request.header("Authorization", format!("Bearer {}", token.trim()));
        }

        let response = request.send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        let parsed: LatestTagResponse = response.json().await.ok()?;
        Some(parsed.tag_name)
    }

    /// Download and install the latest cartridge release over the current binary.
    pub async fn self_update(&self) -> Result<()> {
        let github = GitHubClient::new();
        println!("🔍 Checking for cartridge updates (current: v{CURRENT_VERSION})...");
        let release = github.get_latest_release(REPO).await?;

        if !is_newer(&release.tag_name, CURRENT_VERSION) {
            println!("✅ cartridge is already up to date (v{CURRENT_VERSION}).");
            return Ok(());
        }

        let target = release_target();
        let asset = select_release_asset(&release, target).ok_or_else(|| {
            CartridgeError::Update(format!(
                "No release asset found for target '{target}' in {}",
                release.tag_name
            ))
        })?;

        println!(
            "⬆️  Updating cartridge {} -> {}...",
            CURRENT_VERSION, release.tag_name
        );

        let temp_dir = tempfile::tempdir()?;
        let archive_path = temp_dir.path().join(&asset.name);
        let (_, sha256) = self
            .downloader
            .download_file(&asset.browser_download_url, &archive_path, "cartridge")
            .await?;

        self.verify_checksum(&release, &asset.name, &sha256, temp_dir.path())
            .await?;

        let extract_dir = temp_dir.path().join("extract");
        fs::create_dir_all(&extract_dir)?;
        extract_archive(&archive_path, &extract_dir)?;

        let new_cart = find_binary(&extract_dir, "cart").ok_or_else(|| {
            CartridgeError::Update(format!(
                "Release archive {} does not contain a 'cart' binary",
                asset.name
            ))
        })?;
        let new_cartridge = find_binary(&extract_dir, "cartridge");

        let current_exe = std::env::current_exe()?
            .canonicalize()
            .unwrap_or_else(|_| std::env::current_exe().unwrap_or_default());

        // Replace the running binary and any sibling alias installed next to it.
        replace_binary(&current_exe, &new_cart)?;
        if let Some(dir) = current_exe.parent() {
            for (name, source) in [
                ("cart", &new_cart),
                ("cartridge", new_cartridge.as_ref().unwrap_or(&new_cart)),
            ] {
                let sibling = dir.join(name);
                if sibling != current_exe && sibling.exists() && !sibling.is_symlink() {
                    replace_binary(&sibling, source)?;
                }
            }
        }

        // Refresh the cached update check so we do not immediately re-notify.
        let cache_path = self.cache_path();
        let cache = UpdateCheckCache {
            checked_at: unix_now(),
            latest_version: Some(release.tag_name.clone()),
        };
        if let Some(parent) = cache_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(&cache) {
            let _ = fs::write(&cache_path, json);
        }

        println!(
            "✨ Updated cartridge to {}! Run 'cart --version' in a new shell to confirm.",
            release.tag_name
        );
        Ok(())
    }

    async fn verify_checksum(
        &self,
        release: &GitHubRelease,
        asset_name: &str,
        actual_sha256: &str,
        dir: &Path,
    ) -> Result<()> {
        let Some(sums_asset) = release.assets.iter().find(|a| a.name == "SHA256SUMS") else {
            println!("⚠️  Release has no SHA256SUMS asset; skipping checksum verification.");
            return Ok(());
        };

        let sums_path = dir.join("SHA256SUMS");
        self.downloader
            .download_file(&sums_asset.browser_download_url, &sums_path, "SHA256SUMS")
            .await?;
        let sums = fs::read_to_string(&sums_path)?;

        match expected_sha256(&sums, asset_name) {
            Some(expected) if expected.eq_ignore_ascii_case(actual_sha256) => {
                println!("🔐 Checksum verified.");
                Ok(())
            }
            Some(expected) => Err(CartridgeError::Update(format!(
                "Checksum mismatch for {asset_name} (expected {expected}, got {actual_sha256})"
            ))),
            None => {
                println!("⚠️  No checksum entry found for {asset_name}; skipping verification.");
                Ok(())
            }
        }
    }
}

impl Default for SelfUpdater {
    fn default() -> Self {
        Self::new()
    }
}

fn extract_archive(archive: &Path, dest: &Path) -> Result<()> {
    let file = fs::File::open(archive)?;
    let decoder = GzDecoder::new(file);
    let mut tar = tar::Archive::new(decoder);
    tar.unpack(dest)
        .map_err(|e| CartridgeError::Update(format!("Failed to extract release archive: {e}")))?;
    Ok(())
}

fn find_binary(root: &Path, name: &str) -> Option<PathBuf> {
    walkdir::WalkDir::new(root)
        .into_iter()
        .filter_map(|entry| entry.ok())
        .find(|entry| entry.file_type().is_file() && entry.file_name() == name)
        .map(|entry| entry.into_path())
}

fn replace_binary(dest: &Path, source: &Path) -> Result<()> {
    let parent = dest.parent().ok_or_else(|| {
        CartridgeError::Update(format!("Cannot determine directory of {}", dest.display()))
    })?;
    let file_name = dest.file_name().and_then(|n| n.to_str()).unwrap_or("cart");
    let staging = parent.join(format!(".{file_name}.new"));

    let permission_hint = format!(
        "Failed to update {}: {{}}. If cartridge is installed in a system directory, re-run with elevated permissions (e.g. sudo) or re-run install.sh.",
        dest.display()
    );

    fs::copy(source, &staging)
        .map_err(|e| CartridgeError::Update(permission_hint.replace("{}", &e.to_string())))?;
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o755))?;
    }
    if let Err(e) = fs::rename(&staging, dest) {
        let _ = fs::remove_file(&staging);
        return Err(CartridgeError::Update(
            permission_hint.replace("{}", &e.to_string()),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release_with_assets(names: &[&str]) -> GitHubRelease {
        GitHubRelease {
            tag_name: "v2.0.0".to_string(),
            name: None,
            draft: false,
            prerelease: false,
            assets: names
                .iter()
                .map(|name| GitHubReleaseAsset {
                    name: name.to_string(),
                    browser_download_url: format!("https://example.com/{name}"),
                    size: 1,
                })
                .collect(),
            body: None,
        }
    }

    #[test]
    fn version_comparison() {
        assert!(is_newer("v0.2.0", "0.1.0"));
        assert!(is_newer("0.2.0", "0.1.9"));
        assert!(is_newer("1.0.0", "0.9.9"));
        assert!(!is_newer("v0.1.0", "0.1.0"));
        assert!(!is_newer("0.1.0", "0.2.0"));
        assert!(!is_newer("v1.0.0", "1.0.0"));
        // Pre-releases do not count as newer than the matching stable version.
        assert!(!is_newer("v1.0.0-rc.1", "1.0.0"));
        assert!(is_newer("v1.0.0", "1.0.0-rc.1"));
    }

    #[test]
    fn selects_musl_asset_for_arch() {
        let release = release_with_assets(&[
            "cartridge-v2.0.0-x86_64-unknown-linux-gnu.tar.gz",
            "cartridge-v2.0.0-x86_64-unknown-linux-musl.tar.gz",
            "cartridge-v2.0.0-aarch64-unknown-linux-gnu.tar.gz",
            "cartridge-v2.0.0-aarch64-unknown-linux-musl.tar.gz",
            "SHA256SUMS",
        ]);

        let picked = select_release_asset(&release, "aarch64-unknown-linux-musl").unwrap();
        assert_eq!(
            picked.name,
            "cartridge-v2.0.0-aarch64-unknown-linux-musl.tar.gz"
        );

        let picked = select_release_asset(&release, "x86_64-unknown-linux-gnu").unwrap();
        assert_eq!(
            picked.name,
            "cartridge-v2.0.0-x86_64-unknown-linux-gnu.tar.gz"
        );

        let fallback = select_release_asset(&release, "x86_64-unknown-linux-unknown").unwrap();
        assert!(fallback.name.contains("x86_64"));

        assert!(select_release_asset(&release, "riscv64-unknown-linux-musl").is_none());
    }

    #[test]
    fn parses_sha256sums() {
        let sums = "\
aaaa1111  cartridge-v2.0.0-x86_64-unknown-linux-musl.tar.gz
bbbb2222 *cartridge-v2.0.0-aarch64-unknown-linux-musl.tar.gz
";
        assert_eq!(
            expected_sha256(sums, "cartridge-v2.0.0-x86_64-unknown-linux-musl.tar.gz").as_deref(),
            Some("aaaa1111")
        );
        assert_eq!(
            expected_sha256(sums, "cartridge-v2.0.0-aarch64-unknown-linux-musl.tar.gz").as_deref(),
            Some("bbbb2222")
        );
        assert_eq!(expected_sha256(sums, "missing.tar.gz"), None);
    }

    #[test]
    fn extracts_archive_and_finds_binaries() {
        use flate2::Compression;
        use flate2::write::GzEncoder;

        let temp = tempfile::tempdir().unwrap();
        let archive_path = temp.path().join("release.tar.gz");

        {
            let file = fs::File::create(&archive_path).unwrap();
            let encoder = GzEncoder::new(file, Compression::default());
            let mut builder = tar::Builder::new(encoder);

            for name in ["cart", "cartridge"] {
                let mut header = tar::Header::new_gnu();
                header.set_size(4);
                header.set_mode(0o755);
                header.set_cksum();
                builder
                    .append_data(
                        &mut header,
                        format!("cartridge-v2/pkg/{name}"),
                        &b"test"[..],
                    )
                    .unwrap();
            }
            builder.into_inner().unwrap().finish().unwrap();
        }

        let dest = temp.path().join("extract");
        fs::create_dir_all(&dest).unwrap();
        extract_archive(&archive_path, &dest).unwrap();

        assert!(find_binary(&dest, "cart").is_some());
        assert!(find_binary(&dest, "cartridge").is_some());
        assert!(find_binary(&dest, "missing").is_none());
    }
}
