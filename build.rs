fn main() {
    println!("cargo:rerun-if-changed=ui/app.slint");
    // Slint embeds these at compile time; rebuild when any of them change.
    if let Ok(entries) = std::fs::read_dir("ui/fonts") {
        for entry in entries.flatten() {
            println!("cargo:rerun-if-changed={}", entry.path().display());
        }
    }
    if let Ok(entries) = std::fs::read_dir("ui/icons") {
        for entry in entries.flatten() {
            println!("cargo:rerun-if-changed={}", entry.path().display());
        }
    }
    // Recompile when OAuth credentials baked into the binary change.
    println!("cargo:rerun-if-env-changed=FERRUM_MS_CLIENT_ID");
    println!("cargo:rerun-if-env-changed=FERRUM_GOOGLE_CLIENT_ID");
    println!("cargo:rerun-if-env-changed=FERRUM_GOOGLE_CLIENT_SECRET");
    embed_windows_icon();
    slint_build::compile("ui/app.slint").expect("compiling ui/app.slint");
}

/// Embeds `ui/icons/ferrum.ico` as the executable's icon resource so Explorer,
/// the taskbar and shortcuts show the iron ingot instead of the default icon.
/// Only applies to Windows targets; a missing resource compiler is a warning,
/// not a build failure.
fn embed_windows_icon() {
    println!("cargo:rerun-if-changed=ui/icons/ferrum.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let icon = manifest_dir.join("ui").join("icons").join("ferrum.ico");
    if !icon.is_file() {
        println!("cargo:warning=icon not found at {}, skipping executable icon", icon.display());
        return;
    }
    let out_dir = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());

    // The resource script refers to the icon by absolute path (backslashes
    // escaped for the RC string syntax).
    let rc_file = out_dir.join("ferrum.rc");
    let icon_escaped = icon.display().to_string().replace('\\', "\\\\");
    std::fs::write(&rc_file, format!("1 ICON \"{icon_escaped}\"\n")).unwrap();
    let res_file = out_dir.join("ferrum.res");

    let arch = match std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("x86_64") => "x64",
        Ok("aarch64") => "arm64",
        _ => "x86",
    };
    let rc = std::env::var_os("ProgramFiles(x86)")
        .map(std::path::PathBuf::from)
        .and_then(|kits| {
            let bin = kits.join("Windows Kits").join("10").join("bin");
            let mut candidates: Vec<_> = std::fs::read_dir(bin)
                .ok()?
                .flatten()
                .map(|entry| entry.path().join(arch).join("rc.exe"))
                .filter(|candidate| candidate.is_file())
                .collect();
            candidates.sort();
            candidates.pop()
        });

    let status = match rc {
        Some(rc) => std::process::Command::new(rc)
            .arg("/nologo")
            .arg("/fo")
            .arg(&res_file)
            .arg(&rc_file)
            .status(),
        None => std::process::Command::new("rc.exe")
            .arg("/nologo")
            .arg("/fo")
            .arg(&res_file)
            .arg(&rc_file)
            .status(),
    };

    match status {
        Ok(s) if s.success() && res_file.is_file() => {
            println!("cargo:rustc-link-arg-bins={}", res_file.display());
        }
        Ok(s) => println!("cargo:warning=rc.exe failed ({s}), skipping executable icon"),
        Err(e) => println!("cargo:warning=could not run rc.exe ({e}), skipping executable icon"),
    }
}
