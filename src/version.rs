//! Reading, merging and rule-evaluating Minecraft `version.json` manifests.
//!
//! Nothing here talks to the network: the launcher only reads what is already
//! present in the game folder (plus the game's own bundled Java runtime).

use anyhow::{anyhow, bail, Context, Result};
use regex::Regex;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

// ---------------------------------------------------------------------------
// Platform description
// ---------------------------------------------------------------------------

#[allow(dead_code)] // some variants are only constructed on their own platform
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OsKind {
    Windows,
    MacOs,
    Linux,
}

impl OsKind {
    pub fn current() -> Self {
        #[cfg(target_os = "windows")]
        {
            OsKind::Windows
        }
        #[cfg(target_os = "macos")]
        {
            OsKind::MacOs
        }
        #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
        {
            OsKind::Linux
        }
    }

    /// Name used inside version manifests (`os.name`).
    pub fn manifest_name(self) -> &'static str {
        match self {
            OsKind::Windows => "windows",
            OsKind::MacOs => "osx",
            OsKind::Linux => "linux",
        }
    }

    pub fn exe_suffix(self) -> &'static str {
        match self {
            OsKind::Windows => ".exe",
            _ => "",
        }
    }

    pub fn classpath_separator(self) -> char {
        match self {
            OsKind::Windows => ';',
            _ => ':',
        }
    }
}

/// Current OS version string, used for `os.version` rules (rare, but old
/// manifests on Windows 10+ rely on it). Queried once and cached.
pub fn current_os_version() -> &'static str {
    static VERSION: OnceLock<String> = OnceLock::new();
    VERSION.get_or_init(|| {
        #[cfg(target_os = "windows")]
        {
            // `cmd /c ver` prints e.g. "Microsoft Windows [Version 10.0.26100.2314]".
            if let Ok(out) = std::process::Command::new("cmd").args(["/C", "ver"]).output() {
                let text = String::from_utf8_lossy(&out.stdout);
                if let Some(caps) = Regex::new(r"(\d+\.\d+\.\d+(?:\.\d+)?)").unwrap().captures(&text) {
                    return caps[1].to_string();
                }
            }
            String::new()
        }
        #[cfg(not(target_os = "windows"))]
        {
            String::new()
        }
    })
}

/// Feature flags referenced by manifest rules (`features` objects).
pub type Features = HashMap<String, bool>;

pub fn launch_features(width: Option<u32>, height: Option<u32>) -> Features {
    let mut f = Features::new();
    f.insert("is_demo_user".into(), false);
    f.insert("has_custom_resolution".into(), width.is_some() && height.is_some());
    f.insert("has_quick_plays_support".into(), false);
    f.insert("is_quick_play_singleplayer".into(), false);
    f.insert("is_quick_play_multiplayer".into(), false);
    f.insert("is_quick_play_realms".into(), false);
    f
}

// ---------------------------------------------------------------------------
// Manifest data model
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct VersionJson {
    pub id: String,
    #[serde(rename = "inheritsFrom")]
    pub inherits_from: Option<String>,
    #[serde(rename = "mainClass")]
    pub main_class: Option<String>,
    pub assets: Option<String>,
    #[serde(rename = "assetIndex")]
    pub asset_index: Option<AssetIndex>,
    pub downloads: Downloads,
    #[serde(rename = "javaVersion")]
    pub java_version: Option<JavaVersion>,
    pub libraries: Vec<Library>,
    pub arguments: Option<Arguments>,
    #[serde(rename = "minecraftArguments")]
    pub minecraft_arguments: Option<String>,
    #[serde(rename = "type")]
    pub version_type: Option<String>,
    #[serde(rename = "releaseTime")]
    pub release_time: Option<String>,
    pub logging: Option<Logging>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AssetIndex {
    pub id: String,
    pub sha1: Option<String>,
    pub size: Option<u64>,
    #[serde(rename = "totalSize")]
    pub total_size: Option<u64>,
    pub url: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Downloads {
    pub client: Option<DownloadInfo>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct DownloadInfo {
    pub url: Option<String>,
    pub sha1: Option<String>,
    pub size: Option<u64>,
    pub path: Option<String>,
    pub id: Option<String>,
    #[serde(rename = "totalSize")]
    pub total_size: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct JavaVersion {
    pub component: String,
    /// Some third-party manifests write this as a float (e.g. `25.0`).
    #[serde(rename = "majorVersion")]
    pub major_version: f64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Library {
    pub name: String,
    pub downloads: Option<LibDownloads>,
    /// Legacy native mapping: manifest OS name -> classifier key (may contain `${arch}`).
    pub natives: Option<HashMap<String, String>>,
    pub rules: Option<Vec<Rule>>,
    pub extract: Option<Extract>,
    /// Legacy manifests (pre-1.13) carry a maven base URL instead of downloads.
    pub url: Option<String>,
    pub sha1: Option<String>,
    pub size: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct LibDownloads {
    pub artifact: Option<DownloadInfo>,
    pub classifiers: Option<HashMap<String, DownloadInfo>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Extract {
    pub exclude: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Rule {
    pub action: String,
    pub os: Option<OsRule>,
    pub features: Option<HashMap<String, bool>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct OsRule {
    pub name: Option<String>,
    pub version: Option<String>,
    pub arch: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Arguments {
    pub game: Vec<Argument>,
    pub jvm: Vec<Argument>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Argument {
    Plain(String),
    Conditional {
        #[serde(default)]
        rules: Vec<Rule>,
        // Official manifests use "value"; some third-party merged manifests
        // (e.g. Fabric builds produced by other launchers) use "values".
        #[serde(alias = "values")]
        value: StringOrVec,
    },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum StringOrVec {
    One(String),
    Many(Vec<String>),
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Logging {
    pub client: Option<LoggingClient>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct LoggingClient {
    pub argument: String,
    pub file: DownloadInfo,
    #[serde(rename = "type")]
    pub kind: Option<String>,
}

// ---------------------------------------------------------------------------
// Rules
// ---------------------------------------------------------------------------

/// Evaluates a rule list the same way the official launcher does: start
/// disallowed, and let every *matching* rule overwrite the decision.
pub fn rules_allow(rules: &[Rule], features: &Features, os: OsKind, os_version: &str) -> bool {
    let mut allowed = false;
    for rule in rules {
        if rule_matches(rule, features, os, os_version) {
            allowed = rule.action == "allow";
        }
    }
    allowed
}

fn rule_matches(rule: &Rule, features: &Features, os: OsKind, os_version: &str) -> bool {
    if let Some(req) = &rule.os {
        if let Some(name) = &req.name {
            if !name.eq_ignore_ascii_case(os.manifest_name()) {
                return false;
            }
        }
        if let Some(arch) = &req.arch {
            if !arch_matches(arch) {
                return false;
            }
        }
        if let Some(version_regex) = &req.version {
            match Regex::new(version_regex) {
                Ok(re) => {
                    if !re.is_match(os_version) {
                        return false;
                    }
                }
                Err(_) => return false,
            }
        }
    }
    if let Some(req_features) = &rule.features {
        for (name, wanted) in req_features {
            let actual = features.get(name).copied().unwrap_or(false);
            if actual != *wanted {
                return false;
            }
        }
    }
    true
}

fn arch_matches(required: &str) -> bool {
    let current = std::env::consts::ARCH; // "x86_64", "x86", "aarch64", ...
    match required {
        "x86" => current == "x86",
        "x64" | "x86_64" => current == "x86_64",
        "arm64" | "aarch64" => current == "aarch64",
        other => current == other,
    }
}

/// Flattens `arguments` entries (plain strings and rule-gated ones) into a
/// concrete argument list for the given platform / feature set.
pub fn expand_arguments(
    args: &[Argument],
    features: &Features,
    os: OsKind,
    os_version: &str,
) -> Vec<String> {
    let mut out = Vec::new();
    for arg in args {
        match arg {
            Argument::Plain(s) => out.push(s.clone()),
            Argument::Conditional { rules, value } => {
                // No rules at all means the argument is unconditional.
                if rules.is_empty() || rules_allow(rules, features, os, os_version) {
                    match value {
                        StringOrVec::One(s) => out.push(s.clone()),
                        StringOrVec::Many(v) => out.extend(v.iter().cloned()),
                    }
                }
            }
        }
    }
    out
}

/// Resolves the legacy `natives` classifier template for the current platform.
pub fn legacy_native_classifier(lib: &Library, os: OsKind) -> Option<String> {
    let natives = lib.natives.as_ref()?;
    let template = natives.get(os.manifest_name())?;
    let arch_bits = if std::env::consts::ARCH == "x86" { "32" } else { "64" };
    Some(template.replace("${arch}", arch_bits))
}

// ---------------------------------------------------------------------------
// Listing installed versions
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct VersionEntry {
    pub id: String,
    pub dir: PathBuf,
    pub json_path: PathBuf,
    pub version_type: String,
    pub release_time: String,
}

/// Lists every version folder under `<game_dir>/versions` that contains a
/// parseable manifest. Sorted newest-first by `releaseTime`.
pub fn list_versions(game_dir: &Path) -> Vec<VersionEntry> {
    let versions_dir = game_dir.join("versions");
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(&versions_dir) else {
        return out;
    };
    for entry in rd.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let folder_name = entry.file_name().to_string_lossy().to_string();
        let preferred = dir.join(format!("{folder_name}.json"));
        let json_path = if preferred.is_file() {
            preferred
        } else {
            let mut found = None;
            if let Ok(inner) = std::fs::read_dir(&dir) {
                for f in inner.flatten() {
                    let p = f.path();
                    if p.is_file()
                        && p.extension().and_then(|e| e.to_str()) == Some("json")
                        && p.file_name().and_then(|n| n.to_str()) != Some("TLauncherAdditional.json")
                    {
                        found = Some(p);
                        break;
                    }
                }
            }
            match found {
                Some(p) => p,
                None => continue,
            }
        };
        let Ok(raw) = std::fs::read_to_string(&json_path) else {
            continue;
        };
        let Ok(json) = serde_json::from_str::<VersionJson>(&raw) else {
            continue;
        };
        let id = if json.id.is_empty() {
            folder_name
        } else {
            json.id.clone()
        };
        out.push(VersionEntry {
            id,
            dir,
            json_path,
            version_type: json.version_type.unwrap_or_else(|| "release".into()),
            release_time: json.release_time.unwrap_or_default(),
        });
    }
    out.sort_by(|a, b| {
        b.release_time
            .cmp(&a.release_time)
            .then_with(|| b.id.cmp(&a.id))
    });
    out
}

/// Locates `versions/<id>/<id>.json`, tolerating case differences between the
/// manifest's `id` and the folder name.
fn load_version(game_dir: &Path, id: &str) -> Result<(PathBuf, VersionJson)> {
    let versions_dir = game_dir.join("versions");
    let direct = versions_dir.join(id);
    let dir = if direct.is_dir() {
        Some(direct)
    } else {
        std::fs::read_dir(&versions_dir)
            .ok()
            .and_then(|rd| {
                rd.flatten()
                    .map(|e| e.path())
                    .find(|p| {
                        p.is_dir()
                            && p.file_name()
                                .map(|n| n.to_string_lossy().eq_ignore_ascii_case(id))
                                .unwrap_or(false)
                    })
            })
    }
    .ok_or_else(|| anyhow!("version '{id}' not found in {}", versions_dir.display()))?;

    let mut json_path = dir.join(format!("{id}.json"));
    if !json_path.is_file() {
        let folder = dir.file_name().unwrap().to_string_lossy().to_string();
        let alt = dir.join(format!("{folder}.json"));
        if alt.is_file() {
            json_path = alt;
        } else {
            let found = std::fs::read_dir(&dir).ok().and_then(|rd| {
                rd.flatten()
                    .map(|e| e.path())
                    .find(|p| p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("json"))
            });
            match found {
                Some(p) => json_path = p,
                None => bail!("no .json manifest in {}", dir.display()),
            }
        }
    }
    let raw = std::fs::read_to_string(&json_path)
        .with_context(|| format!("reading {}", json_path.display()))?;
    let json: VersionJson = serde_json::from_str(&raw)
        .with_context(|| format!("parsing {}", json_path.display()))?;
    Ok((dir, json))
}

// ---------------------------------------------------------------------------
// Inheritance resolution
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ResolvedVersion {
    /// Id of the version being launched (the child).
    pub id: String,
    /// Folder the launched version lives in (used for natives / working files).
    pub version_dir: PathBuf,
    pub main_class: Option<String>,
    /// Child libraries first, then inherited ones (deduplicated by name).
    pub libraries: Vec<Library>,
    /// Parent arguments come before child arguments.
    pub arguments: Option<Arguments>,
    pub minecraft_arguments: Option<String>,
    /// Asset index id (e.g. "17", "legacy").
    pub asset_index_id: String,
    pub java_version: Option<JavaVersion>,
    pub version_type: String,
    pub logging: Option<LoggingClient>,
    /// Path to the client jar to put on the classpath.
    pub client_jar: Option<PathBuf>,
}

type Chain = Vec<(String, PathBuf, VersionJson)>;

fn load_chain(game_dir: &Path, id: &str) -> Result<Chain> {
    let mut chain: Chain = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut current = id.to_string();
    loop {
        if !seen.insert(current.to_ascii_lowercase()) {
            bail!("version inheritance cycle detected at '{current}'");
        }
        if chain.len() > 16 {
            bail!("version inheritance chain is too deep (>{})", 16);
        }
        let (dir, json) = load_version(game_dir, &current)?;
        let parent = json
            .inherits_from
            .clone()
            .filter(|p| !p.trim().is_empty());
        chain.push((current.clone(), dir, json));
        match parent {
            Some(p) => current = p,
            None => break,
        }
    }
    Ok(chain)
}

/// Loads a version and merges everything it inherits from (`inheritsFrom`).
pub fn resolve(game_dir: &Path, id: &str) -> Result<ResolvedVersion> {
    let chain = load_chain(game_dir, id)?;
    let child_dir = chain[0].1.clone();
    let child_id = chain[0].2.id.clone();
    let child_id = if child_id.is_empty() { id.to_string() } else { child_id };

    let main_class = chain.iter().find_map(|(_, _, j)| j.main_class.clone());
    let version_type = chain
        .iter()
        .find_map(|(_, _, j)| j.version_type.clone())
        .unwrap_or_else(|| "release".into());
    let java_version = chain.iter().find_map(|(_, _, j)| j.java_version.clone());
    let logging = chain
        .iter()
        .find_map(|(_, _, j)| j.logging.as_ref().and_then(|l| l.client.clone()));
    let minecraft_arguments = chain
        .iter()
        .find_map(|(_, _, j)| j.minecraft_arguments.clone());

    let asset_index_id = chain
        .iter()
        .find_map(|(_, _, j)| {
            j.asset_index
                .as_ref()
                .map(|a| a.id.clone())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            chain
                .iter()
                .find_map(|(_, _, j)| j.assets.clone().filter(|s| !s.is_empty()))
        })
        .unwrap_or_else(|| "legacy".into());

    // Arguments: root ancestor first, child last.
    let mut merged_args: Option<Arguments> = None;
    for (_, _, j) in chain.iter().rev() {
        if let Some(a) = &j.arguments {
            let target = merged_args.get_or_insert_with(Arguments::default);
            target.game.extend(a.game.iter().cloned());
            target.jvm.extend(a.jvm.iter().cloned());
        }
    }

    // Libraries: child first, deduplicated by maven coordinate.
    let mut libraries = Vec::new();
    let mut names: HashSet<String> = HashSet::new();
    for (_, _, j) in &chain {
        for lib in &j.libraries {
            if names.insert(lib.name.clone()) {
                libraries.push(lib.clone());
            }
        }
    }

    // Client jar: the first entry in the chain that declares a client download
    // points at `<its folder>/<its id>.jar`. Some third-party installers leave
    // that file out of the vanilla folder while keeping the identical jar in
    // a sibling version folder, so fall back to a sha1 match.
    let mut client_jar = None;
    let mut expected_sha1: Option<String> = None;
    for (entry_id, dir, j) in &chain {
        if let Some(client) = &j.downloads.client {
            let id_for_file = if j.id.is_empty() { entry_id.as_str() } else { j.id.as_str() };
            let candidate = dir.join(format!("{id_for_file}.jar"));
            if candidate.is_file() {
                client_jar = Some(candidate);
                break;
            }
            if expected_sha1.is_none() {
                expected_sha1 = client.sha1.clone();
            }
        }
    }
    if client_jar.is_none() {
        // Last resort: a jar that sits next to a manifest in the chain.
        for (entry_id, dir, j) in &chain {
            let id_for_file = if j.id.is_empty() { entry_id.as_str() } else { j.id.as_str() };
            let candidate = dir.join(format!("{id_for_file}.jar"));
            if candidate.is_file() {
                client_jar = Some(candidate);
                break;
            }
        }
    }
    if client_jar.is_none() {
        if let Some(sha1) = &expected_sha1 {
            if let Some((path, _)) = find_client_jar_by_sha1(game_dir, sha1) {
                client_jar = Some(path);
            }
        }
    }

    Ok(ResolvedVersion {
        id: child_id,
        version_dir: child_dir,
        main_class,
        libraries,
        arguments: merged_args,
        minecraft_arguments,
        asset_index_id,
        java_version,
        version_type,
        logging,
        client_jar,
    })
}

/// Looks through every installed version folder for a `<id>.jar` whose
/// manifest declares the wanted client sha1 and whose file actually matches.
fn find_client_jar_by_sha1(game_dir: &Path, wanted_sha1: &str) -> Option<(PathBuf, String)> {
    for entry in list_versions(game_dir) {
        let Ok(raw) = std::fs::read_to_string(&entry.json_path) else {
            continue;
        };
        let Ok(json) = serde_json::from_str::<VersionJson>(&raw) else {
            continue;
        };
        let Some(client) = &json.downloads.client else {
            continue;
        };
        if client.sha1.as_deref() != Some(wanted_sha1) {
            continue;
        }
        let jar = entry.dir.join(format!("{}.jar", entry.id));
        if !jar.is_file() {
            continue;
        }
        match file_sha1(&jar) {
            Ok(actual) if actual.eq_ignore_ascii_case(wanted_sha1) => {
                return Some((jar, actual));
            }
            _ => continue,
        }
    }
    None
}

/// Lower-case hex SHA-1 of a file.
pub fn file_sha1(path: &Path) -> Result<String> {
    use sha1::{Digest, Sha1};
    use std::io::Read;
    let mut file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hasher = Sha1::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(json: &str) -> Rule {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn empty_rules_are_allowed_by_default_only_when_no_rules() {
        let f = Features::new();
        assert!(!rules_allow(&[], &f, OsKind::Windows, "10.0.19045"));
        assert!(rules_allow(
            &[rule(r#"{"action":"allow"}"#)],
            &f,
            OsKind::Windows,
            ""
        ));
    }

    #[test]
    fn os_rules_only_allow_matching_platform() {
        let f = Features::new();
        let win_only = vec![rule(r#"{"action":"allow","os":{"name":"windows"}}"#)];
        assert!(rules_allow(&win_only, &f, OsKind::Windows, ""));
        assert!(!rules_allow(&win_only, &f, OsKind::Linux, ""));
        assert!(!rules_allow(&win_only, &f, OsKind::MacOs, ""));
    }

    #[test]
    fn disallow_after_allow_wins() {
        let f = Features::new();
        let rules = vec![
            rule(r#"{"action":"allow"}"#),
            rule(r#"{"action":"disallow","os":{"name":"osx"}}"#),
        ];
        assert!(rules_allow(&rules, &f, OsKind::Windows, ""));
        assert!(!rules_allow(&rules, &f, OsKind::MacOs, ""));
    }

    #[test]
    fn os_version_rule_uses_regex() {
        let f = Features::new();
        let rules = vec![rule(
            r#"{"action":"allow","os":{"name":"windows","version":"^10\\."}}"#,
        )];
        assert!(rules_allow(&rules, &f, OsKind::Windows, "10.0.26100"));
        assert!(!rules_allow(&rules, &f, OsKind::Windows, "6.1.7601"));
    }

    #[test]
    fn feature_rules_respect_context() {
        let mut f = Features::new();
        f.insert("has_custom_resolution".into(), true);
        let rules = vec![rule(
            r#"{"action":"allow","features":{"has_custom_resolution":true}}"#,
        )];
        assert!(rules_allow(&rules, &f, OsKind::Windows, ""));
        f.insert("has_custom_resolution".into(), false);
        assert!(!rules_allow(&rules, &f, OsKind::Windows, ""));
    }

    #[test]
    fn expand_arguments_handles_mixed_forms() {
        let raw = r#"[
            "--username", "${auth_player_name}",
            {"rules":[{"action":"allow","os":{"name":"osx"}}],"value":["-XstartOnFirstThread"]},
            {"rules":[{"action":"allow","os":{"name":"windows"}}],"value":"-XX:+UseG1GC"},
            {"rules":[{"action":"allow","features":{"has_custom_resolution":true}}],
             "value":["--width","${resolution_width}","--height","${resolution_height}"]}
        ]"#;
        let args: Vec<Argument> = serde_json::from_str(raw).unwrap();
        let mut f = Features::new();
        f.insert("has_custom_resolution".into(), true);
        let win = expand_arguments(&args, &f, OsKind::Windows, "");
        assert_eq!(
            win,
            vec![
                "--username",
                "${auth_player_name}",
                "-XX:+UseG1GC",
                "--width",
                "${resolution_width}",
                "--height",
                "${resolution_height}"
            ]
        );
        let mac = expand_arguments(&args, &Features::new(), OsKind::MacOs, "");
        assert_eq!(mac, vec!["--username", "${auth_player_name}", "-XstartOnFirstThread"]);
    }

    #[test]
    fn argument_objects_without_rules_are_unconditional() {
        // Third-party merged manifests write every argument as {"values": [...]}
        // and only add "rules" to conditional ones.
        let raw = r#"[
            {"values":["--username"]},
            {"values":["${auth_player_name}"]},
            {"values":["--win-only"],"rules":[{"action":"allow","os":{"name":"windows"}}]}
        ]"#;
        let args: Vec<Argument> = serde_json::from_str(raw).unwrap();
        let win = expand_arguments(&args, &Features::new(), OsKind::Windows, "");
        assert_eq!(win, vec!["--username", "${auth_player_name}", "--win-only"]);
        let linux = expand_arguments(&args, &Features::new(), OsKind::Linux, "");
        assert_eq!(linux, vec!["--username", "${auth_player_name}"]);
    }

    #[test]
    fn legacy_native_classifier_substitutes_arch() {
        let lib: Library = serde_json::from_str(
            r#"{"name":"org.lwjgl.lwjgl:lwjgl-platform:2.9.4","natives":{"windows":"natives-windows-${arch}","linux":"natives-linux"}}"#,
        )
        .unwrap();
        let c = legacy_native_classifier(&lib, OsKind::Windows).unwrap();
        assert!(c == "natives-windows-64" || c == "natives-windows-32", "got {c}");
        assert_eq!(
            legacy_native_classifier(&lib, OsKind::MacOs),
            None
        );
    }
}
