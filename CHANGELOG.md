# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.2.0] - 2026-12-31

### Added
- **Pre-install version check**: `cart install` now detects an existing installation, skips the download when it is already up to date, and updates in place when a newer version is available. Use `--force` to reinstall regardless.
- **`cart audit [app]`**: New read-only command that reports installed vs. latest versions for all installed applications (or a single app), using GitHub release tags for `gh:` sources and `Content-Length` checks for URL/AppImageHub sources.
- **Network retries**: Catalog feed fetches, GitHub API requests, and version HEAD checks retry transient failures (timeouts, 408/429/5xx) up to 3 times with exponential backoff.
- **Self-update (`cart self-update`)**: Downloads the matching release archive for the current architecture, verifies it against the release `SHA256SUMS`, and atomically replaces the installed `cart`/`cartridge` binaries.
- **Update notice**: Interactive invocations check for a newer Cartridge release at most once per day (cached in `~/.cache/cartridge/update_check.json`) and point to `cart self-update`. Disable with `CARTRIDGE_NO_UPDATE_CHECK=1`.

### Fixed
- **Update backup ordering**: Updates now download to a staging file before moving the previous binary aside, so releases that reuse the same asset filename no longer overwrite the backup and fail re-integration.

## [0.1.0] - 2026-10-07

### Added
- **Iconic Rebranding to Cartridge**: Clean, distro-adoptable identity (`cart` and `cartridge` binaries) embodying the plug-and-play cartridge metaphor.
- **Automated Migration Engine**: Seamless backward compatibility that automatically detects and migrates legacy installations without downtime or data loss.
- **Global Catalog Search**: Integrated with AppImageHub (~3,000 community applications) with automatic background caching and fuzzy matching.
- **Direct GitHub Releases Support**: Resolve and install AppImages directly using `owner/repo` identifiers (e.g. `cart install neovim/neovim`).
- **Direct URL & Local File Support**: Install from direct HTTPS URLs or integrate existing local `.AppImage` files.
- **Native FreeDesktop Integration**:
  - Non-destructive SquashFS inspection via `unsquashfs -offset` without executing untrusted code.
  - Automatic extraction and installation of 256x256 and scalable SVG icons into `~/.local/share/icons/hicolor/`.
  - Automatic generation and mutation of `.desktop` entry files complying strictly with the FreeDesktop specification (unquoted `TryExec`).
  - Automatic `$PATH` symlink creation in `~/.local/bin/`.
  - Background database refresh via `update-desktop-database` and `gtk-update-icon-cache`.
- **Application State Tracking**: JSON registry in `~/.local/share/cartridge/installed.json` tracking installed apps, sizes, SHA-256 hashes, and paths.
- **Atomic Updates & Instant Rollback**: Replace binaries atomically while retaining previous versions for instant one-command rollback (`cart rollback <app>`).
- **Bubblewrap Sandboxing**: Optional isolated container execution via `cart run --sandbox <app>` with read-only root, isolated tmpfs, and optional network disabling.
- **Clean Uninstallation**: Zero-residue removal of binaries, symlinks, desktop files, and icons (`cart remove <app>`).
- **Shell Autocompletions**: Built-in autocompletion generator for `bash`, `zsh`, `fish`, `elvish`, and `powershell` (`cart completions <shell>`).
- **Packaging & Distro Readiness**:
  - Multi-target Makefile supporting `install`, `uninstall`, and completion generation.
  - Arch Linux AUR `PKGBUILD` for `cartridge-bin`.
  - Cross-compilation CI/CD matrix for `x86_64` and `aarch64` (GNU and MUSL).
  - Standalone `install.sh` installation script.
