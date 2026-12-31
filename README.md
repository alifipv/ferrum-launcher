# Ferrum Launcher

[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/built%20with-Rust-orange.svg)](https://www.rust-lang.org)
[![UI: Slint](https://img.shields.io/badge/UI-Slint-6f4cff.svg)](https://slint.dev)

**A tiny, native Minecraft: Java Edition launcher that is one ~20 MB executable.**
No installer, no Electron, no bundled browser, no telemetry. Ferrum runs the
`.minecraft` installation you already have — vanilla, Fabric or manifests from
third-party installers — and can install vanilla and Fabric versions for you
straight from Mojang's and Fabric's public servers.

![Ferrum Launcher showing the version list, account card and launch controls](assets/screenshot.png)

## Why Ferrum?

- **Featherweight.** The whole launcher is a single ~20 MB `.exe` and starts
  instantly. Most Electron-based launchers ship hundreds of megabytes before
  you have downloaded a single game file.
- **Works with what you already have.** Point it at an existing `.minecraft`
  folder and press **Launch**. Vanilla, Fabric, Forge-style `inheritsFrom`
  chains and manifests written by other installers are all understood, and the
  Java runtime bundled in your game folder is found automatically.
- **Installs versions, so no separate download step is needed.** Vanilla
  versions and the latest stable Fabric loader are fetched from official public
  endpoints, verified with SHA-1, and resumed or repaired if interrupted.
- **Play your way.** Plain offline profiles (with a custom offline skin) or
  Microsoft sign-in with automatic session refresh.
- **Two interfaces in one binary.** A clean native desktop UI, plus headless
  CLI modes for scripting, testing and diagnostics.
- **Yours to audit.** MIT licensed, small dependency tree, no ads, no
  telemetry, no data leaves your machine except for the services you configure.

## Features

### Play & compatibility

- Lists every version found in `<game folder>/versions/*/*.json`
- Merges `inheritsFrom` chains (libraries, arguments, main class, asset index, Java component)
- Evaluates manifest `rules` (OS, OS version regex, CPU architecture, feature flags)
- Tolerates manifests written by third-party installers (e.g. `"values"` instead of
  `"value"` in argument objects, `majorVersion` written as a float)
- Uses the Java runtime bundled in `<game folder>/runtime/<component>/...` when present;
  falls back to `JAVA_HOME`, common install folders, then `PATH`. Any executable can be
  set explicitly.
- Extracts legacy `natives` classifiers into `versions/<version>/natives`
- Reuses a sibling version's client jar by SHA-1 when a vanilla folder has no client jar
- Checks that every classpath entry exists **before** starting Java and reports what is missing
- Streams the game's stdout/stderr into the log panel and shows its exit status
- **Delete version** button removes the selected version folder after a confirmation dialog
  (saves, resource packs and shared libraries are never touched)

### Accounts

- **Microsoft sign-in** via the device-code flow (Xbox Live → XSTS → Minecraft services),
  with automatic session refresh before launch
- **Offline profiles** with any username
- **Offline skin picker** — choose a 64×64 PNG (legacy 64×32 accepted), Wide ("Steve") or
  Slim ("Alex") arms, and see a live preview. The skin is applied locally through a generated
  resource pack; no server-side changes are needed.
- **Google Drive profile sync** (optional, bring your own Google Cloud OAuth client) to back
  up and restore your offline identity (username → UUID), skin and memory setting in your
  private Drive `appDataFolder`, so offline server progress can follow you to another PC

### Installer

- Live version list from Mojang's public version manifest, with search filter and optional
  snapshots
- Optional **Fabric** install on top of the chosen vanilla version (latest stable loader from
  Fabric's meta server)
- Downloads client jar, libraries (including legacy native classifiers), logging config, asset
  index and every asset object from Mojang's public CDN, with SHA-1/size verification, atomic
  writes, retries, parallel downloads, resume/repair, and cancellation
- Nothing here needs a Microsoft account

## Installation

### Option A — Download the release (Windows x64)

1. Download `ferrum-launcher.exe` from the
   [Releases](../../releases) page (about 20 MB).
2. Put it anywhere you like — it is portable and needs no installer.
3. Double-click to start. On first launch Ferrum picks `%APPDATA%\.minecraft` (or your
   saved choice); use **Folder…** to point it at a different game folder.

> The executable is not code-signed, so Windows SmartScreen may show a "Windows protected
> your PC" prompt the first time. Click **More info → Run anyway**.

### Option B — Build from source

Requirements:

- [Rust](https://rustup.rs) (stable)
- On Windows: MSVC build tools plus the Windows SDK (Visual Studio Build Tools are enough)
- An existing Minecraft installation (for playing)

```powershell
git clone <your-repo-url> ferrum-launcher
cd ferrum-launcher
cargo build --release
```

The compiler output lives in `target/release/ferrum-launcher.exe`. The first build compiles
Slint and the HTTP/TLS stack and takes a few minutes; later builds are incremental.

Optional: bake your own OAuth client credentials in at build time so users do not have to
enter them in Settings:

```powershell
$env:FERRUM_MS_CLIENT_ID = "<azure-client-id>"
$env:FERRUM_GOOGLE_CLIENT_ID = "<google-client-id>"
$env:FERRUM_GOOGLE_CLIENT_SECRET = "<google-client-secret>"
cargo build --release
```

## Usage

### GUI quick start

1. **Pick your game folder** — the Path bar shows the current `.minecraft`; **Folder…** opens a
   folder picker and **Refresh** rescans it.
2. **Choose an account** — in the Account card choose **Offline** and press **Use offline**, or
   switch to **Microsoft** to sign in. (Microsoft sign-in needs a one-time free Azure app
   registration — see below.)
3. **Select a version** from the list and press **Launch** (the blue button next to **Delete**).
4. **Install a version** — click **Install version** in the header to open the install dialog,
   filter the live list, optionally toggle **Fabric**, and press **Install**. The progress is
   shown in the banner and log; installed versions appear in the list automatically.
5. **Remove a version** — select it and press **Delete** in the play action bar, then confirm.

### Command-line modes

The same binary is also a small headless launcher. The release `.exe` is a GUI-subsystem
binary, so when calling it directly from PowerShell pipe its output (for example
`.\ferrum-launcher.exe --list | Out-String`); when running through `cargo run --` the terminal
is attached normally.

```powershell
# list versions in a game folder
.\ferrum-launcher.exe --list "C:\Users\you\AppData\Roaming\.minecraft" | Out-String

# print the Java command that would be used (nothing is executed)
.\ferrum-launcher.exe --dry-run "C:\Users\you\AppData\Roaming\.minecraft" "Fabric 26.4.1" Player | Out-String

# launch with an offline profile, streaming the game log to the terminal
.\ferrum-launcher.exe --launch "C:\Users\you\AppData\Roaming\.minecraft" "Fabric 26.4.1" Player | Out-String

# download a vanilla version
.\ferrum-launcher.exe --install "C:\Users\you\AppData\Roaming\.minecraft" 26.4.1

# download vanilla plus the latest stable Fabric loader
.\ferrum-launcher.exe --install-fabric "C:\Users\you\AppData\Roaming\.minecraft" 26.4.1
```

| Command | What it does |
| --- | --- |
| `ferrum-launcher` | Start the graphical launcher |
| `ferrum-launcher --list [GAME_DIR]` | List versions in a game folder |
| `ferrum-launcher --dry-run <GAME_DIR> <VERSION> [USERNAME] [JAVA]` | Build and print the Java command without running it |
| `ferrum-launcher --launch <GAME_DIR> <VERSION> [USERNAME]` | Launch offline, streaming the game log to the terminal |
| `ferrum-launcher --install <GAME_DIR> <VERSION>` | Download a vanilla version (client, libraries, assets) |
| `ferrum-launcher --install-fabric <GAME_DIR> <GAME_VERSION>` | Download a vanilla version plus the latest stable Fabric loader |

`GAME_DIR` defaults to the saved setting (or the platform's `.minecraft` folder).
Version names with spaces (like `Fabric 26.4.1`) are passed as single quoted arguments.
`--dry-run` accepts an optional Java executable as a 5th argument; `--launch` reads
`FERRUM_JAVA`.

### Microsoft sign-in setup (one-time, free)

Microsoft requires every launcher to use its own application ID; Ferrum has no built-in one.

1. Open <https://portal.azure.com> → **Microsoft Entra ID** → **App registrations** → **New registration**.
2. Name it anything. Under **Supported account types** choose **Personal Microsoft accounts only**
   (or "Accounts in any organizational directory and personal Microsoft accounts").
3. Leave **Redirect URI** empty and register.
4. On the app's **Authentication** page enable **Allow public client flows** and save.
5. Copy the **Application (client) ID** and paste it into the **Azure client ID** field in the
   launcher's Settings dialog (or set `FERRUM_MS_CLIENT_ID` before starting).

Click **Sign in with Microsoft**, **Open browser**, and enter the code shown. No client secret is
needed. Tokens are stored in plain text in `%APPDATA%\ferrum-launcher\config.json` so the session
survives restarts — treat that file like a password.

### Google Drive profile sync (optional)

Google sign-in does **not** log you into Minecraft servers; it backs up your offline profile
(username, UUID, skin, memory setting) to the hidden private Drive `appDataFolder`.

One-time setup:

1. Open <https://console.cloud.google.com> and create or pick a project.
2. **APIs & Services → Library** → enable **Google Drive API**.
3. **APIs & Services → OAuth consent screen**: choose **External**, fill in the app name and
   support email, add your own Google account under **Test users** (or publish the app).
4. **APIs & Services → Credentials → Create credentials → OAuth client ID**: application type
   **Desktop app**. Copy the **Client ID** and **Client secret**.
5. Paste both into the Settings dialog and click **Sign in with Google** — sign-in completes
   through a loopback redirect on `127.0.0.1` (PKCE).

Then use **Back up profile** / **Restore profile** in Settings. Restoring only ever runs when you
click the button, and replaces the current offline username, skin and memory setting. The client
ID and secret can also come from `FERRUM_GOOGLE_CLIENT_ID` and `FERRUM_GOOGLE_CLIENT_SECRET`.

> While the Google Cloud app is in **Testing** mode, Google expires refresh tokens after 7 days
> (click **Sign in with Google** again). Publishing the app removes that limit; Google may show
> an "unverified app" warning for personal apps.

## Configuration

Stored in `%APPDATA%\ferrum-launcher\config.json`:

| Field | Meaning |
| --- | --- |
| `game_dir` | Game folder (`.minecraft`) |
| `java_path` | Optional Java executable override; empty = auto-detect |
| `client_id` | Azure application client ID for Microsoft sign-in |
| `offline_name` | Last offline username typed in the launcher |
| `accounts` | Saved accounts (Minecraft token, refresh token, expiry) |
| `last_account` | UUID of the account used for the next launch |
| `memory_mb` | Optional `-Xmx` value (not exposed in the GUI yet) |
| `offline_skin_path` | Managed copy of the offline skin PNG (empty = none) |
| `offline_skin_model` | `wide` or `slim` arm model of the offline skin |
| `google_client_id` / `google_client_secret` | Google Cloud OAuth desktop-app client credentials |
| `google_email` | Google account shown in Settings after sign-in |
| `google_refresh_token` | Google OAuth refresh token for Drive access |

The managed offline skin is kept in `%APPDATA%\ferrum-launcher\skins\offline.png`.
The last fetched Mojang version manifest is cached next to the config as
`%APPDATA%\ferrum-launcher\version_manifest_v2.json`, so the install dialog can still list
versions if Mojang is briefly unreachable (downloading still needs a connection).

## Project layout

```
ferrum-launcher/
├─ Cargo.toml / Cargo.lock / build.rs
├─ LICENSE                  MIT license
├─ CHANGELOG.md             Release notes (Keep a Changelog format)
├─ assets/screenshot.png    README screenshot
├─ ui/
│  ├─ app.slint             Slint UI (window, cards, buttons, log panel)
│  ├─ fonts/                Bundled fonts: Minecraft Five/Ten headings, Noto Sans UI text (+ OFL)
│  └─ icons/                App icon (iron ingot) and the pixel-art navigation icons
└─ src/
   ├─ main.rs               GUI wiring, background tasks, CLI modes
   ├─ config.rs             Settings + account persistence
   ├─ version.rs            Manifest model, version listing, inheritance merge, rule evaluation
   ├─ java.rs               Bundled/installed Java discovery
   ├─ launch.rs             Command-line construction, natives extraction, process spawning
   ├─ download.rs           Public downloader: version manifest, files, assets, Fabric install
   ├─ auth.rs               Offline UUIDs, device-code OAuth, Xbox/XSTS/Minecraft chain, refresh
   ├─ google.rs             Google OAuth (loopback + PKCE) and Drive app-folder profile backup
   └─ skin.rs               Offline skin PNG handling, wide/slim conversion, resource pack builder
```

## Tests

```powershell
cargo test
```

Unit tests cover rule evaluation, argument expansion, command-line construction for different
platforms, inheritance merging, missing-file detection, placeholder substitution, maven paths,
the offline UUID algorithm, the downloader (version filtering, verified download + skip of
existing files, checksum failures leaving no file behind, cancellation, library job planning for
modern/Fabric/legacy/native-classifier styles, legacy asset copies), the offline skin (64×32
upgrade, wide↔slim arm conversion, Java-compatible UUID model hash, pack metadata for old and
new pack formats, `options.txt` toggling, pack apply/cleanup) and Google sync helpers.

## Limitations

- The downloader fetches game files only, **not Java**. Downloading into your existing
  `.minecraft` reuses its bundled runtime; a brand-new game folder needs a Java install selected
  in the launcher (or the runtime folder copied over).
- Downloading a version does not install optional extras (Forge, NeoForge, Quilt, older Fabric
  loader versions, resource packs); Fabric is always the latest stable loader for the chosen game
  version.
- Microsoft sign-in uses the device-code flow only; there is no browser-redirect login and no UI
  for Quick Play, custom resolution, JVM argument editing or multi-instance isolation (those
  placeholders are filled with defaults).
- Tokens are stored unencrypted in `config.json`.
- Google sign-in is only for Drive profile backup/restore; it cannot log into Minecraft servers,
  and the backup covers the offline identity, skin and memory setting (not worlds, mods or
  Microsoft accounts).
- The offline skin is applied locally through a resource pack; other players never see it, and
  the game fixes the arm model from the offline UUID so a mismatched model is converted rather
  than selectable at runtime.
- Developed and verified on Windows; macOS/Linux code paths exist but are untested.

## Versioning

Ferrum uses [Semantic Versioning](https://semver.org/) in the form `MAJOR.MINOR.PATCH`, and every
release has a matching Git tag and GitHub release (`v0.2.0`, for example).

| Part | When it goes up | Examples |
|---|---|---|
| `MINOR` (the middle number) | Before 1.0: features and notable visible changes | 0.1.0 → **0.2.0** (new fonts + icons) |
| `PATCH` (the last number) | Bug fixes only, no new features | 0.2.0 → 0.2.1 |
| `MAJOR` (the first number) | 1.0.0 for the first stable release; afterwards breaking changes | 0.9.0 → 1.0.0 |

The version lives in `Cargo.toml` (`version = "0.2.0"`), is printed in the launcher log on
startup (`Ferrum 0.2.0 ready.`) and is shown on the release's tag. When you make a release:

1. Bump `version` in `Cargo.toml` and run `cargo build --release` (Cargo updates `Cargo.lock`).
2. Add a `## [x.y.z] - YYYY-MM-DD` section to [CHANGELOG.md](CHANGELOG.md) describing what changed.
3. Commit, then create a GitHub release whose tag is `vx.y.z` and attach
   `dist/ferrum-launcher.exe` as the asset.

Small fixes between releases go under `## [Unreleased]` in the changelog and are moved into the
new version's section when it is tagged.

## License

[MIT](LICENSE) © 2026 Ferrum Launcher contributors

Ferrum Launcher is an unofficial community project, not affiliated with or endorsed by Mojang
Studios or Microsoft. Minecraft is a trademark of Mojang Studios. The launcher icon uses
Minecraft's iron ingot texture, and the bundled Minecraft Five and Minecraft Ten fonts are
Mojang Studios assets, which remain the property of Mojang Studios. Noto Sans is distributed
under the SIL Open Font License (see `ui/fonts/OFL.txt`).
