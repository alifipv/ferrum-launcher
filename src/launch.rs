//! Builds the Java command line for an installed Minecraft version and runs it.
//!
//! The launcher never downloads anything: every library, native jar, asset
//! index and the client jar must already be in the game folder. Missing pieces
//! are reported up front instead of producing a cryptic Java error.

use crate::auth::Account;
use crate::java::find_java;
use crate::version::{
    self, current_os_version, expand_arguments, launch_features, Features, OsKind,
};
use anyhow::{anyhow, bail, Context, Result};
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

pub const LAUNCHER_NAME: &str = "ferrum-launcher";

pub struct LaunchRequest {
    pub game_dir: PathBuf,
    pub version_id: String,
    /// Explicit java(.exe) path; `None` or empty means auto-detect.
    pub java_override: Option<String>,
    pub account: Account,
    pub memory_mb: Option<u32>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct LaunchPlan {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub natives_dir: PathBuf,
    pub classpath: Vec<PathBuf>,
    pub main_class: String,
    pub version_id: String,
    pub warnings: Vec<String>,
}

impl LaunchPlan {
    /// Human-readable one-liner of the command for logs / dry runs.
    pub fn describe(&self) -> String {
        let mut s = quote(&self.program.to_string_lossy());
        for a in &self.args {
            s.push(' ');
            s.push_str(&quote(a));
        }
        s
    }
}

fn quote(s: &str) -> String {
    if s.is_empty() || s.contains([' ', '\t', '"']) {
        format!("\"{}\"", s.replace('"', "\\\""))
    } else {
        s.to_string()
    }
}

/// Builds the launch plan for the current platform.
pub fn build_plan(req: &LaunchRequest) -> Result<LaunchPlan> {
    let features = launch_features(req.width, req.height);
    build_plan_with(req, OsKind::current(), current_os_version(), &features)
}

pub(crate) fn build_plan_with(
    req: &LaunchRequest,
    os: OsKind,
    os_version: &str,
    features: &Features,
) -> Result<LaunchPlan> {
    let resolved = version::resolve(&req.game_dir, &req.version_id)?;
    let game_dir = &req.game_dir;
    let libraries_dir = game_dir.join("libraries");
    let natives_dir = resolved.version_dir.join("natives");
    std::fs::create_dir_all(&natives_dir)
        .with_context(|| format!("creating natives folder {}", natives_dir.display()))?;

    let mut warnings: Vec<String> = Vec::new();
    let mut classpath: Vec<PathBuf> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    // (jar, prefixes to exclude) for old-style natives that must be unpacked.
    let mut legacy_natives: Vec<(PathBuf, Vec<String>)> = Vec::new();

    for lib in &resolved.libraries {
        if let Some(rules) = &lib.rules {
            if !version::rules_allow(rules, features, os, os_version) {
                continue;
            }
        }

        // ---- main artifact -> classpath ----
        let explicit_artifact = lib
            .downloads
            .as_ref()
            .and_then(|d| d.artifact.as_ref())
            .and_then(|a| a.path.clone());
        let rel = explicit_artifact.or_else(|| {
            // Pre-1.13 manifests have no `downloads`; libraries are plain maven
            // coordinates. We only put them on the classpath when the manifest
            // does not describe them as natives-only.
            if lib.natives.is_none() {
                maven_path_from_name(&lib.name)
            } else {
                None
            }
        });
        if let Some(rel) = rel {
            let rel = rel.replace('\\', "/");
            let full = libraries_dir.join(&rel);
            if full.is_file() {
                if !classpath.contains(&full) {
                    classpath.push(full);
                }
            } else {
                missing.push(format!("libraries/{rel}"));
            }
        }

        // ---- legacy `natives` mapping -> extract classifiers ----
        if let Some(classifier) = version::legacy_native_classifier(lib, os) {
            let classifier_rel = lib
                .downloads
                .as_ref()
                .and_then(|d| d.classifiers.as_ref())
                .and_then(|c| c.get(&classifier))
                .and_then(|i| i.path.clone())
                .or_else(|| maven_path_from_name(&format!("{}:{}", lib.name, classifier)));
            match classifier_rel {
                Some(rel) => {
                    let rel = rel.replace('\\', "/");
                    let full = libraries_dir.join(&rel);
                    if full.is_file() {
                        let excludes = lib
                            .extract
                            .as_ref()
                            .and_then(|e| e.exclude.clone())
                            .unwrap_or_else(|| vec!["META-INF/".to_string()]);
                        legacy_natives.push((full, excludes));
                    } else {
                        missing.push(format!("libraries/{rel}"));
                    }
                }
                None => warnings.push(format!(
                    "could not determine the native classifier for {}",
                    lib.name
                )),
            }
        }
    }

    // ---- client jar ----
    let client_jar = match &resolved.client_jar {
        Some(p) => p.clone(),
        None => bail!(
            "the client jar for '{}' is missing. Expected versions/{0}/{0}.jar — run the official launcher once for this version so it finishes installing.",
            resolved.id
        ),
    };
    if !classpath.contains(&client_jar) {
        classpath.push(client_jar);
    }

    if !missing.is_empty() {
        missing.sort();
        missing.dedup();
        let shown: Vec<String> = missing.iter().take(8).cloned().collect();
        let more = if missing.len() > shown.len() {
            format!("\n  … and {} more", missing.len() - shown.len())
        } else {
            String::new()
        };
        bail!(
            "{} required file(s) are missing from the game folder:\n  {}{}\nThis launcher only runs existing installations. Run the official launcher once for '{}' to download them.",
            missing.len(),
            shown.join("\n  "),
            more,
            resolved.id
        );
    }

    // ---- unpack legacy natives (modern versions are extracted by the game itself) ----
    for (jar, excludes) in &legacy_natives {
        extract_natives(jar, &natives_dir, excludes)
            .with_context(|| format!("extracting natives from {}", jar.display()))?;
    }

    // ---- Java ----
    let component = resolved.java_version.as_ref().map(|j| j.component.as_str());
    let java = match req.java_override.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => {
            let path = PathBuf::from(p);
            if !path.is_file() {
                bail!("the configured Java executable does not exist: {}", path.display());
            }
            path
        }
        None => find_java(game_dir, component, None, os).ok_or_else(|| {
            anyhow!(
                "no Java runtime found for this version ({}). Expected a bundled runtime under {} or set a Java executable in the launcher.",
                component.unwrap_or("unknown component"),
                game_dir.join("runtime").display()
            )
        })?,
    };

    // ---- placeholders ----
    let account = &req.account;
    let uuid = account.uuid.replace('-', "");
    let classpath_string = classpath
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(&os.classpath_separator().to_string());

    let mut vars: HashMap<String, String> = HashMap::new();
    let set = |vars: &mut HashMap<String, String>, k: &str, v: String| {
        vars.insert(k.to_string(), v);
    };
    set(&mut vars, "auth_player_name", account.name.clone());
    set(&mut vars, "auth_uuid", uuid.clone());
    set(&mut vars, "auth_access_token", account.access_token.clone());
    set(&mut vars, "auth_session", format!("token:{}:{}", account.access_token, uuid));
    set(&mut vars, "auth_xuid", account.xuid.clone());
    set(&mut vars, "user_type", account.user_type.clone());
    set(&mut vars, "user_properties", "{}".into());
    set(&mut vars, "clientid", account.client_id.clone());
    set(&mut vars, "version_name", resolved.id.clone());
    set(&mut vars, "version_type", resolved.version_type.clone());
    set(&mut vars, "game_directory", game_dir.display().to_string());
    set(&mut vars, "assets_root", game_dir.join("assets").display().to_string());
    set(&mut vars, "game_assets", game_dir.join("assets").join("virtual").join(&resolved.asset_index_id).display().to_string());
    set(&mut vars, "assets_index_name", resolved.asset_index_id.clone());
    set(&mut vars, "natives_directory", natives_dir.display().to_string());
    set(&mut vars, "library_directory", libraries_dir.display().to_string());
    set(&mut vars, "classpath", classpath_string);
    set(&mut vars, "classpath_separator", os.classpath_separator().to_string());
    set(&mut vars, "launcher_name", LAUNCHER_NAME.to_string());
    set(&mut vars, "launcher_version", env!("CARGO_PKG_VERSION").to_string());
    set(&mut vars, "resolution_width", req.width.unwrap_or(854).to_string());
    set(&mut vars, "resolution_height", req.height.unwrap_or(480).to_string());
    set(&mut vars, "quickPlayPath", String::new());
    set(&mut vars, "quickPlaySingleplayer", String::new());
    set(&mut vars, "quickPlayMultiplayer", String::new());
    set(&mut vars, "quickPlayRealms", String::new());

    // ---- JVM arguments ----
    let mut jvm_raw: Vec<String> = Vec::new();
    if let Some(log) = &resolved.logging {
        if let Some(cfg_id) = log.file.id.as_deref() {
            let cfg = game_dir.join("assets").join("log_configs").join(cfg_id);
            if cfg.is_file() {
                let mut v = vars.clone();
                v.insert("path".into(), cfg.display().to_string());
                jvm_raw.push(substitute(&log.argument, &v));
            }
        }
    }
    let manifest_jvm = match &resolved.arguments {
        Some(a) if !a.jvm.is_empty() => expand_arguments(&a.jvm, features, os, os_version),
        _ => vec![
            "-Djava.library.path=${natives_directory}".to_string(),
            "-Dminecraft.launcher.brand=${launcher_name}".to_string(),
            "-Dminecraft.launcher.version=${launcher_version}".to_string(),
            "-cp".to_string(),
            "${classpath}".to_string(),
        ],
    };
    jvm_raw.extend(manifest_jvm);

    let mut args: Vec<String> = jvm_raw.iter().map(|a| substitute(a, &vars)).collect();
    if let Some(mb) = req.memory_mb.filter(|mb| *mb >= 256) {
        args.push(format!("-Xmx{mb}M"));
    }

    // ---- main class ----
    let main_class = resolved.main_class.clone().ok_or_else(|| {
        anyhow!("version '{}' has no mainClass in its manifest (and none inherited)", resolved.id)
    })?;
    args.push(main_class.clone());

    // ---- game arguments ----
    let game_raw: Vec<String> = match &resolved.arguments {
        Some(a) if !a.game.is_empty() => expand_arguments(&a.game, features, os, os_version),
        _ => resolved
            .minecraft_arguments
            .as_deref()
            .map(|s| s.split_whitespace().map(str::to_string).collect())
            .unwrap_or_default(),
    };
    if game_raw.is_empty() {
        bail!("version '{}' has no game arguments in its manifest", resolved.id);
    }
    for a in game_raw {
        args.push(substitute(&a, &vars));
    }

    // ---- asset index check (warning only) ----
    let asset_index_file = game_dir
        .join("assets")
        .join("indexes")
        .join(format!("{}.json", resolved.asset_index_id));
    if !asset_index_file.is_file() {
        warnings.push(format!(
            "asset index '{}' was not found at {} — sounds, languages or textures may be missing",
            resolved.asset_index_id,
            asset_index_file.display()
        ));
    }

    Ok(LaunchPlan {
        program: java,
        args,
        cwd: game_dir.clone(),
        natives_dir,
        classpath,
        main_class,
        version_id: resolved.id,
        warnings,
    })
}

/// Replaces `${name}` placeholders. Unknown placeholders are left untouched.
pub fn substitute(input: &str, vars: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after.find('}') {
            Some(end) => {
                let key = &after[..end];
                match vars.get(key) {
                    Some(value) => out.push_str(value),
                    None => {
                        out.push_str("${");
                        out.push_str(key);
                        out.push('}');
                    }
                }
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// `group:artifact:version[:classifier][@ext]` -> relative maven path.
pub fn maven_path_from_name(name: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let (coords, ext) = match name.split_once('@') {
        Some((n, e)) => (n, e),
        None => (name, "jar"),
    };
    let parts: Vec<&str> = coords.split(':').collect();
    if parts.len() < 3 || parts.iter().any(|p| p.is_empty()) {
        return None;
    }
    let (group, artifact, version_) = (parts[0], parts[1], parts[2]);
    let classifier = parts.get(3).copied();
    let file = match classifier {
        Some(c) => format!("{artifact}-{version_}-{c}.{ext}"),
        None => format!("{artifact}-{version_}.{ext}"),
    };
    Some(format!("{}/{artifact}/{version_}/{file}", group.replace('.', "/")))
}

/// Extracts regular files from a native jar into `dest`, skipping directories
/// and any path starting with one of `excludes` (typically `META-INF/`).
fn extract_natives(jar_path: &Path, dest: &Path, excludes: &[String]) -> Result<()> {
    let file = std::fs::File::open(jar_path)?;
    let mut archive = zip::ZipArchive::new(file)?;
    std::fs::create_dir_all(dest)?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name()?.into_owned();
        if excludes.iter().any(|prefix| name.starts_with(prefix)) {
            continue;
        }
        // Flatten into the natives folder; never trust archive paths.
        let Some(file_name) = Path::new(&name).file_name() else {
            continue;
        };
        let target = dest.join(file_name);
        let mut out = std::fs::File::create(&target)
            .with_context(|| format!("writing {}", target.display()))?;
        std::io::copy(&mut entry, &mut out)
            .with_context(|| format!("extracting {name}"))?;
    }
    Ok(())
}

/// Spawns the game and forwards stdout/stderr lines to `on_line` from two
/// background threads. Returns the child so the caller can `wait()` on it.
pub fn spawn(plan: &LaunchPlan, on_line: impl Fn(String) + Send + Sync + 'static) -> Result<Child> {
    let mut cmd = Command::new(&plan.program);
    cmd.args(&plan.args)
        .current_dir(&plan.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to start Java at {}", plan.program.display()))?;
    let on_line = Arc::new(on_line);
    if let Some(stdout) = child.stdout.take() {
        let cb = on_line.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                match line {
                    Ok(l) => cb(l),
                    Err(_) => break,
                }
            }
        });
    }
    if let Some(stderr) = child.stderr.take() {
        let cb = on_line.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines() {
                match line {
                    Ok(l) => cb(l),
                    Err(_) => break,
                }
            }
        });
    }
    Ok(child)
}

/// Short description of the Java runtime that would be used, for the UI.
pub fn java_info(game_dir: &Path, version_id: &str, java_override: &str) -> String {
    let resolved = match version::resolve(game_dir, version_id) {
        Ok(r) => r,
        Err(e) => return format!("Java: could not read version ({e})"),
    };
    let component = resolved.java_version.as_ref().map(|j| j.component.as_str());
    let os = OsKind::current();
    let override_trimmed = java_override.trim();
    match find_java(game_dir, component, Some(override_trimmed), os) {
        Some(path) => {
            let source = if override_trimmed.is_empty() { "bundled/auto" } else { "custom" };
            format!("Java: {} ({source})", path.display())
        }
        None => "Java: not found — install a runtime or set a Java executable".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::offline_account;
    use serde_json::json;

    fn temp_game_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ferrum-launch-test-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_fake_java(dir: &Path) -> PathBuf {
        let java = dir.join(if cfg!(windows) { "java.exe" } else { "java" });
        std::fs::write(&java, b"fake").unwrap();
        java
    }

    fn write_manifest(game_dir: &Path, id: &str, version: serde_json::Value) {
        let vdir = game_dir.join("versions").join(id);
        std::fs::create_dir_all(&vdir).unwrap();
        std::fs::write(vdir.join(format!("{id}.json")), version.to_string()).unwrap();
    }

    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"jar").unwrap();
    }

    fn sample_manifest(inherits: Option<&str>) -> serde_json::Value {
        let mut v = json!({
            "id": "mytest",
            "type": "release",
            "mainClass": "com.example.Main",
            "assets": "17",
            "assetIndex": {"id": "17"},
            "downloads": {"client": {"sha1": "abc"}},
            "javaVersion": {"component": "java-runtime-test", "majorVersion": 17},
            "libraries": [
                {"name": "com.example:lib:1.0", "downloads": {"artifact": {"path": "com/example/lib/1.0/lib-1.0.jar"}}},
                {"name": "com.example:win-only:1.0", "downloads": {"artifact": {"path": "com/example/win-only/1.0/win-only-1.0.jar"}},
                 "rules": [{"action": "allow", "os": {"name": "windows"}}]},
                {"name": "com.example:mac-only:1.0", "downloads": {"artifact": {"path": "com/example/mac-only/1.0/mac-only-1.0.jar"}},
                 "rules": [{"action": "allow", "os": {"name": "osx"}}]}
            ],
            "arguments": {
                "jvm": ["-Djava.library.path=${natives_directory}", "-cp", "${classpath}"],
                "game": ["--username", "${auth_player_name}", "--version", "${version_name}", "--uuid", "${auth_uuid}",
                         {"rules": [{"action": "allow", "os": {"name": "windows"}}], "value": "--win-flag"},
                         {"rules": [{"action": "allow", "os": {"name": "osx"}}], "value": ["--mac-flag"]}]
            }
        });
        if let Some(parent) = inherits {
            v["inheritsFrom"] = json!(parent);
        }
        v
    }

    fn prepare_modern_install(game_dir: &Path) -> PathBuf {
        write_manifest(game_dir, "mytest", sample_manifest(None));
        touch(&game_dir.join("versions/mytest/mytest.jar"));
        touch(&game_dir.join("libraries/com/example/lib/1.0/lib-1.0.jar"));
        touch(&game_dir.join("libraries/com/example/win-only/1.0/win-only-1.0.jar"));
        touch(&game_dir.join("libraries/com/example/mac-only/1.0/mac-only-1.0.jar"));
        touch(&game_dir.join("assets/indexes/17.json"));
        make_fake_java(game_dir)
    }

    fn windows_req(game_dir: &Path, java: &Path) -> LaunchRequest {
        LaunchRequest {
            game_dir: game_dir.to_path_buf(),
            version_id: "mytest".into(),
            java_override: Some(java.display().to_string()),
            account: offline_account("Tester").unwrap(),
            memory_mb: Some(1024),
            width: None,
            height: None,
        }
    }

    #[test]
    fn builds_windows_command_line() {
        let game_dir = temp_game_dir("win");
        let java = prepare_modern_install(&game_dir);
        let req = windows_req(&game_dir, &java);
        let features = launch_features(None, None);
        let plan = build_plan_with(&req, OsKind::Windows, "10.0.19045", &features).unwrap();

        assert_eq!(plan.main_class, "com.example.Main");
        assert_eq!(plan.program, java);
        // classpath: lib + win-only + client jar, no mac-only
        assert_eq!(plan.classpath.len(), 3);
        assert!(plan.classpath.iter().any(|p| p.ends_with("lib-1.0.jar")));
        assert!(plan.classpath.iter().any(|p| p.ends_with("win-only-1.0.jar")));
        assert!(plan.classpath.iter().any(|p| p.ends_with("mytest.jar")));
        assert!(!plan.classpath.iter().any(|p| p.ends_with("mac-only-1.0.jar")));

        // JVM args substituted
        let libpath = format!("-Djava.library.path={}", game_dir.join("versions").join("mytest").join("natives").display());
        assert_eq!(plan.args[0], libpath);
        assert_eq!(plan.args[1], "-cp");
        let cp = &plan.args[2];
        assert!(cp.contains("lib-1.0.jar"));
        assert!(cp.contains("mytest.jar"));
        assert_eq!(plan.args[3], "-Xmx1024M");
        assert_eq!(plan.args[4], "com.example.Main");

        let game_args = &plan.args[5..];
        let tester = offline_account("Tester").unwrap();
        let expected: Vec<String> = vec![
            "--username",
            "Tester",
            "--version",
            "mytest",
            "--uuid",
            &tester.uuid,
            "--win-flag",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(game_args, expected.as_slice());

        let _ = std::fs::remove_dir_all(&game_dir);
    }

    #[test]
    fn mac_os_skips_windows_library_and_uses_colon_classpath() {
        let game_dir = temp_game_dir("mac");
        let java = prepare_modern_install(&game_dir);
        let req = windows_req(&game_dir, &java);
        let plan = build_plan_with(&req, OsKind::MacOs, "14.0", &launch_features(None, None)).unwrap();
        assert!(plan.classpath.iter().any(|p| p.ends_with("mac-only-1.0.jar")));
        assert!(!plan.classpath.iter().any(|p| p.ends_with("win-only-1.0.jar")));
        assert!(plan.args.contains(&"--mac-flag".to_string()));
        assert!(!plan.args.contains(&"--win-flag".to_string()));
        assert!(!plan.args[2].contains(';'));
        let _ = std::fs::remove_dir_all(&game_dir);
    }

    #[test]
    fn missing_library_is_reported_before_launch() {
        let game_dir = temp_game_dir("missing");
        let java = prepare_modern_install(&game_dir);
        std::fs::remove_file(game_dir.join("libraries/com/example/lib/1.0/lib-1.0.jar")).unwrap();
        let req = windows_req(&game_dir, &java);
        let err = build_plan_with(&req, OsKind::Windows, "10.0.19045", &launch_features(None, None))
            .unwrap_err()
            .to_string();
        assert!(err.contains("com/example/lib/1.0/lib-1.0.jar"), "{err}");
        assert!(err.contains("missing"), "{err}");
        let _ = std::fs::remove_dir_all(&game_dir);
    }

    #[test]
    fn inheritance_merges_parent_libraries_arguments_and_client_jar() {
        let game_dir = temp_game_dir("inherit");
        let java = make_fake_java(&game_dir);
        // Parent: vanilla-ish
        write_manifest(&game_dir, "parent", json!({
            "id": "parent", "type": "release", "mainClass": "net.minecraft.client.main.Main",
            "assets": "17", "assetIndex": {"id": "17"},
            "downloads": {"client": {"sha1": "abc"}},
            "javaVersion": {"component": "java-runtime-test", "majorVersion": 17},
            "libraries": [
                {"name": "com.example:lib:1.0", "downloads": {"artifact": {"path": "com/example/lib/1.0/lib-1.0.jar"}}}
            ],
            "arguments": {
                "jvm": ["-cp", "${classpath}"],
                "game": ["--username", "${auth_player_name}", "--version", "${version_name}", "--parent-flag"]
            }
        }));
        touch(&game_dir.join("versions/parent/parent.jar"));
        touch(&game_dir.join("libraries/com/example/lib/1.0/lib-1.0.jar"));
        touch(&game_dir.join("libraries/com/example/mod/2.0/mod-2.0.jar"));
        // Child: mod loader overlay, no jar / no downloads of its own
        write_manifest(&game_dir, "child", json!({
            "id": "child", "inheritsFrom": "parent", "mainClass": "com.example.KnotMain",
            "libraries": [
                {"name": "com.example:mod:2.0", "downloads": {"artifact": {"path": "com/example/mod/2.0/mod-2.0.jar"}}}
            ],
            "arguments": {"game": ["--child-flag"]}
        }));
        let req = LaunchRequest {
            game_dir: game_dir.clone(),
            version_id: "child".into(),
            java_override: Some(java.display().to_string()),
            account: offline_account("Tester").unwrap(),
            memory_mb: None,
            width: None,
            height: None,
        };
        let plan = build_plan_with(&req, OsKind::Windows, "10.0.19045", &launch_features(None, None)).unwrap();
        assert_eq!(plan.main_class, "com.example.KnotMain");
        assert_eq!(plan.version_id, "child");
        // client jar falls back to the parent's jar
        assert!(plan.classpath.iter().any(|p| p.ends_with("parent.jar")), "{:?}", plan.classpath);
        assert!(plan.classpath.iter().any(|p| p.ends_with("mod-2.0.jar")));
        let pos = |flag: &str| plan.args.iter().position(|a| a == flag).unwrap();
        assert!(pos("--parent-flag") < pos("--child-flag"), "parent args must come first: {:?}", plan.args);
        assert!(plan.args.contains(&"Tester".to_string()));
        assert!(!plan.args.iter().any(|a| a.contains("${")));
        let _ = std::fs::remove_dir_all(&game_dir);
    }

    #[test]
    fn substitute_handles_unknown_and_adjacent_placeholders() {
        let mut vars = HashMap::new();
        vars.insert("a".to_string(), "A".to_string());
        vars.insert("b".to_string(), "B".to_string());
        assert_eq!(substitute("${a}${b}-x", &vars), "AB-x");
        assert_eq!(substitute("${a}${unknown}", &vars), "A${unknown}");
        assert_eq!(substitute("plain", &vars), "plain");
        assert_eq!(substitute("${unterminated", &vars), "${unterminated");
    }

    #[test]
    fn maven_coordinates_become_paths() {
        assert_eq!(
            maven_path_from_name("org.lwjgl:lwjgl:3.3.3").as_deref(),
            Some("org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3.jar")
        );
        assert_eq!(
            maven_path_from_name("org.lwjgl:lwjgl:3.3.3:natives-windows").as_deref(),
            Some("org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3-natives-windows.jar")
        );
        assert_eq!(maven_path_from_name("bad"), None);
    }
}
