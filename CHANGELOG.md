# Changelog

All notable changes to Ferrum Launcher are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.0] - 2026-12-31

Appearance update: the launcher now uses Minecraft's display fonts and pixel-art navigation
icons, with Noto Sans for all remaining text.

### Added

- Bundled fonts, embedded into the executable at build time:
  - **Minecraft Five Bold** for the Ferrum wordmark in the sidebar.
  - **Minecraft Ten** for the selected version title in the Play view.
  - **Noto Sans** (Regular, Medium, SemiBold, Bold) for every other piece of UI text.
    Licensed under the SIL Open Font License; see `ui/fonts/OFL.txt`.
- Pixel-art navigation icons for **Play**, **Install versions** and **Settings**
  (`ui/icons/nav_play.png`, `nav_download.png`, `nav_settings.png`), with the same icon
  slot in every nav button so the labels stay aligned.
- `CHANGELOG.md` and a short versioning section in the README.
- `build.rs` now emits `rerun-if-changed` directives for `ui/fonts/` and `ui/icons/` so
  changing a font or icon triggers a rebuild.

### Changed

- Navigation icons are drawn at their native pixel size with nearest-neighbour scaling
  (no blur) and fade to 70% opacity when their tab is not selected; the selected tab's
  icon is fully opaque.
- The log panel now uses Noto Sans like the rest of the UI (previously Cascadia Mono).
- Refreshed `assets/screenshot.png` to show the new appearance.

## [0.1.0] - 2026-12-30

Initial release.

### Added

- Rust + Slint desktop launcher for an existing Minecraft: Java Edition installation.
- Version list with manifest inheritance, rule evaluation and argument expansion; the
  selected version is launched with auto-detected bundled or installed Java.
- Version downloader: Mojang version manifest, client jar, libraries, natives and assets
  fetched over HTTPS and verified against SHA-1; optional latest stable Fabric loader.
- **Delete version** in the Play view, guarded by a Yes/No confirmation dialog.
- Accounts: offline profiles (with local skin support, wide/slim arm conversion and a
  generated resource pack) and Microsoft sign-in via the device-code flow.
- Google Drive backup/restore of the offline profile and skin.
- Collapsible log panel with a copyable status line and clear/hide controls.
- Command-line modes: `--list`, `--dry-run`, `--launch`, `--install`, `--install-fabric`.
- MIT license, README, project icon (Minecraft iron ingot, `.ico` + PNGs) and a
  `.gitignore` that keeps `target/` and `dist/` out of the repository.
