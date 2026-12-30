//! Locating a Java runtime for the game. Prefers the runtime that ships inside
//! the game folder (downloaded by the official launcher for each game
//! version), then `JAVA_HOME`, common install locations and finally `PATH`.

use crate::version::OsKind;
use std::path::{Path, PathBuf};

/// Finds a Java executable.
///
/// * `override_path` wins when it is non-empty and exists.
/// * `component` is the `javaVersion.component` from the version manifest
///   (e.g. `java-runtime-epsilon`); the matching bundled runtime is searched
///   under `<game_dir>/runtime`.
pub fn find_java(
    game_dir: &Path,
    component: Option<&str>,
    override_path: Option<&str>,
    os: OsKind,
) -> Option<PathBuf> {
    let exe = format!("java{}", os.exe_suffix());

    if let Some(p) = override_path.map(str::trim).filter(|p| !p.is_empty()) {
        let path = PathBuf::from(p);
        let resolved = if path.is_dir() { path.join("bin").join(&exe) } else { path };
        return resolved.is_file().then_some(resolved);
    }

    // 1. Runtime bundled in the game folder for the requested component.
    if let Some(component) = component.filter(|c| !c.is_empty()) {
        if let Some(java) = find_bundled_runtime(game_dir, component, &exe, os) {
            return Some(java);
        }
    }

    // 2. JAVA_HOME.
    if let Some(home) = std::env::var_os("JAVA_HOME") {
        let candidate = PathBuf::from(home).join("bin").join(&exe);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    // 3. Any bundled runtime at all (useful when the manifest names a
    //    component that is not installed but another runtime is).
    if let Some(java) = find_any_bundled_runtime(game_dir, &exe) {
        return Some(java);
    }

    // 4. Well-known install directories.
    for candidate in common_java_locations(os) {
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    // 5. `java` on PATH.
    find_on_path(&exe)
}

fn find_bundled_runtime(game_dir: &Path, component: &str, exe: &str, os: OsKind) -> Option<PathBuf> {
    let root = game_dir.join("runtime").join(component);
    if !root.is_dir() {
        return None;
    }
    let os_dirs: &[&str] = match os {
        OsKind::Windows => &["windows", "windows-x64", "windows-x86", "windows-arm64"],
        OsKind::MacOs => &["macos", "macos-x64", "macos-arm64", "mac-os", "mac-os-x64", "mac-os-arm64"],
        OsKind::Linux => &["linux", "linux-x64", "linux-x86", "linux-arm64"],
    };
    let mut candidates: Vec<PathBuf> = Vec::new();
    for os_dir in os_dirs {
        candidates.push(root.join(os_dir).join(component).join("bin").join(exe));
        candidates.push(root.join(os_dir).join("bin").join(exe));
    }
    candidates.push(root.join(component).join("bin").join(exe));
    candidates.push(root.join("bin").join(exe));
    if let Some(found) = candidates.into_iter().find(|p| p.is_file()) {
        return Some(found);
    }
    // Unusual layout: look a few levels down for bin/java(.exe).
    walk_for_java(&root, exe, 4)
}

fn find_any_bundled_runtime(game_dir: &Path, exe: &str) -> Option<PathBuf> {
    let runtime_dir = game_dir.join("runtime");
    let rd = std::fs::read_dir(&runtime_dir).ok()?;
    let mut components: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    components.sort();
    for component_dir in components {
        if let Some(name) = component_dir.file_name().and_then(|n| n.to_str()) {
            if let Some(java) = find_bundled_runtime(game_dir, name, exe, OsKind::current()) {
                return Some(java);
            }
        }
    }
    None
}

fn walk_for_java(dir: &Path, exe: &str, depth: usize) -> Option<PathBuf> {
    if depth == 0 {
        return None;
    }
    let rd = std::fs::read_dir(dir).ok()?;
    let mut subdirs = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_dir() {
            // "bin" holds the executable; anything else is descended into.
            if entry.file_name() == "bin" {
                let candidate = path.join(exe);
                if candidate.is_file() {
                    return Some(candidate);
                }
            } else {
                subdirs.push(path);
            }
        }
    }
    subdirs.sort();
    for sub in subdirs {
        if let Some(found) = walk_for_java(&sub, exe, depth - 1) {
            return Some(found);
        }
    }
    None
}

fn common_java_locations(os: OsKind) -> Vec<PathBuf> {
    let mut out = Vec::new();
    #[cfg(target_os = "windows")]
    if os == OsKind::Windows {
        let bases = [
            std::env::var_os("ProgramFiles").map(PathBuf::from),
            std::env::var_os("ProgramFiles(x86)").map(PathBuf::from),
        ];
        let vendors = ["Java", "Eclipse Adoptium", "AdoptOpenJDK", "Microsoft", "Zulu", "BellSoft", "Amazon Corretto", "Semeru", "Azul"];
        for base in bases.into_iter().flatten() {
            for vendor in vendors {
                let vendor_dir = base.join(vendor);
                if let Ok(rd) = std::fs::read_dir(&vendor_dir) {
                    let mut dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
                    dirs.sort();
                    dirs.reverse();
                    for d in dirs {
                        out.push(d.join("bin").join("java.exe"));
                        // Microsoft ships jdk-17\bin\java.exe; Azul ships zulu-17\bin\java.exe
                        // Newer Oracle layouts nest under jdk-17.0.1\bin.
                    }
                }
            }
        }
    }
    let _ = os;
    out
}

fn find_on_path(exe: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(exe);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_runtime_layout_is_found() {
        let tmp = std::env::temp_dir().join(format!("ferrum-java-test-{}", std::process::id()));
        let bin = tmp.join("runtime").join("java-runtime-epsilon").join("windows").join("java-runtime-epsilon").join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let java = bin.join(if cfg!(windows) { "java.exe" } else { "java" });
        std::fs::write(&java, b"dummy").unwrap();
        let found = find_bundled_runtime(&tmp, "java-runtime-epsilon", &format!("java{}", OsKind::Windows.exe_suffix()), OsKind::Windows);
        assert_eq!(found, Some(java));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
