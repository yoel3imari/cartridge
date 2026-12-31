pub mod state;

use std::fs;
use std::path::{Path, PathBuf};

use comfy_table::modifiers::UTF8_ROUND_CORNERS;
use comfy_table::presets::UTF8_FULL;
use comfy_table::{Cell, Color, Table};
use futures_util::StreamExt;

use crate::catalog::{SearchService, clean_app_name, sanitize_id};
use crate::downloader::Downloader;
use crate::error::{CartridgeError, Result};
use crate::extractor::AppImageExtractor;
use crate::integrator::Integrator;
use crate::manager::state::{InstalledApp, StateStore, now_iso};
use crate::util::xdg::XdgPaths;

/// Result of comparing an installed application against its upstream source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionCheck {
    /// Installed version matches the latest upstream version.
    UpToDate { latest: String },
    /// A newer upstream version exists.
    UpdateAvailable { latest: String },
    /// No newer version could be determined (e.g. local install).
    Unknown { reason: String },
    /// The upstream check itself failed (network, API, ...).
    Error(String),
}

/// Strip whitespace and a single leading `v`/`V` so `v1.0` and `1.0` compare equal.
fn normalize_version(version: &str) -> &str {
    let trimmed = version.trim();
    trimmed.strip_prefix(['v', 'V']).unwrap_or(trimmed)
}

fn compare_versions(current: &str, latest: &str) -> VersionCheck {
    let latest = latest.trim().to_string();
    if normalize_version(current) == normalize_version(&latest) {
        VersionCheck::UpToDate { latest }
    } else {
        VersionCheck::UpdateAvailable { latest }
    }
}

fn compare_sizes(installed_size: u64, remote_size: Option<u64>) -> VersionCheck {
    match remote_size {
        Some(size) if size == installed_size => VersionCheck::UpToDate {
            latest: format_size(size),
        },
        Some(size) => VersionCheck::UpdateAvailable {
            latest: format_size(size),
        },
        None => VersionCheck::Unknown {
            reason: "server did not report Content-Length".to_string(),
        },
    }
}

fn format_size(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
}

/// Undo a half-completed replacement: drop the new binary and move the backup
/// back to its original location.
fn restore_previous_binary(
    new_binary: &Path,
    previous: Option<&InstalledApp>,
    backup: Option<&Path>,
) {
    let _ = fs::remove_file(new_binary);
    if let (Some(prev), Some(backup)) = (previous, backup) {
        let _ = fs::rename(backup, &prev.binary_path);
    }
}

pub struct AppManager {
    xdg: XdgPaths,
    state: StateStore,
    downloader: Downloader,
    integrator: Integrator,
    search_service: SearchService,
}

impl AppManager {
    pub fn new() -> Self {
        let xdg = XdgPaths::new();
        let _ = xdg.migrate_legacy_data_if_needed();
        Self {
            xdg,
            state: StateStore::new(),
            downloader: Downloader::new(),
            integrator: Integrator::new(),
            search_service: SearchService::new(),
        }
    }

    /// Install an application from catalog name, GitHub repo, or URL.
    ///
    /// If the application is already installed, its version is checked against
    /// upstream first: up-to-date installs are skipped, older ones are updated
    /// in place. Pass `force` to reinstall regardless.
    pub async fn install(
        &self,
        target: &str,
        custom_id: Option<&str>,
        force: bool,
    ) -> Result<InstalledApp> {
        self.xdg.ensure_dirs()?;

        // Case 0: Local file path on disk
        let expanded_path = if let Some(stripped) = target.strip_prefix("~/") {
            self.xdg.home_dir.join(stripped)
        } else {
            PathBuf::from(target)
        };

        if expanded_path.exists() || target.to_lowercase().ends_with(".appimage") {
            if expanded_path.exists() {
                return self.integrate_local_file(&expanded_path, custom_id);
            } else {
                return Err(CartridgeError::NotFound(format!(
                    "Local file '{}' not found.",
                    target
                )));
            }
        }

        // Case 1: Direct HTTP URL
        if target.starts_with("http://") || target.starts_with("https://") {
            let file_name = target
                .split('?')
                .next()
                .unwrap_or(target)
                .split('/')
                .next_back()
                .unwrap_or("app.AppImage");

            let app_name = clean_app_name(file_name);
            let app_id = custom_id
                .map(|s| s.to_string())
                .unwrap_or_else(|| sanitize_id(&app_name));

            if !force && let Some(existing) = self.state.get_app(&app_id)? {
                let check = self.check_url_for_existing(&existing, target).await;
                if let Some(skip) = self.handle_existing_install(existing, check)? {
                    return Ok(skip);
                }
            }

            return self
                .download_and_install_file(target, &app_id, &app_name, "unknown", target, file_name)
                .await;
        }

        // Case 2: GitHub owner/repo
        if target.contains('/') && !target.starts_with('.') {
            let (release, asset) = self
                .search_service
                .github()
                .resolve_appimage(target)
                .await?;
            let app_id = custom_id
                .map(|s| s.to_string())
                .unwrap_or_else(|| sanitize_id(target.split('/').next_back().unwrap_or(target)));

            let app_name = target.split('/').next_back().unwrap_or(target);
            let version = release.tag_name;
            let source = format!("gh:{}", target);

            if !force && let Some(existing) = self.state.get_app(&app_id)? {
                let check = compare_versions(&existing.version, &version);
                if let Some(skip) = self.handle_existing_install(existing, check)? {
                    return Ok(skip);
                }
            }

            return self
                .download_and_install_file(
                    &asset.browser_download_url,
                    &app_id,
                    app_name,
                    &version,
                    &source,
                    &asset.name,
                )
                .await;
        }

        // Case 3: Search catalog for matching app
        let results = self.search_service.search(target, None, 5, false).await?;
        if results.is_empty() {
            return Err(CartridgeError::NotFound(format!(
                "No AppImage found for query '{}'. Try 'cart search <query>' or specify a GitHub repo 'owner/repo'.",
                target
            )));
        }

        let best = &results[0];
        let app_id = custom_id
            .map(|s| s.to_string())
            .unwrap_or_else(|| best.id.clone());

        // Resolve download source once; fall back to the raw link if GitHub
        // resolution fails (mirrors the previous silent fallthrough).
        let resolved_gh = match best.github_repo {
            Some(ref gh_repo) => self
                .search_service
                .github()
                .resolve_appimage(gh_repo)
                .await
                .ok(),
            None => None,
        };

        if !force && let Some(existing) = self.state.get_app(&app_id)? {
            let check = if let Some((ref release, _)) = resolved_gh {
                compare_versions(&existing.version, &release.tag_name)
            } else if let Some(ref dl_url) = best.download_url {
                self.check_url_for_existing(&existing, dl_url).await
            } else {
                VersionCheck::Unknown {
                    reason: "no download source resolved".to_string(),
                }
            };
            if let Some(skip) = self.handle_existing_install(existing, check)? {
                return Ok(skip);
            }
        }

        // Resolve download source
        if let Some((release, asset)) = resolved_gh {
            let gh_repo = best.github_repo.as_deref().unwrap_or_default();
            let source = format!("gh:{}", gh_repo);
            return self
                .download_and_install_file(
                    &asset.browser_download_url,
                    &app_id,
                    &best.name,
                    &release.tag_name,
                    &source,
                    &asset.name,
                )
                .await;
        }

        if let Some(ref dl_url) = best.download_url {
            let file_name = format!("{}.AppImage", app_id);
            return self
                .download_and_install_file(
                    dl_url,
                    &app_id,
                    &best.name,
                    "latest",
                    "AppImageHub",
                    &file_name,
                )
                .await;
        }

        Err(CartridgeError::Install(format!(
            "Could not resolve a direct download asset for '{}'.",
            best.name
        )))
    }

    /// Decide what to do when an install target is already registered.
    ///
    /// Returns `Ok(Some(existing))` when the caller should stop (up to date or
    /// unverifiable), `Ok(None)` when an in-place update should proceed.
    fn handle_existing_install(
        &self,
        existing: InstalledApp,
        check: VersionCheck,
    ) -> Result<Option<InstalledApp>> {
        match check {
            VersionCheck::UpdateAvailable { latest } => {
                println!(
                    "⬆️  Newer version available for {} ({} -> {}), updating...",
                    existing.name, existing.version, latest
                );
                Ok(None)
            }
            VersionCheck::UpToDate { latest } => {
                println!(
                    "✅ {} is already installed (v{}) and up to date.",
                    existing.name, latest
                );
                println!(
                    "💡 Use 'cart install {} --force' to reinstall.",
                    existing.id
                );
                Ok(Some(existing))
            }
            VersionCheck::Unknown { reason } => {
                println!(
                    "ℹ️  {} is already installed, but a newer version could not be verified ({}).",
                    existing.name, reason
                );
                println!(
                    "💡 Use 'cart install {} --force' to reinstall.",
                    existing.id
                );
                Ok(Some(existing))
            }
            VersionCheck::Error(err) => {
                println!(
                    "⚠️  {} is already installed, but checking for a newer version failed: {}.",
                    existing.name, err
                );
                println!(
                    "💡 Use 'cart install {} --force' to reinstall.",
                    existing.id
                );
                Ok(Some(existing))
            }
        }
    }

    /// Check an already-installed app against an explicit download URL using
    /// its advertised Content-Length.
    async fn check_url_for_existing(&self, existing: &InstalledApp, url: &str) -> VersionCheck {
        match self.downloader.head_content_length(url).await {
            Ok(remote) => compare_sizes(existing.file_size, remote),
            Err(e) => VersionCheck::Error(e.to_string()),
        }
    }

    /// Compare an installed application against its upstream source.
    pub async fn check_for_update(&self, app: &InstalledApp) -> VersionCheck {
        if let Some(repo) = app.source.strip_prefix("gh:") {
            return match self.search_service.github().get_latest_release(repo).await {
                Ok(release) => compare_versions(&app.version, &release.tag_name),
                Err(e) => VersionCheck::Error(e.to_string()),
            };
        }

        if app.source.starts_with("local:") {
            return VersionCheck::Unknown {
                reason: "local installation".to_string(),
            };
        }

        match self.resolve_check_url(app).await {
            Some(url) => match self.downloader.head_content_length(&url).await {
                Ok(remote) => compare_sizes(app.file_size, remote),
                Err(e) => VersionCheck::Error(e.to_string()),
            },
            None => VersionCheck::Unknown {
                reason: "no download URL recorded".to_string(),
            },
        }
    }

    /// Find the upstream URL to check an installed app against.
    async fn resolve_check_url(&self, app: &InstalledApp) -> Option<String> {
        if let Some(url) = app.download_url.clone() {
            return Some(url);
        }

        // Older direct-URL installs stored the URL as their source.
        if app.source.starts_with("http://") || app.source.starts_with("https://") {
            return Some(app.source.clone());
        }

        // Legacy AppImageHub entries did not record the URL; look it up again.
        match self.search_service.appimagehub().find_item(&app.name).await {
            Ok(Some(item)) => item
                .get_links()
                .into_iter()
                .find(|l| l.link_type.as_deref() == Some("Download"))
                .and_then(|l| l.url),
            _ => None,
        }
    }

    /// Internal routine: download, extract, integrate, save state.
    async fn download_and_install_file(
        &self,
        url: &str,
        app_id: &str,
        app_name: &str,
        version: &str,
        source: &str,
        file_name: &str,
    ) -> Result<InstalledApp> {
        let (installed_app, replaced_existing) = self
            .fetch_integrate_and_register(url, app_id, app_name, version, source, file_name)
            .await?;

        if replaced_existing {
            println!(
                "✨ Updated {} to v{}! Run it with: {}",
                app_name, version, app_id
            );
        } else {
            println!(
                "✨ Successfully installed {} v{}! Run it with: {}",
                app_name, version, app_id
            );
            self.print_post_install_hints(app_id);
        }

        Ok(installed_app)
    }

    /// Download into a staging path, safely swap it into place (backing up any
    /// previous binary for rollback), integrate, and register the new state.
    ///
    /// Returns the installed app and whether a previous installation was
    /// replaced.
    async fn fetch_integrate_and_register(
        &self,
        url: &str,
        app_id: &str,
        app_name: &str,
        version: &str,
        source: &str,
        file_name: &str,
    ) -> Result<(InstalledApp, bool)> {
        let app_dir = self.xdg.apps_dir().join(app_id);
        fs::create_dir_all(&app_dir)?;

        let final_binary = app_dir.join(file_name);
        let temp_binary = app_dir.join(format!("{file_name}.new"));
        println!("⬇️  Downloading {} ({})...", app_name, version);

        let download_result = self
            .downloader
            .download_file(url, &temp_binary, app_name)
            .await;
        let (bytes_downloaded, sha256) = match download_result {
            Ok(result) => result,
            Err(e) => {
                // Never touch the existing install if the download failed.
                let _ = fs::remove_file(format!("{}.part", temp_binary.display()));
                let _ = fs::remove_file(&temp_binary);
                return Err(e);
            }
        };

        let previous = self.state.get_app(app_id).ok().flatten();

        // Move the previous binary aside *before* the new one takes its path,
        // so an asset that keeps the same file name across releases is not
        // clobbered before it can be backed up.
        let backup = match previous.as_ref() {
            Some(prev) if prev.binary_path.exists() => {
                let backup_name = format!(
                    "{}.old",
                    prev.binary_path
                        .file_name()
                        .and_then(|f| f.to_str())
                        .unwrap_or("app.AppImage")
                );
                let backup_path = app_dir.join(backup_name);
                fs::rename(&prev.binary_path, &backup_path)?;
                Some(backup_path)
            }
            _ => None,
        };

        if final_binary.exists() {
            let _ = fs::remove_file(&final_binary);
        }
        fs::rename(&temp_binary, &final_binary)?;

        println!("📦 Extracting metadata & desktop assets...");
        let extracted = match AppImageExtractor::extract_metadata(&final_binary) {
            Ok(extracted) => extracted,
            Err(e) => {
                restore_previous_binary(&final_binary, previous.as_ref(), backup.as_deref());
                return Err(e);
            }
        };

        println!("🔗 Integrating desktop entry, icons, and command symlink...");
        let integration =
            match self
                .integrator
                .integrate(app_id, app_name, &final_binary, &extracted, &[], None)
            {
                Ok(integration) => integration,
                Err(e) => {
                    restore_previous_binary(&final_binary, previous.as_ref(), backup.as_deref());
                    return Err(e);
                }
            };

        let installed_at = previous
            .as_ref()
            .map(|p| p.installed_at.clone())
            .unwrap_or_else(now_iso);
        let replaced_existing = previous.is_some();

        let installed_app = InstalledApp {
            id: app_id.to_string(),
            name: app_name.to_string(),
            version: version.to_string(),
            source: source.to_string(),
            download_url: Some(url.to_string()),
            binary_path: final_binary,
            backup_binary_path: backup,
            desktop_file: Some(integration.desktop_file),
            icon_paths: integration.icon_paths,
            symlink_path: Some(integration.symlink_path),
            installed_at,
            sha256: Some(sha256),
            file_size: bytes_downloaded,
        };

        self.state.register_app(installed_app.clone())?;
        Ok((installed_app, replaced_existing))
    }

    fn print_post_install_hints(&self, app_id: &str) {
        if !crate::util::desktop::is_in_path(&self.xdg.bin_dir()) {
            println!(
                "💡 Tip: {} is not in your $PATH. Add it to ~/.bashrc or ~/.zshrc to run '{}' from anywhere.",
                self.xdg.bin_dir().display(),
                app_id
            );
        }
        if !crate::util::fuse::is_fuse_available() {
            let distro = crate::util::fuse::DistroInfo::detect();
            println!(
                "💡 Tip: libfuse2 not detected. Install '{}' for faster native AppImage startup.",
                distro.recommended_fuse_package()
            );
        }
    }

    /// Integrate a local existing AppImage into the system
    pub fn integrate_local_file(
        &self,
        local_path: &Path,
        custom_id: Option<&str>,
    ) -> Result<InstalledApp> {
        if !local_path.exists() {
            return Err(CartridgeError::NotFound(format!(
                "File does not exist: {}",
                local_path.display()
            )));
        }

        let file_name = local_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("app.AppImage");

        // Extract metadata first to discover real application name and icons
        let extracted = AppImageExtractor::extract_metadata(local_path)?;
        let discovered_name = extracted.desktop_content.as_deref().and_then(
            crate::integrator::desktop_file::DesktopEntryMutator::extract_name_from_desktop,
        );

        let fallback_name = clean_app_name(file_name);
        let app_name = discovered_name.unwrap_or(fallback_name);

        let app_id = custom_id
            .map(|s| s.to_string())
            .unwrap_or_else(|| sanitize_id(&app_name));

        let app_dir = self.xdg.apps_dir().join(&app_id);
        fs::create_dir_all(&app_dir)?;

        let target_binary = app_dir.join(file_name);
        fs::copy(local_path, &target_binary)?;

        let metadata = fs::metadata(&target_binary)?;
        let file_size = metadata.len();

        let integration =
            self.integrator
                .integrate(&app_id, &app_name, &target_binary, &extracted, &[], None)?;

        let installed_app = InstalledApp {
            id: app_id.clone(),
            name: app_name.clone(),
            version: "local".to_string(),
            source: format!("local:{}", local_path.display()),
            download_url: None,
            binary_path: target_binary,
            backup_binary_path: None,
            desktop_file: Some(integration.desktop_file),
            icon_paths: integration.icon_paths,
            symlink_path: Some(integration.symlink_path),
            installed_at: now_iso(),
            sha256: None,
            file_size,
        };

        self.state.register_app(installed_app.clone())?;
        println!(
            "✨ Successfully integrated {}! Run it with: {}",
            app_name, app_id
        );
        self.print_post_install_hints(&app_id);

        Ok(installed_app)
    }

    /// List all installed applications
    pub fn list(&self) -> Result<()> {
        let apps = self.state.list_apps()?;
        if apps.is_empty() {
            println!(
                "No AppImages currently managed by cartridge. Install one using 'cart install <app>'!"
            );
            return Ok(());
        }

        let mut table = Table::new();
        table
            .load_preset(UTF8_FULL)
            .apply_modifier(UTF8_ROUND_CORNERS)
            .set_header(vec![
                Cell::new("ID").fg(Color::Cyan),
                Cell::new("Name").fg(Color::Cyan),
                Cell::new("Version").fg(Color::Cyan),
                Cell::new("Size").fg(Color::Cyan),
                Cell::new("Command").fg(Color::Cyan),
            ]);

        for app in apps {
            let size_mb = format!("{:.1} MB", app.file_size as f64 / (1024.0 * 1024.0));
            let cmd = app
                .symlink_path
                .as_ref()
                .and_then(|p| p.file_name())
                .and_then(|f| f.to_str())
                .unwrap_or(&app.id);

            table.add_row(vec![
                Cell::new(&app.id).fg(Color::Green),
                Cell::new(&app.name),
                Cell::new(&app.version).fg(Color::Yellow),
                Cell::new(size_mb),
                Cell::new(cmd).fg(Color::Cyan),
            ]);
        }

        println!("{table}");
        Ok(())
    }

    /// Show details for an installed or catalog application
    pub async fn info(&self, target: &str) -> Result<()> {
        // Check installed apps first
        if let Ok(Some(app)) = self.state.get_app(target) {
            println!("╭────────────────────────────────────────────────────────╮");
            println!("│ 📦 Application Information (Installed)                │");
            println!("╰────────────────────────────────────────────────────────╯");
            println!("  ID:          {}", app.id);
            println!("  Name:        {}", app.name);
            println!("  Version:     {}", app.version);
            println!(
                "  Size:        {:.1} MB",
                app.file_size as f64 / (1024.0 * 1024.0)
            );
            println!("  Source:      {}", app.source);
            println!("  Binary:      {}", app.binary_path.display());
            if let Some(ref symlink) = app.symlink_path {
                println!("  Symlink:     {}", symlink.display());
            }
            if let Some(ref desktop) = app.desktop_file {
                println!("  Desktop:     {}", desktop.display());
            }
            if let Some(ref backup) = app.backup_binary_path {
                println!("  Rollback:    {}", backup.display());
            }
            if let Some(ref sha) = app.sha256 {
                println!("  SHA256:      {}", sha);
            }
            println!("  Installed:   {}", app.installed_at);
            return Ok(());
        }

        // Search catalog
        let results = self.search_service.search(target, None, 1, false).await?;
        if let Some(best) = results.first() {
            println!("╭────────────────────────────────────────────────────────╮");
            println!("│ 🔍 Application Information (Catalog)                  │");
            println!("╰────────────────────────────────────────────────────────╯");
            println!("  Name:        {}", best.name);
            println!("  Description: {}", best.description);
            println!("  Categories:  {}", best.categories.join(", "));
            println!("  Source:      {}", best.source);
            if let Some(ref gh) = best.github_repo {
                println!("  GitHub:      https://github.com/{}", gh);
            }
            if let Some(ref dl) = best.download_url {
                println!("  Download:    {}", dl);
            }
            return Ok(());
        }

        Err(CartridgeError::NotFound(format!(
            "Application '{}' not found",
            target
        )))
    }

    /// Remove an installed application
    pub fn remove(&self, app_id: &str, purge: bool) -> Result<()> {
        let app = self.state.get_app(app_id)?.ok_or_else(|| {
            CartridgeError::NotFound(format!("Application '{}' is not installed", app_id))
        })?;

        println!("🗑️  Removing {}...", app.name);

        // Remove desktop integration
        self.integrator
            .unintegrate(&app.id, app.desktop_file.as_deref(), &app.icon_paths)?;

        // Remove app directory
        let app_dir = self.xdg.apps_dir().join(&app.id);
        if app_dir.exists() {
            let _ = fs::remove_dir_all(&app_dir);
        }

        // Unregister from state
        self.state.unregister_app(&app.id)?;

        if purge {
            let config_dir = self.xdg.config_home().join(&app.id);
            if config_dir.exists() {
                println!(
                    "🧹 Purging configuration directory: {}",
                    config_dir.display()
                );
                let _ = fs::remove_dir_all(config_dir);
            }
        }

        println!("✨ Successfully removed {}!", app.name);
        Ok(())
    }

    /// Update one or all installed applications
    pub async fn update(&self, app_id: Option<&str>) -> Result<()> {
        let apps_to_update = match app_id {
            Some(id) => {
                let app = self.state.get_app(id)?.ok_or_else(|| {
                    CartridgeError::NotFound(format!("Application '{}' is not installed", id))
                })?;
                vec![app]
            }
            None => self.state.list_apps()?,
        };

        if apps_to_update.is_empty() {
            println!("No applications installed to update.");
            return Ok(());
        }

        for app in apps_to_update {
            if !app.source.starts_with("gh:") {
                println!(
                    "ℹ️  Skipping '{}' (source '{}' does not support auto-update yet)",
                    app.name, app.source
                );
                continue;
            }

            let gh_repo = app.source.trim_start_matches("gh:");
            println!(
                "🔍 Checking updates for {} (current: {})...",
                app.name, app.version
            );

            match self.search_service.github().resolve_appimage(gh_repo).await {
                Ok((release, asset)) => {
                    if matches!(
                        compare_versions(&app.version, &release.tag_name),
                        VersionCheck::UpToDate { .. }
                    ) {
                        println!("✅ {} is already up to date ({})", app.name, app.version);
                        continue;
                    }

                    println!(
                        "⬆️  Updating {} from {} -> {}...",
                        app.name, app.version, release.tag_name
                    );

                    // Downloads to a staging file, backs up the old binary, then
                    // swaps atomically and re-integrates.
                    match self
                        .fetch_integrate_and_register(
                            &asset.browser_download_url,
                            &app.id,
                            &app.name,
                            &release.tag_name,
                            &app.source,
                            &asset.name,
                        )
                        .await
                    {
                        Ok((updated, _)) => {
                            println!("✨ Updated {} to {}!", updated.name, updated.version);
                        }
                        Err(e) => {
                            println!("⚠️  Failed to update {}: {}", app.name, e);
                        }
                    }
                }
                Err(e) => {
                    println!("⚠️  Failed to check update for {}: {}", app.name, e);
                }
            }
        }

        Ok(())
    }

    /// Check all installed applications (or a single one) for newer versions
    /// without modifying anything.
    pub async fn audit(&self, app_id: Option<&str>) -> Result<()> {
        let apps = match app_id {
            Some(id) => {
                let app = self.state.get_app(id)?.ok_or_else(|| {
                    CartridgeError::NotFound(format!("Application '{}' is not installed", id))
                })?;
                vec![app]
            }
            None => self.state.list_apps()?,
        };

        if apps.is_empty() {
            println!("No applications installed to audit.");
            return Ok(());
        }

        let mut checks: Vec<(InstalledApp, VersionCheck)> =
            futures_util::stream::iter(apps.into_iter().map(|app| async move {
                let check = self.check_for_update(&app).await;
                (app, check)
            }))
            .buffer_unordered(4)
            .collect()
            .await;
        checks.sort_by(|a, b| a.0.id.cmp(&b.0.id));

        let mut table = Table::new();
        table
            .load_preset(UTF8_FULL)
            .apply_modifier(UTF8_ROUND_CORNERS)
            .set_header(vec![
                Cell::new("ID").fg(Color::Cyan),
                Cell::new("Name").fg(Color::Cyan),
                Cell::new("Installed").fg(Color::Cyan),
                Cell::new("Latest").fg(Color::Cyan),
                Cell::new("Status").fg(Color::Cyan),
            ]);

        let mut updates = 0;
        for (app, check) in &checks {
            let (latest, status, color) = match check {
                VersionCheck::UpToDate { latest } => {
                    (latest.clone(), "up-to-date".to_string(), Color::Green)
                }
                VersionCheck::UpdateAvailable { latest } => {
                    updates += 1;
                    (
                        latest.clone(),
                        "update available".to_string(),
                        Color::Yellow,
                    )
                }
                VersionCheck::Unknown { reason } => (
                    "—".to_string(),
                    format!("unknown ({reason})"),
                    Color::DarkGrey,
                ),
                VersionCheck::Error(err) => ("—".to_string(), format!("error: {err}"), Color::Red),
            };

            table.add_row(vec![
                Cell::new(&app.id).fg(Color::Green),
                Cell::new(&app.name),
                Cell::new(&app.version).fg(Color::Yellow),
                Cell::new(latest),
                Cell::new(status).fg(color),
            ]);
        }

        println!("{table}");
        if updates == 0 {
            println!("✨ No updates available.");
        } else {
            println!(
                "⬆️  {} of {} applications have updates available. Run 'cart update --all' to apply.",
                updates,
                checks.len()
            );
        }

        Ok(())
    }

    /// Rollback an application to its previous version
    pub fn rollback(&self, app_id: &str) -> Result<()> {
        let mut app = self.state.get_app(app_id)?.ok_or_else(|| {
            CartridgeError::NotFound(format!("Application '{}' is not installed", app_id))
        })?;

        let backup_path = app.backup_binary_path.as_ref().ok_or_else(|| {
            CartridgeError::Other(format!(
                "No previous rollback version available for '{}'",
                app_id
            ))
        })?;

        if !backup_path.exists() {
            return Err(CartridgeError::Other(format!(
                "Rollback file not found at {}",
                backup_path.display()
            )));
        }

        println!("⏪ Rolling back {}...", app.name);

        let restored_name = backup_path
            .file_name()
            .and_then(|f| f.to_str())
            .unwrap_or("app.AppImage")
            .trim_end_matches(".old");

        let restored_binary = app.binary_path.parent().unwrap().join(restored_name);
        fs::rename(backup_path, &restored_binary)?;

        // Re-integrate restored binary
        let extracted = AppImageExtractor::extract_metadata(&restored_binary)?;
        let integration = self.integrator.integrate(
            &app.id,
            &app.name,
            &restored_binary,
            &extracted,
            &[],
            None,
        )?;

        app.binary_path = restored_binary;
        app.backup_binary_path = None;
        app.version = format!("{}-rollback", app.version);
        app.desktop_file = Some(integration.desktop_file);
        app.icon_paths = integration.icon_paths;
        app.symlink_path = Some(integration.symlink_path);

        self.state.register_app(app.clone())?;
        println!("✨ Successfully rolled back {}!", app.name);

        Ok(())
    }

    /// Clean broken symlinks, orphaned desktop files, and stale backups
    pub fn clean(&self) -> Result<()> {
        let bin_dir = self.xdg.bin_dir();
        let apps_dir = self.xdg.apps_dir();
        let legacy_apps_dir = self.xdg.legacy_data_dir().join("apps");
        let mut cleaned_items = 0;

        if bin_dir.exists() {
            for entry in fs::read_dir(&bin_dir)?.flatten() {
                let path = entry.path();
                if path.is_symlink()
                    && let Ok(target) = fs::read_link(&path)
                {
                    // Check if pointing to cartridge or legacy data directory and destination is gone
                    if (target.starts_with(&apps_dir) || target.starts_with(&legacy_apps_dir))
                        && !target.exists()
                    {
                        println!("🧹 Removing broken symlink: {}", path.display());
                        let _ = fs::remove_file(&path);
                        cleaned_items += 1;
                    }
                }
            }
        }

        println!(
            "✨ Cleanup complete! Removed {} orphaned items.",
            cleaned_items
        );
        Ok(())
    }

    /// Search across installed apps and remote catalog
    pub async fn search(
        &self,
        query: &str,
        limit: usize,
        force_refresh: bool,
    ) -> Result<Vec<crate::catalog::models::SearchResult>> {
        let installed = self.state.list_apps().unwrap_or_default();
        self.search_service
            .search(query, Some(&installed), limit, force_refresh)
            .await
    }

    pub fn state(&self) -> &StateStore {
        &self.state
    }

    pub fn search_service(&self) -> &SearchService {
        &self.search_service
    }
}

impl Default for AppManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_comparison_is_up_to_date() {
        assert_eq!(
            compare_versions("1.2.3", "1.2.3"),
            VersionCheck::UpToDate {
                latest: "1.2.3".to_string()
            }
        );
        assert_eq!(
            compare_versions("v1.2.3", "1.2.3"),
            VersionCheck::UpToDate {
                latest: "1.2.3".to_string()
            }
        );
        assert_eq!(
            compare_versions("1.2.3", "v1.2.3"),
            VersionCheck::UpToDate {
                latest: "v1.2.3".to_string()
            }
        );
    }

    #[test]
    fn version_comparison_detects_update() {
        assert_eq!(
            compare_versions("1.2.3", "1.3.0"),
            VersionCheck::UpdateAvailable {
                latest: "1.3.0".to_string()
            }
        );
        assert_eq!(
            compare_versions("v0.10.0", "v0.11.2"),
            VersionCheck::UpdateAvailable {
                latest: "v0.11.2".to_string()
            }
        );
    }

    #[test]
    fn size_comparison_handles_known_and_missing_lengths() {
        assert_eq!(
            compare_sizes(1024, Some(1024)),
            VersionCheck::UpToDate {
                latest: format_size(1024)
            }
        );
        assert_eq!(
            compare_sizes(1024, Some(2048)),
            VersionCheck::UpdateAvailable {
                latest: format_size(2048)
            }
        );
        assert!(matches!(
            compare_sizes(1024, None),
            VersionCheck::Unknown { .. }
        ));
    }
}
