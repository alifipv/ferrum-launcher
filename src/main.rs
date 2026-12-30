//! Ferrum Launcher — a small Rust launcher that runs an existing Minecraft:
//! Java Edition installation straight from its game folder.

// Release builds use the Windows GUI subsystem so no console window appears.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod auth;
mod config;
mod download;
mod google;
mod java;
mod launch;
mod oauth;
mod skin;
mod version;

use auth::{Account, AccountKind};
use config::Settings;
use launch::LaunchRequest;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel, Weak};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

slint::include_modules!();

type SharedState = Arc<Mutex<Settings>>;

// ---------------------------------------------------------------------------
// GUI helpers
// ---------------------------------------------------------------------------

/// Adds a line to the top of the log panel (newest first, capped at 300).
fn push_log(weak: &Weak<AppWindow>, line: impl Into<String>) {
    let line = SharedString::from(line.into());
    let _ = weak.upgrade_in_event_loop(move |ui| {
        let mut lines: Vec<SharedString> = ui.get_log_lines().iter().collect();
        lines.insert(0, line);
        lines.truncate(300);
        ui.set_log_lines(ModelRc::new(VecModel::from(lines)));
    });
}

fn set_status(ui: &AppWindow, kind: &str, msg: impl Into<SharedString>) {
    ui.set_status_kind(kind.into());
    ui.set_status(msg.into());
}

fn apply_account(ui: &AppWindow, account: Option<&Account>) {
    match account {
        Some(a) => {
            ui.set_account_name(a.name.clone().into());
            let (kind, detail) = match a.kind {
                AccountKind::Microsoft => ("microsoft", "Microsoft account".to_string()),
                AccountKind::Google => {
                    let text = if a.email.trim().is_empty() {
                        "Google synced profile".to_string()
                    } else {
                        format!("Google ({})", a.email)
                    };
                    ("google", text)
                }
                AccountKind::Offline => ("offline", "Offline profile".to_string()),
            };
            ui.set_account_kind(kind.into());
            ui.set_account_detail(detail.into());
            ui.set_signed_in(true);
        }
        None => {
            ui.set_account_kind("none".into());
            ui.set_account_name("No account selected".into());
            ui.set_account_detail("Choose Offline, Microsoft, or Google to play.".into());
            ui.set_signed_in(false);
        }
    }
}

/// Builds the 64x64 preview image shown in the settings dialog.
fn skin_preview_image(settings: &Settings) -> Option<slint::Image> {
    let path = settings.offline_skin_path.trim();
    if path.is_empty() {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let image = skin::decode_skin(&bytes).ok()?;
    let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
        image.as_raw(),
        image.width(),
        image.height(),
    );
    Some(slint::Image::from_rgba8(buffer))
}

/// Refreshes the offline-skin section of the settings dialog.
fn refresh_skin_ui(ui: &AppWindow, st: &Settings) {
    let model = skin::SkinModel::parse(&st.offline_skin_model);
    ui.set_skin_model(model.as_str().into());
    match skin_preview_image(st) {
        Some(image) => {
            ui.set_skin_preview(image);
            ui.set_skin_has(true);
        }
        None => {
            ui.set_skin_preview(slint::Image::default());
            ui.set_skin_has(false);
        }
    }
    let has = ui.get_skin_has();
    let name = ui.get_offline_name().trim().to_string();
    let hint = if !has {
        "Pick a 64x64 skin PNG (64x32 also works). Applied locally on offline launches."
            .to_string()
    } else {
        match auth::offline_account(&name) {
            Ok(acc) => {
                let default_model = skin::default_model_for_uuid(&acc.uuid);
                if default_model != model {
                    format!(
                        "Converted from {} to {} on launch to match '{name}'.",
                        model.label(),
                        default_model.label()
                    )
                } else {
                    format!(
                        "Matches the {} arm model for '{name}'.",
                        default_model.label()
                    )
                }
            }
            Err(_) => "Enter a valid offline username on the Play screen to preview arm matching."
                .to_string(),
        }
    };
    ui.set_skin_hint(hint.into());
}

/// Refreshes the Google Drive section of the Settings view.
fn refresh_google_ui(ui: &AppWindow, st: &Settings, status: &str, is_error: bool) {
    let signed_in = !st.google_refresh_token.trim().is_empty();
    ui.set_google_signed_in(signed_in);
    ui.set_google_account(if signed_in { st.google_email.clone() } else { String::new() }.into());
    ui.set_google_status(status.into());
    ui.set_google_status_error(is_error);
}

fn update_java_info(ui: &AppWindow, game_dir: &str, version_id: &str) {
    let info = launch::java_info(Path::new(game_dir), version_id, &ui.get_java_path());
    ui.set_java_info(info.into());
}

/// Rescans the versions folder in the background and updates the list.
/// When `select` names a version that exists, that one becomes selected.
fn refresh_versions_select(weak: &Weak<AppWindow>, announce: bool, select: Option<String>) {
    let Some(ui) = weak.upgrade() else {
        return;
    };
    let game_dir = ui.get_game_dir().trim().to_string();
    let weak2 = weak.clone();
    std::thread::spawn(move || {
        let entries = version::list_versions(Path::new(&game_dir));
        let names: Vec<SharedString> = entries
            .iter()
            .map(|e| SharedString::from(e.id.clone()))
            .collect();
        let count = names.len();
        let dir = game_dir.clone();
        let _ = weak2.upgrade_in_event_loop(move |ui| {
            let prev = ui.get_selected_version();
            let wanted = select
                .as_deref()
                .and_then(|id| names.iter().position(|n| n.as_str() == id));
            ui.set_versions(ModelRc::new(VecModel::from(names.clone())));
            let sel = match wanted {
                Some(i) => i as i32,
                None if prev >= 0 && (prev as usize) < count => prev,
                None if count > 0 => 0,
                None => -1,
            };
            ui.set_selected_version(sel);
            if count == 0 {
                ui.set_java_info("".into());
                if announce {
                    set_status(&ui, "neutral", format!("No versions found in {dir}"));
                }
            } else {
                let id = names[sel as usize].to_string();
                update_java_info(&ui, &dir, &id);
                if announce {
                    let noun = if count == 1 { "version" } else { "versions" };
                    set_status(&ui, "neutral", format!("Found {count} {noun}"));
                }
            }
        });
    });
}

fn refresh_versions(weak: &Weak<AppWindow>, announce: bool) {
    refresh_versions_select(weak, announce, None);
}

/// Rebuilds the install dialog's version list from a manifest using the
/// dialog's current filter and snapshot toggle.
fn apply_remote_list(ui: &AppWindow, manifest: &download::VersionManifest, filter: &str, snapshots: bool) {
    let versions: Vec<SharedString> = download::filter_versions(manifest, filter, snapshots)
        .into_iter()
        .map(|v| SharedString::from(v.id.clone()))
        .collect();
    let count = versions.len();
    let current = ui.get_remote_selected();
    let still_listed = versions.iter().any(|v| *v == current);
    ui.set_remote_versions(ModelRc::new(VecModel::from(versions)));
    if !still_listed {
        ui.set_remote_selected(SharedString::new());
    }
    let mut latest = if manifest.latest.release.is_empty() {
        String::new()
    } else {
        format!("Latest release {}", manifest.latest.release)
    };
    if snapshots && !manifest.latest.snapshot.is_empty() {
        if !latest.is_empty() {
            latest.push_str(", ");
        }
        latest.push_str(&format!("snapshot {}", manifest.latest.snapshot));
    }
    let summary = if latest.is_empty() {
        format!("{count} versions available")
    } else {
        format!("{count} versions available ({latest})")
    };
    ui.set_remote_status(summary.into());
}

fn human_bytes(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= MB {
        format!("{:.1} MB", bytes as f64 / MB)
    } else {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    }
}

fn manifest_cache_path() -> Option<PathBuf> {
    Some(config::config_dir().join("version_manifest_v2.json"))
}

struct SignInSlot {
    next_id: u64,
    active: Option<(u64, Arc<AtomicBool>)>,
}

impl Default for SignInSlot {
    fn default() -> Self {
        Self {
            next_id: 0,
            active: None,
        }
    }
}

impl SignInSlot {
    /// Starts a new sign-in attempt, cancelling any prior active attempt.
    fn start(&mut self) -> (u64, Arc<AtomicBool>) {
        if let Some((_, prev)) = self.active.take() {
            prev.store(true, Ordering::Relaxed);
        }
        self.next_id += 1;
        let id = self.next_id;
        let cancel = Arc::new(AtomicBool::new(false));
        self.active = Some((id, cancel.clone()));
        (id, cancel)
    }

    /// Cancels the active sign-in attempt, returning `true` if one was active.
    fn cancel_active(&mut self) -> bool {
        if let Some((_, flag)) = self.active.take() {
            flag.store(true, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    fn is_current(&self, id: u64) -> bool {
        self.active.as_ref().is_some_and(|(cur, _)| *cur == id)
    }

    /// Completes `id` and clears the active slot if `id` is still current.
    fn finish(&mut self, id: u64) -> bool {
        if self.is_current(id) {
            self.active = None;
            true
        } else {
            false
        }
    }
}

type SharedSignInSlot = Arc<Mutex<SignInSlot>>;

/// Runs cleanup if dropped before `disarm()` (for example, on thread panic).
struct CleanupGuard(Option<Box<dyn FnOnce() + Send>>);

impl CleanupGuard {
    fn new(f: impl FnOnce() + Send + 'static) -> Self {
        Self(Some(Box::new(f)))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

fn populate_settings_ui(ui: &AppWindow, state: &SharedState) {
    let st = state.lock().unwrap().clone();
    ui.set_game_dir(st.game_dir.clone().into());
    ui.set_java_path(st.java_path.clone().into());
    ui.set_client_id(st.client_id.clone().into());
    ui.set_google_client_id(st.google_client_id.clone().into());
    ui.set_google_client_secret(st.google_client_secret.clone().into());
    let (status, is_err) = if ui.get_google_signing_in() {
        (ui.get_google_status().to_string(), ui.get_google_status_error())
    } else if st.google_refresh_token.trim().is_empty() {
        ("Not signed in to Google Drive.".to_string(), false)
    } else {
        (format!("Signed in as {}.", st.google_email), false)
    };
    refresh_google_ui(ui, &st, &status, is_err);
    refresh_skin_ui(ui, &st);
    ui.set_skin_status("".into());
}

fn save_settings_from_ui(ui: &AppWindow, state: &SharedState, weak: &Weak<AppWindow>) {
    let new_dir = ui.get_game_dir().trim().to_string();
    let new_java = ui.get_java_path().trim().to_string();
    let dir_changed = {
        let mut st = state.lock().unwrap();
        let dir_changed = st.game_dir != new_dir;
        st.game_dir = new_dir.clone();
        st.java_path = new_java.clone();
        st.client_id = ui.get_client_id().trim().to_string();
        st.google_client_id = ui.get_google_client_id().trim().to_string();
        st.google_client_secret = ui.get_google_client_secret().trim().to_string();
        // A cleared credential field falls back to this build's default.
        config::fill_default_credentials(&mut st);
        ui.set_client_id(st.client_id.clone().into());
        ui.set_google_client_id(st.google_client_id.clone().into());
        ui.set_google_client_secret(st.google_client_secret.clone().into());
        if let Err(e) = config::save(&st) {
            push_log(weak, format!("Could not save settings: {e}"));
        }
        dir_changed
    };
    ui.set_game_dir(new_dir.clone().into());
    ui.set_java_path(new_java.into());
    if dir_changed {
        refresh_versions(weak, false);
    } else {
        let idx = ui.get_selected_version();
        if idx >= 0 {
            if let Some(id) = ui.get_versions().row_data(idx as usize) {
                update_java_info(ui, &new_dir, &id);
            }
        }
    }
}

fn fetch_remote_versions(
    weak: &Weak<AppWindow>,
    manifest_state: &Arc<Mutex<Option<download::VersionManifest>>>,
) {
    let Some(ui) = weak.upgrade() else { return };
    if ui.get_remote_loading() {
        return;
    }
    ui.set_remote_status("Loading version list from Mojang…".into());
    ui.set_remote_loading(true);
    ui.set_remote_failed(false);
    let weak2 = weak.clone();
    let manifest_state = manifest_state.clone();
    std::thread::spawn(move || {
        let result = download::fetch_manifest(manifest_cache_path().as_deref());
        let weak3 = weak2.clone();
        let _ = weak2.upgrade_in_event_loop(move |ui| {
            ui.set_remote_loading(false);
            match result {
                Ok(manifest) => {
                    let filter = ui.get_remote_filter().to_string();
                    let snapshots = ui.get_remote_snapshots();
                    apply_remote_list(&ui, &manifest, &filter, snapshots);
                    *manifest_state.lock().unwrap() = Some(manifest);
                }
                Err(e) => {
                    let text = format!("Could not load version list: {e:#}");
                    ui.set_remote_failed(true);
                    ui.set_remote_status("Version list unavailable".into());
                    push_log(&weak3, text);
                }
            }
        });
    });
}

fn cancel_ms_sign_in(ui: &AppWindow, slot: &SharedSignInSlot, weak: &Weak<AppWindow>) -> bool {
    let was_active = slot.lock().unwrap_or_else(|e| e.into_inner()).cancel_active();
    if was_active || ui.get_ms_pending() {
        ui.set_ms_pending(false);
        set_status(ui, "neutral", "Microsoft sign-in cancelled");
        push_log(weak, "Microsoft sign-in cancelled");
        true
    } else {
        false
    }
}

fn cancel_google_sign_in(ui: &AppWindow, slot: &SharedSignInSlot, weak: &Weak<AppWindow>) -> bool {
    let was_active = slot.lock().unwrap_or_else(|e| e.into_inner()).cancel_active();
    if was_active || ui.get_google_signing_in() {
        ui.set_google_signing_in(false);
        ui.set_google_busy(false);
        set_status(ui, "neutral", "Google sign-in cancelled");
        ui.set_google_status("Google sign-in cancelled.".into());
        ui.set_google_status_error(false);
        push_log(weak, "Google sign-in cancelled");
        true
    } else {
        false
    }
}

fn truncate_for_log(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max).collect();
        format!("{cut} …")
    }
}

// ---------------------------------------------------------------------------
// GUI entry point
// ---------------------------------------------------------------------------

fn run_gui() -> Result<(), Box<dyn std::error::Error>> {
    let app = AppWindow::new()?;
    let state: SharedState = Arc::new(Mutex::new(config::load_or_init()));
    // Online version list (loaded when the install dialog opens) and the
    // cancellation flag for an in-progress install.
    let manifest_state: Arc<Mutex<Option<download::VersionManifest>>> = Arc::new(Mutex::new(None));
    let install_cancel = Arc::new(AtomicBool::new(false));

    {
        let st = state.lock().unwrap();
        app.set_game_dir(st.game_dir.clone().into());
        app.set_java_path(st.java_path.clone().into());
        app.set_client_id(st.client_id.clone().into());
        app.set_offline_name(st.offline_name.clone().into());
        // The Google button on the Account card needs these before Settings is opened.
        app.set_google_client_id(st.google_client_id.clone().into());
        app.set_google_client_secret(st.google_client_secret.clone().into());
        let google_status = if st.google_refresh_token.trim().is_empty() {
            "Not signed in to Google Drive.".to_string()
        } else {
            format!("Signed in as {}.", st.google_email)
        };
        refresh_google_ui(&app, &st, &google_status, false);
        let active = st.active_account().cloned();
        drop(st);
        apply_account(&app, active.as_ref());
        let initial_tab = match active.as_ref().map(|a| a.kind) {
            Some(AccountKind::Microsoft) => "microsoft",
            Some(AccountKind::Google) => "google",
            _ => "offline",
        };
        app.set_account_tab(initial_tab.into());
    }
    app.set_log_lines(ModelRc::new(VecModel::<SharedString>::from(Vec::new())));
    push_log(
        &app.as_weak(),
        format!(
            "Ferrum {} ready. Game folder: {}",
            env!("CARGO_PKG_VERSION"),
            app.get_game_dir()
        ),
    );
    refresh_versions(&app.as_weak(), false);

    // ---- Navigation & log controls ----
    app.on_switch_tab({
        let weak = app.as_weak();
        let state = state.clone();
        let manifest_state = manifest_state.clone();
        move |target| {
            let Some(ui) = weak.upgrade() else { return };
            let current = ui.get_active_tab().to_string();
            let target_str = target.to_string();
            if current == target_str {
                return;
            }
            if current == "settings" {
                save_settings_from_ui(&ui, &state, &weak);
            }
            if target_str == "settings" {
                populate_settings_ui(&ui, &state);
            } else if target_str == "install" {
                let needs_load = manifest_state.lock().unwrap().is_none();
                if needs_load {
                    fetch_remote_versions(&weak, &manifest_state);
                }
            }
            ui.set_active_tab(target);
        }
    });

    app.on_clear_log({
        let weak = app.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_log_lines(ModelRc::new(VecModel::<SharedString>::from(Vec::new())));
        }
    });

    // ---- Refresh versions ----
    app.on_refresh({
        let weak = app.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_busy() {
                return;
            }
            let dir = ui.get_game_dir().trim().to_string();
            {
                let mut st = state.lock().unwrap();
                st.game_dir = dir.clone();
                if let Err(e) = config::save(&st) {
                    push_log(&weak, format!("Could not save settings: {e}"));
                }
            }
            push_log(&weak, format!("Scanning {dir}"));
            refresh_versions(&weak, true);
        }
    });

    // ---- Browse for the game folder and Java executable ----
    app.on_browse_dir({
        let weak = app.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let start = ui.get_game_dir().trim().to_string();
            let weak2 = weak.clone();
            let state2 = state.clone();
            std::thread::spawn(move || {
                let mut dialog = rfd::FileDialog::new().set_title("Select your .minecraft folder");
                if Path::new(&start).is_dir() {
                    dialog = dialog.set_directory(&start);
                }
                let Some(folder) = dialog.pick_folder() else { return };
                let folder = folder.display().to_string();
                {
                    let mut st = state2.lock().unwrap();
                    st.game_dir = folder.clone();
                    let _ = config::save(&st);
                }
                let folder_for_ui = folder.clone();
                let _ = weak2.upgrade_in_event_loop(move |ui| {
                    ui.set_game_dir(folder_for_ui.into());
                });
                refresh_versions(&weak2, true);
            });
        }
    });

    app.on_browse_java({
        let weak = app.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            let current = ui.get_java_path().trim().to_string();
            let weak2 = weak.clone();
            let state2 = state.clone();
            std::thread::spawn(move || {
                let mut dialog = rfd::FileDialog::new().set_title("Select Java executable");
                if let Some(parent) = Path::new(&current).parent().filter(|p| p.is_dir()) {
                    dialog = dialog.set_directory(parent);
                }
                let Some(file) = dialog.pick_file() else { return };
                let path_str = file.display().to_string();
                {
                    let mut st = state2.lock().unwrap();
                    st.java_path = path_str.clone();
                    let _ = config::save(&st);
                }
                let _ = weak2.upgrade_in_event_loop(move |ui| {
                    ui.set_java_path(path_str.into());
                    let idx = ui.get_selected_version();
                    if idx >= 0 {
                        if let Some(id) = ui.get_versions().row_data(idx as usize) {
                            update_java_info(&ui, ui.get_game_dir().trim(), &id);
                        }
                    }
                });
            });
        }
    });

    app.on_clear_java({
        let weak = app.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            {
                let mut st = state.lock().unwrap();
                st.java_path.clear();
                let _ = config::save(&st);
            }
            ui.set_java_path("".into());
            let idx = ui.get_selected_version();
            if idx >= 0 {
                if let Some(id) = ui.get_versions().row_data(idx as usize) {
                    update_java_info(&ui, ui.get_game_dir().trim(), &id);
                }
            }
        }
    });

    // ---- A version was clicked ----
    app.on_version_picked({
        let weak = app.as_weak();
        move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            let Some(id) = ui.get_versions().row_data(idx.max(0) as usize) else {
                return;
            };
            update_java_info(&ui, ui.get_game_dir().trim(), &id);
            set_status(&ui, "neutral", format!("Selected {id}"));
        }
    });

    // ---- Delete the selected version ----
    app.on_delete_version({
        let weak = app.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_busy() || ui.get_installing() {
                return;
            }
            let idx = ui.get_selected_version();
            let Some(version_id) = ui
                .get_versions()
                .row_data(idx.max(0) as usize)
                .map(|s| s.to_string())
            else {
                set_status(&ui, "error", "Pick a version first");
                return;
            };
            let game_dir = ui.get_game_dir().trim().to_string();
            if game_dir.is_empty() || !Path::new(&game_dir).is_dir() {
                set_status(&ui, "error", format!("Game folder not found: {game_dir}"));
                return;
            }
            let weak2 = weak.clone();
            std::thread::spawn(move || {
                // Resolve the real folder through the same scan that built the
                // list, so the manifest id is never concatenated into a path.
                let Some(entry) = version::list_versions(Path::new(&game_dir))
                    .into_iter()
                    .find(|e| e.id == version_id)
                else {
                    let msg = format!("Version '{version_id}' is no longer installed");
                    let _ = weak2.upgrade_in_event_loop(move |ui| set_status(&ui, "error", msg));
                    refresh_versions(&weak2, false);
                    return;
                };
                let dir = entry.dir;
                let answer = rfd::MessageDialog::new()
                    .set_level(rfd::MessageLevel::Warning)
                    .set_title("Delete version")
                    .set_buttons(rfd::MessageButtons::YesNo)
                    .set_description(format!(
                        "Delete version '{version_id}'?\n\nThis permanently removes {} and everything inside it.\nSaves, resource packs and shared libraries are not touched.",
                        dir.display()
                    ))
                    .show();
                if !matches!(answer, rfd::MessageDialogResult::Yes) {
                    return;
                }
                match std::fs::remove_dir_all(&dir) {
                    Ok(()) => {
                        push_log(
                            &weak2,
                            format!("Deleted version '{version_id}' from {}", dir.display()),
                        );
                        let _ = weak2.upgrade_in_event_loop(move |ui| {
                            set_status(&ui, "success", format!("Deleted version '{version_id}'"));
                        });
                        refresh_versions(&weak2, false);
                    }
                    Err(e) => {
                        let msg = format!("Could not delete '{version_id}': {e}");
                        push_log(&weak2, msg.clone());
                        let _ = weak2.upgrade_in_event_loop(move |ui| set_status(&ui, "error", msg));
                    }
                }
            });
        }
    });

    // ---- Launch ----
    app.on_launch({
        let weak = app.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_busy() {
                return;
            }
            let idx = ui.get_selected_version();
            if idx < 0 {
                set_status(&ui, "error", "Pick a version first");
                return;
            }
            let Some(version_id) = ui.get_versions().row_data(idx as usize).map(|s| s.to_string())
            else {
                set_status(&ui, "error", "Pick a version first");
                return;
            };
            let game_dir = ui.get_game_dir().trim().to_string();
            if game_dir.is_empty() || !Path::new(&game_dir).is_dir() {
                set_status(&ui, "error", format!("Game folder not found: {game_dir}"));
                return;
            }
            let client_id = ui.get_client_id().trim().to_string();
            let java_override = ui.get_java_path().trim().to_string();
            let account = {
                let mut st = state.lock().unwrap();
                let mut dirty = false;
                if st.client_id != client_id {
                    st.client_id = client_id.clone();
                    dirty = true;
                }
                if st.game_dir != game_dir {
                    st.game_dir = game_dir.clone();
                    dirty = true;
                }
                if st.java_path != java_override {
                    st.java_path = java_override.clone();
                    dirty = true;
                }
                if dirty {
                    let _ = config::save(&st);
                }
                st.active_account().cloned()
            };
            let Some(account) = account else {
                set_status(
                    &ui,
                    "error",
                    "Choose Offline, Microsoft, or Google in the Account panel first",
                );
                return;
            };

            ui.set_launching(true);
            ui.set_busy(true);
            set_status(&ui, "working", format!("Preparing {version_id}…"));
            push_log(
                &weak,
                format!(
                    "Launching '{version_id}' as {} ({})",
                    account.name,
                    match account.kind {
                        AccountKind::Microsoft => "Microsoft account",
                        AccountKind::Google => "Google-synced offline profile",
                        AccountKind::Offline => "offline profile",
                    }
                ),
            );

            let weak2 = weak.clone();
            let state2 = state.clone();
            std::thread::spawn(move || {
                let mut guard = CleanupGuard::new({
                    let weak = weak2.clone();
                    move || {
                        let _ = weak.upgrade_in_event_loop(|ui| {
                            ui.set_launching(false);
                            ui.set_busy(false);
                        });
                    }
                });
                let result: Result<(), String> = (|| {
                    // Keep the Microsoft session token fresh before starting.
                    let mut account = account;
                    if account.kind == AccountKind::Microsoft {
                        let w = weak2.clone();
                        let fresh = auth::ensure_fresh(&account, &|line| push_log(&w, line))
                            .map_err(|e| format!("{e:#}"))?;
                        if fresh != account {
                            account = fresh.clone();
                            let mut st = state2.lock().unwrap();
                            st.set_active(&fresh);
                            let _ = config::save(&st);
                            push_log(&weak2, "Microsoft session refreshed");
                        }
                    }

                    // Offline skin: refresh (or clean up) the generated resource pack.
                    {
                        let (skin_png, skin_model) = {
                            let st = state2.lock().unwrap();
                            let path = st.offline_skin_path.trim();
                            let png = if path.is_empty() { None } else { std::fs::read(path).ok() };
                            (png, skin::SkinModel::parse(&st.offline_skin_model))
                        };
                        let offline_uuid = if account.kind != AccountKind::Microsoft {
                            Some(account.uuid.as_str())
                        } else {
                            None
                        };
                        match skin::apply_for_launch(
                            Path::new(&game_dir),
                            &version_id,
                            offline_uuid,
                            skin_png.as_deref(),
                            skin_model,
                        ) {
                            Ok(Some(report)) => push_log(&weak2, format!("Skin: {}", report.describe())),
                            Ok(None) => {}
                            Err(e) => push_log(&weak2, format!("Note: offline skin was not applied: {e:#}")),
                        }
                    }

                    let req = LaunchRequest {
                        game_dir: PathBuf::from(&game_dir),
                        version_id: version_id.clone(),
                        java_override: (!java_override.is_empty()).then(|| java_override.clone()),
                        account,
                        memory_mb: None,
                        width: None,
                        height: None,
                    };
                    let plan = launch::build_plan(&req).map_err(|e| format!("{e:#}"))?;

                    push_log(&weak2, format!("Java: {}", plan.program.display()));
                    push_log(
                        &weak2,
                        format!(
                            "Main class: {} · {} classpath entries",
                            plan.main_class,
                            plan.classpath.len()
                        ),
                    );
                    for w in &plan.warnings {
                        push_log(&weak2, format!("Note: {w}"));
                    }
                    push_log(&weak2, format!("Command: {}", truncate_for_log(&plan.describe(), 4000)));

                    let w = weak2.clone();
                    let mut child = launch::spawn(&plan, move |line| push_log(&w, line))
                        .map_err(|e| format!("{e:#}"))?;
                    let pid = child.id();
                    push_log(&weak2, format!("Minecraft is starting (pid {pid})"));
                    let _ = weak2.upgrade_in_event_loop(move |ui| {
                        ui.set_status(format!("Minecraft is running (pid {pid})…").into());
                    });

                    let status = child
                        .wait()
                        .map_err(|e| format!("waiting for Minecraft to exit: {e}"))?;
                    push_log(&weak2, format!("Minecraft exited ({status})"));
                    let _ = weak2.upgrade_in_event_loop(move |ui| {
                        set_status(&ui, "neutral", format!("Minecraft closed ({status})"));
                    });
                    Ok(())
                })();

                guard.disarm();
                if let Err(e) = result {
                    push_log(&weak2, format!("Launch failed: {e}"));
                    let _ = weak2.upgrade_in_event_loop(move |ui| {
                        set_status(&ui, "error", format!("Launch failed: {e}"));
                    });
                }
                let _ = weak2.upgrade_in_event_loop(|ui| {
                    ui.set_launching(false);
                    ui.set_busy(false);
                });
            });
        }
    });

    // ---- Cancel a pending browser sign-in ----
    let ms_slot: SharedSignInSlot = Arc::new(Mutex::new(SignInSlot::default()));
    let google_slot: SharedSignInSlot = Arc::new(Mutex::new(SignInSlot::default()));
    app.on_cancel_ms({
        let weak = app.as_weak();
        let slot = ms_slot.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            cancel_ms_sign_in(&ui, &slot, &weak);
        }
    });
    app.on_cancel_google({
        let weak = app.as_weak();
        let slot = google_slot.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            cancel_google_sign_in(&ui, &slot, &weak);
        }
    });

    // ---- Microsoft sign-in (browser loopback OAuth + PKCE) ----
    app.on_sign_in_ms({
        let weak = app.as_weak();
        let state = state.clone();
        let slot = ms_slot.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_ms_pending() || ui.get_busy() || ui.get_google_signing_in() {
                return;
            }
            let client_id = ui.get_client_id().trim().to_string();
            if client_id.is_empty() {
                set_status(
                    &ui,
                    "error",
                    "Add an Azure client ID in Settings before signing in with Microsoft",
                );
                push_log(
                    &weak,
                    "Microsoft sign-in needs an Azure client ID in Settings.",
                );
                return;
            }
            {
                let mut st = state.lock().unwrap();
                st.client_id = client_id.clone();
                let _ = config::save(&st);
            }
            let (attempt_id, cancel) = slot.lock().unwrap().start();
            ui.set_ms_pending(true);
            set_status(&ui, "working", "Waiting for Microsoft sign-in in your browser…");
            push_log(&weak, "Opening Microsoft account chooser in your browser…");

            let weak2 = weak.clone();
            let state2 = state.clone();
            let slot2 = slot.clone();
            std::thread::spawn(move || {
                let mut guard = CleanupGuard::new({
                    let weak = weak2.clone();
                    let slot = slot2.clone();
                    move || {
                        if slot.lock().unwrap_or_else(|e| e.into_inner()).finish(attempt_id) {
                            let _ = weak.upgrade_in_event_loop(|ui| {
                                ui.set_ms_pending(false);
                                set_status(&ui, "error", "Sign-in failed unexpectedly");
                            });
                        }
                    }
                });
                let log_weak = weak2.clone();
                let result: Result<Account, String> = (|| {
                    let ms = auth::sign_in_browser(&client_id, &cancel, &|url| {
                        push_log(&log_weak, format!("Microsoft sign-in URL: {url}"));
                    })
                    .map_err(|e| format!("{e:#}"))?;
                    if !slot2.lock().unwrap().is_current(attempt_id) {
                        return Err("Microsoft sign-in was cancelled".to_string());
                    }
                    push_log(
                        &weak2,
                        "Microsoft account authorized. Signing in to Xbox Live and Minecraft services…",
                    );
                    auth::complete_login(&ms, &client_id).map_err(|e| format!("{e:#}"))
                })();

                match result {
                    Ok(account) => {
                        if !slot2.lock().unwrap().is_current(attempt_id) {
                            guard.disarm();
                            return;
                        }
                        {
                            let mut st = state2.lock().unwrap();
                            st.set_active(&account);
                            let _ = config::save(&st);
                        }
                        if !slot2.lock().unwrap().finish(attempt_id) {
                            guard.disarm();
                            return;
                        }
                        guard.disarm();
                        push_log(
                            &weak2,
                            format!("Signed in as {} (Microsoft account)", account.name),
                        );
                        let name = account.name.clone();
                        let acc_for_ui = account.clone();
                        let _ = weak2.upgrade_in_event_loop(move |ui| {
                            ui.set_ms_pending(false);
                            apply_account(&ui, Some(&acc_for_ui));
                            set_status(&ui, "success", format!("Signed in as {name}"));
                        });
                    }
                    Err(e) => {
                        if !slot2.lock().unwrap().finish(attempt_id) {
                            guard.disarm();
                            return;
                        }
                        guard.disarm();
                        push_log(&weak2, format!("Sign-in failed: {e}"));
                        let _ = weak2.upgrade_in_event_loop(move |ui| {
                            ui.set_ms_pending(false);
                            set_status(&ui, "error", format!("Sign-in failed: {e}"));
                        });
                    }
                }
            });
        }
    });

    // ---- Settings view: open / close ----
    app.on_open_settings({
        let weak = app.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            populate_settings_ui(&ui, &state);
            ui.set_active_tab("settings".into());
        }
    });

    app.on_close_settings({
        let weak = app.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            save_settings_from_ui(&ui, &state, &weak);
            ui.set_active_tab("play".into());
        }
    });

    // ---- Offline skin picker ----
    app.on_skin_pick({
        let weak = app.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_google_busy() {
                return;
            }
            let weak2 = weak.clone();
            let state2 = state.clone();
            std::thread::spawn(move || {
                let picked = rfd::FileDialog::new()
                    .set_title("Choose a Minecraft skin PNG")
                    .add_filter("PNG image", &["png"])
                    .pick_file();
                let Some(path) = picked else { return };
                let result: Result<String, String> = (|| {
                    let bytes = std::fs::read(&path)
                        .map_err(|e| format!("reading {}: {e}", path.display()))?;
                    let image = skin::decode_skin(&bytes).map_err(|e| format!("{e:#}"))?;
                    let png = skin::encode_skin(&image).map_err(|e| format!("{e:#}"))?;
                    let dest = skin::managed_skin_path();
                    if let Some(parent) = dest.parent() {
                        std::fs::create_dir_all(parent)
                            .map_err(|e| format!("creating {}: {e}", parent.display()))?;
                    }
                    std::fs::write(&dest, &png).map_err(|e| format!("saving skin: {e}"))?;
                    let mut st = state2.lock().unwrap();
                    st.offline_skin_path = dest.display().to_string();
                    if st.offline_skin_model.trim().is_empty() {
                        st.offline_skin_model = "wide".into();
                    }
                    config::save(&st).map_err(|e| format!("saving settings: {e}"))?;
                    Ok(format!("Skin loaded from {}", path.display()))
                })();
                let _ = weak2.upgrade_in_event_loop(move |ui| {
                    let st = state2.lock().unwrap().clone();
                    match result {
                        Ok(msg) => {
                            refresh_skin_ui(&ui, &st);
                            ui.set_skin_status(msg.into());
                        }
                        Err(e) => ui.set_skin_status(format!("Skin not changed: {e}").into()),
                    }
                });
            });
        }
    });

    app.on_skin_model_changed({
        let weak = app.as_weak();
        let state = state.clone();
        move |value: SharedString| {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_google_busy() {
                return;
            }
            let model = skin::SkinModel::parse(&value);
            let st = {
                let mut st = state.lock().unwrap();
                st.offline_skin_model = model.as_str().to_string();
                let _ = config::save(&st);
                st.clone()
            };
            refresh_skin_ui(&ui, &st);
        }
    });

    app.on_skin_remove({
        let weak = app.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_google_busy() {
                return;
            }
            let st = {
                let mut st = state.lock().unwrap();
                let old = st.offline_skin_path.trim().to_string();
                if !old.is_empty() {
                    let _ = std::fs::remove_file(&old);
                }
                let _ = std::fs::remove_file(skin::managed_skin_path());
                st.offline_skin_path.clear();
                st.offline_skin_model.clear();
                let _ = config::save(&st);
                st.clone()
            };
            refresh_skin_ui(&ui, &st);
            ui.set_skin_status(
                "Skin removed. The offline profile will look like a default player again.".into(),
            );
        }
    });

    // ---- Google Drive profile sync ----
    app.on_google_sign_in({
        let weak = app.as_weak();
        let state = state.clone();
        let slot = google_slot.clone();
        // `use_as_account` is true for the Account card button.
        move |use_as_account: bool| {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_google_busy() || ui.get_ms_pending() || ui.get_busy() {
                return;
            }
            let client_id = ui.get_google_client_id().trim().to_string();
            let client_secret = ui.get_google_client_secret().trim().to_string();
            if client_id.is_empty() || client_secret.is_empty() {
                ui.set_google_status(
                    "Enter your Google OAuth client ID and client secret first.".into(),
                );
                ui.set_google_status_error(true);
                set_status(
                    &ui,
                    "error",
                    "Add your Google client ID and secret in Settings first",
                );
                push_log(
                    &weak,
                    "Google sign-in needs a Google OAuth client ID and client secret in Settings.",
                );
                return;
            }
            {
                let mut st = state.lock().unwrap();
                st.google_client_id = client_id.clone();
                st.google_client_secret = client_secret.clone();
                st.client_id = ui.get_client_id().trim().to_string();
                let _ = config::save(&st);
            }
            let (attempt_id, cancel) = slot.lock().unwrap().start();
            let typed_name = ui.get_offline_name().trim().to_string();
            ui.set_google_busy(true);
            ui.set_google_signing_in(true);
            ui.set_google_status_error(false);
            set_status(&ui, "working", "Waiting for Google sign-in in your browser…");
            ui.set_google_status("Opening Google sign-in in your browser…".into());
            push_log(
                &weak,
                "Google sign-in: approve access in the browser window (the URL is logged below as a fallback).",
            );
            let weak2 = weak.clone();
            let state2 = state.clone();
            let slot2 = slot.clone();
            std::thread::spawn(move || {
                let mut guard = CleanupGuard::new({
                    let weak = weak2.clone();
                    let slot = slot2.clone();
                    move || {
                        if slot.lock().unwrap_or_else(|e| e.into_inner()).finish(attempt_id) {
                            let _ = weak.upgrade_in_event_loop(|ui| {
                                ui.set_google_busy(false);
                                ui.set_google_signing_in(false);
                                ui.set_google_status_error(true);
                                set_status(&ui, "error", "Google sign-in failed unexpectedly");
                                ui.set_google_status("Google sign-in failed unexpectedly.".into());
                            });
                        }
                    }
                });
                let log_weak = weak2.clone();
                let result: Result<(String, bool), String> = (|| {
                    let token = google::sign_in(&client_id, &client_secret, &cancel, &|url| {
                        push_log(&log_weak, format!("Google sign-in URL: {url}"));
                    })
                    .map_err(|e| format!("{e:#}"))?;
                    if !slot2.lock().unwrap().is_current(attempt_id) {
                        return Err("Google sign-in was cancelled".to_string());
                    }
                    let refresh = token
                        .refresh_token
                        .clone()
                        .ok_or_else(|| "Google did not return a refresh token".to_string())?;
                    let email = if token.email.is_empty() {
                        "Google account".to_string()
                    } else {
                        token.email.clone()
                    };
                    {
                        let mut st = state2.lock().unwrap();
                        if !slot2.lock().unwrap().is_current(attempt_id) {
                            return Err("Google sign-in was cancelled".to_string());
                        }
                        st.google_email = email.clone();
                        st.google_refresh_token = refresh.clone();
                        // From Settings this is only Drive sync, so keep a Microsoft account active.
                        let keep_microsoft = !use_as_account
                            && st.active_account().is_some_and(Account::is_microsoft);
                        if !keep_microsoft {
                            let suggested = google::suggested_username(&email, &token.name);
                            let wanted = if typed_name.is_empty() || typed_name == "Player" {
                                suggested.as_str()
                            } else {
                                typed_name.as_str()
                            };
                            let account = auth::google_account(wanted, &email)
                                .or_else(|_| auth::google_account(&suggested, &email))
                                .map_err(|e| format!("{e:#}"))?;
                            st.offline_name = account.name.clone();
                            st.set_active(&account);
                        }
                        config::save(&st).map_err(|e| format!("saving settings: {e}"))?;
                    }
                    let has_backup =
                        google::has_backup(&client_id, &client_secret, &refresh).unwrap_or(false);
                    Ok((email, has_backup))
                })();
                match result {
                    Ok((email, has_backup)) => {
                        if !slot2.lock().unwrap().finish(attempt_id) {
                            guard.disarm();
                            return;
                        }
                        guard.disarm();
                        push_log(&weak2, format!("Signed in to Google as {email}"));
                        let st = state2.lock().unwrap().clone();
                        let _ = weak2.upgrade_in_event_loop(move |ui| {
                            ui.set_google_busy(false);
                            ui.set_google_signing_in(false);
                            ui.set_google_status_error(false);
                            ui.set_offline_name(st.offline_name.clone().into());
                            apply_account(&ui, st.active_account());
                            set_status(&ui, "success", format!("Signed in to Google as {email}"));
                            ui.set_google_signed_in(true);
                            ui.set_google_account(email.clone().into());
                            let msg = if has_backup {
                                format!("Signed in as {email}. A profile backup exists in Google Drive. Click Restore to apply it.")
                            } else {
                                format!("Signed in as {email}. No backup yet. Click Back up to save your offline identity and skin.")
                            };
                            ui.set_google_status(msg.into());
                        });
                    }
                    Err(e) => {
                        if !slot2.lock().unwrap().finish(attempt_id) {
                            guard.disarm();
                            return;
                        }
                        guard.disarm();
                        push_log(&weak2, format!("Google sign-in failed: {e}"));
                        let _ = weak2.upgrade_in_event_loop(move |ui| {
                            ui.set_google_busy(false);
                            ui.set_google_signing_in(false);
                            ui.set_google_status_error(true);
                            set_status(&ui, "error", format!("Google sign-in failed: {e}"));
                            ui.set_google_status(format!("Google sign-in failed: {e}").into());
                        });
                    }
                }
            });
        }
    });

    app.on_google_sign_out({
        let weak = app.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_google_busy() {
                return;
            }
            {
                let mut st = state.lock().unwrap();
                st.google_email.clear();
                st.google_refresh_token.clear();
                let _ = config::save(&st);
            }
            ui.set_google_signed_in(false);
            ui.set_google_account("".into());
            ui.set_google_status_error(false);
            ui.set_google_status(
                "Signed out of Google Drive. Your Drive backup is kept.".into(),
            );
        }
    });

    app.on_google_backup({
        let weak = app.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_google_busy() {
                return;
            }
            let (client_id, client_secret, refresh, name, payload) = {
                let st = state.lock().unwrap();
                let client_id = st.google_client_id.trim().to_string();
                let client_secret = st.google_client_secret.trim().to_string();
                let refresh = st.google_refresh_token.trim().to_string();
                if client_id.is_empty() || client_secret.is_empty() || refresh.is_empty() {
                    ui.set_google_status_error(true);
                    ui.set_google_status(
                        "Sign in with Google first (client ID and secret are required).".into(),
                    );
                    return;
                }
                let name = st.offline_name.trim().to_string();
                let account = match auth::offline_account(&name) {
                    Ok(a) => a,
                    Err(e) => {
                        ui.set_google_status_error(true);
                        ui.set_google_status(format!("Cannot back up: {e}").into());
                        return;
                    }
                };
                let skin_bytes = if st.offline_skin_path.trim().is_empty() {
                    None
                } else {
                    std::fs::read(st.offline_skin_path.trim()).ok()
                };
                let backup = google::ProfileBackup {
                    version: google::ProfileBackup::CURRENT_VERSION,
                    offline_name: account.name.clone(),
                    offline_uuid: account.uuid.clone(),
                    skin_png_base64: skin_bytes.as_deref().map(google::b64_encode).unwrap_or_default(),
                    skin_model: if skin_bytes.is_some() {
                        skin::SkinModel::parse(&st.offline_skin_model).as_str().to_string()
                    } else {
                        String::new()
                    },
                    memory_mb: st.memory_mb,
                    saved_at: google::now_unix(),
                };
                let bytes = match backup.to_json() {
                    Ok(b) => b,
                    Err(e) => {
                        ui.set_google_status_error(true);
                        ui.set_google_status(format!("Cannot back up: {e:#}").into());
                        return;
                    }
                };
                (client_id, client_secret, refresh, account.name, bytes)
            };
            ui.set_google_busy(true);
            ui.set_google_status_error(false);
            ui.set_google_status("Backing up profile to Google Drive…".into());
            let weak2 = weak.clone();
            std::thread::spawn(move || {
                let mut guard = CleanupGuard::new({
                    let weak = weak2.clone();
                    move || {
                        let _ = weak.upgrade_in_event_loop(|ui| ui.set_google_busy(false));
                    }
                });
                let result = google::backup_profile(&client_id, &client_secret, &refresh, &payload)
                    .map_err(|e| format!("{e:#}"));
                guard.disarm();
                match result {
                    Ok(()) => {
                        push_log(
                            &weak2,
                            format!("Backed up offline profile '{name}' to Google Drive"),
                        );
                        let _ = weak2.upgrade_in_event_loop(move |ui| {
                            ui.set_google_busy(false);
                            ui.set_google_status_error(false);
                            ui.set_google_status(
                                format!("Backed up profile '{name}' to Google Drive.")
                                    .into(),
                            );
                        });
                    }
                    Err(e) => {
                        push_log(&weak2, format!("Google Drive backup failed: {e}"));
                        let _ = weak2.upgrade_in_event_loop(move |ui| {
                            ui.set_google_busy(false);
                            ui.set_google_status_error(true);
                            ui.set_google_status(format!("Backup failed: {e}").into());
                        });
                    }
                }
            });
        }
    });

    app.on_google_restore({
        let weak = app.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_google_busy() {
                return;
            }
            let (client_id, client_secret, refresh) = {
                let st = state.lock().unwrap();
                (
                    st.google_client_id.trim().to_string(),
                    st.google_client_secret.trim().to_string(),
                    st.google_refresh_token.trim().to_string(),
                )
            };
            if client_id.is_empty() || client_secret.is_empty() || refresh.is_empty() {
                ui.set_google_status("Sign in with Google first.".into());
                return;
            }
            ui.set_google_busy(true);
            ui.set_google_status("Looking for a profile backup in Google Drive…".into());
            let weak2 = weak.clone();
            let state2 = state.clone();
            std::thread::spawn(move || {
                let mut guard = CleanupGuard::new({
                    let weak = weak2.clone();
                    move || {
                        let _ = weak.upgrade_in_event_loop(|ui| ui.set_google_busy(false));
                    }
                });
                let result: Result<Option<String>, String> = (|| {
                    let Some(bytes) =
                        google::restore_profile(&client_id, &client_secret, &refresh)
                            .map_err(|e| format!("{e:#}"))?
                    else {
                        return Ok(None);
                    };
                    let backup = google::ProfileBackup::from_json(&bytes)
                        .map_err(|e| format!("{e:#}"))?;
                    if backup.offline_name.trim().is_empty() {
                        return Err("the backup does not contain an offline username".to_string());
                    }
                    let email = state2.lock().unwrap().google_email.clone();
                    let account = auth::google_account(&backup.offline_name, &email)
                        .map_err(|e| format!("the backup's offline username is invalid: {e}"))?;
                    // Decode and validate the skin before changing any setting.
                    let skin = if backup.skin_png_base64.trim().is_empty() {
                        None
                    } else {
                        let raw = google::b64_decode(backup.skin_png_base64.trim())
                            .map_err(|e| format!("backup skin: {e:#}"))?;
                        let image = skin::decode_skin(&raw)
                            .map_err(|e| format!("backup skin: {e:#}"))?;
                        let png = skin::encode_skin(&image)
                            .map_err(|e| format!("backup skin: {e:#}"))?;
                        Some((png, skin::SkinModel::parse(&backup.skin_model).as_str().to_string()))
                    };
                    {
                        let mut st = state2.lock().unwrap();
                        st.offline_name = account.name.clone();
                        match skin {
                            Some((png, model)) => {
                                let dest = skin::managed_skin_path();
                                if let Some(parent) = dest.parent() {
                                    std::fs::create_dir_all(parent)
                                        .map_err(|e| format!("creating {}: {e}", parent.display()))?;
                                }
                                std::fs::write(&dest, &png)
                                    .map_err(|e| format!("saving restored skin: {e}"))?;
                                st.offline_skin_path = dest.display().to_string();
                                st.offline_skin_model = model;
                            }
                            None => {
                                st.offline_skin_path.clear();
                                st.offline_skin_model.clear();
                                let _ = std::fs::remove_file(skin::managed_skin_path());
                            }
                        }
                        st.memory_mb = backup.memory_mb;
                        st.set_active(&account);
                        config::save(&st).map_err(|e| format!("saving settings: {e}"))?;
                    }
                    Ok(Some(account.name))
                })();
                guard.disarm();
                match result {
                    Ok(Some(name)) => {
                        push_log(
                            &weak2,
                            format!("Restored offline profile '{name}' from Google Drive"),
                        );
                        let st = state2.lock().unwrap().clone();
                        let active = st.active_account().cloned();
                        let _ = weak2.upgrade_in_event_loop(move |ui| {
                            ui.set_google_busy(false);
                            ui.set_google_status_error(false);
                            ui.set_offline_name(st.offline_name.clone().into());
                            apply_account(&ui, active.as_ref());
                            refresh_skin_ui(&ui, &st);
                            ui.set_skin_status("Skin restored from Google Drive.".into());
                            ui.set_google_status(
                                format!("Restored profile '{name}' from Google Drive.")
                                    .into(),
                            );
                            set_status(&ui, "success", format!("Restored profile '{name}' from Google Drive"));
                        });
                    }
                    Ok(None) => {
                        let _ = weak2.upgrade_in_event_loop(move |ui| {
                            ui.set_google_busy(false);
                            ui.set_google_status_error(false);
                            ui.set_google_status(
                                "No profile backup found in this Google account. Click Back up first."
                                    .into(),
                            );
                        });
                    }
                    Err(e) => {
                        push_log(&weak2, format!("Google Drive restore failed: {e}"));
                        let _ = weak2.upgrade_in_event_loop(move |ui| {
                            ui.set_google_busy(false);
                            ui.set_google_status_error(true);
                            ui.set_google_status(format!("Restore failed: {e}").into());
                        });
                    }
                }
            });
        }
    });

    // ---- Offline profile ----
    app.on_use_offline({
        let weak = app.as_weak();
        let state = state.clone();
        let ms_slot = ms_slot.clone();
        let google_slot = google_slot.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_busy() {
                return;
            }
            let name = ui.get_offline_name().trim().to_string();
            match auth::offline_account(&name) {
                Ok(account) => {
                    cancel_ms_sign_in(&ui, &ms_slot, &weak);
                    cancel_google_sign_in(&ui, &google_slot, &weak);
                    {
                        let mut st = state.lock().unwrap();
                        st.set_active(&account);
                        st.offline_name = account.name.clone();
                        if let Err(e) = config::save(&st) {
                            push_log(&weak, format!("Could not save settings: {e}"));
                        }
                    }
                    apply_account(&ui, Some(&account));
                    set_status(&ui, "success", format!("Using offline profile '{}'", account.name));
                    push_log(&weak, format!("Switched to offline profile '{}'", account.name));
                }
                Err(e) => set_status(&ui, "error", format!("Offline profile: {e}")),
            }
        }
    });

    // ---- Sign out ----
    app.on_sign_out({
        let weak = app.as_weak();
        let state = state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_busy() {
                return;
            }
            {
                let mut st = state.lock().unwrap();
                st.sign_out();
                let _ = config::save(&st);
            }
            apply_account(&ui, None);
            set_status(&ui, "neutral", "Signed out");
            push_log(&weak, "Signed out");
        }
    });

    // ---- Install view and online version list ----
    app.on_open_install({
        let weak = app.as_weak();
        let state = state.clone();
        let manifest_state = manifest_state.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_active_tab() == "settings" {
                save_settings_from_ui(&ui, &state, &weak);
            }
            ui.set_active_tab("install".into());
            let needs_load = manifest_state.lock().unwrap().is_none();
            if needs_load {
                fetch_remote_versions(&weak, &manifest_state);
            }
        }
    });

    app.on_reload_remote({
        let weak = app.as_weak();
        let manifest_state = manifest_state.clone();
        move || {
            *manifest_state.lock().unwrap() = None;
            fetch_remote_versions(&weak, &manifest_state);
        }
    });

    app.on_remote_filter_changed({
        let weak = app.as_weak();
        let manifest_state = manifest_state.clone();
        move |text| {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_remote_filter(text.clone());
            let manifest = manifest_state.lock().unwrap().clone();
            if let Some(m) = manifest {
                apply_remote_list(&ui, &m, &text, ui.get_remote_snapshots());
            }
        }
    });

    app.on_remote_snapshots_changed({
        let weak = app.as_weak();
        let manifest_state = manifest_state.clone();
        move |on| {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_remote_snapshots(on);
            let manifest = manifest_state.lock().unwrap().clone();
            if let Some(m) = manifest {
                let filter = ui.get_remote_filter().to_string();
                apply_remote_list(&ui, &m, &filter, on);
            }
        }
    });

    app.on_remote_picked({
        let weak = app.as_weak();
        move |id| {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_remote_selected(id.clone());
            if !id.is_empty() && !ui.get_installing() {
                ui.set_remote_status(format!("Selected {id}").into());
            }
        }
    });

    // ---- Install the selected version (optionally with Fabric) ----
    app.on_install_start({
        let weak = app.as_weak();
        let manifest_state = manifest_state.clone();
        let install_cancel = install_cancel.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_busy() {
                return;
            }
            let version_id = ui.get_remote_selected().to_string();
            if version_id.is_empty() {
                ui.set_remote_status("Pick a version from the list first".into());
                return;
            }
            let game_dir = ui.get_game_dir().trim().to_string();
            if game_dir.is_empty() {
                ui.set_remote_status("Choose a game folder first".into());
                return;
            }
            let fabric = ui.get_install_fabric();
            let manifest = manifest_state.lock().unwrap().clone();
            let Some(manifest) = manifest else {
                ui.set_remote_status("The version list is not loaded yet".into());
                return;
            };

            ui.set_installing(true);
            ui.set_busy(true);
            ui.set_install_progress(0.0);
            ui.set_install_message("Preparing…".into());
            set_status(
                &ui,
                "working",
                format!(
                    "Installing {version_id}{}…",
                    if fabric { " with Fabric" } else { "" }
                ),
            );
            ui.set_remote_status(
                format!(
                    "Installing {version_id}{}…",
                    if fabric { " with Fabric" } else { "" }
                )
                .into(),
            );
            push_log(
                &weak,
                format!(
                    "Installing '{version_id}'{} into {game_dir}",
                    if fabric { " (with Fabric)" } else { "" }
                ),
            );
            install_cancel.store(false, Ordering::SeqCst);

            let weak2 = weak.clone();
            let cancel = install_cancel.clone();
            std::thread::spawn(move || {
                let mut guard = CleanupGuard::new({
                    let weak = weak2.clone();
                    move || {
                        let _ = weak.upgrade_in_event_loop(|ui| {
                            ui.set_installing(false);
                            ui.set_busy(false);
                        });
                    }
                });
                let progress_weak = weak2.clone();
                let last_message = Mutex::new(String::new());
                let progress = |p: download::InstallProgress| {
                    let changed = {
                        let mut last = last_message.lock().unwrap();
                        if *last == p.message {
                            false
                        } else {
                            *last = p.message.clone();
                            true
                        }
                    };
                    if changed {
                        push_log(&progress_weak, p.message.clone());
                    }
                    let fraction = if p.total_bytes > 0 && p.bytes > 0 {
                        (p.bytes as f32 / p.total_bytes as f32).clamp(0.0, 1.0)
                    } else if p.total > 0 {
                        (p.done as f32 / p.total as f32).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let message = p.message;
                    let _ = progress_weak.upgrade_in_event_loop(move |ui| {
                        ui.set_install_message(message.into());
                        ui.set_install_progress(fraction);
                    });
                };

                let result: Result<download::InstallReport, String> = (|| {
                    if fabric {
                        download::install_fabric(
                            Path::new(&game_dir),
                            &manifest,
                            &version_id,
                            &progress,
                            &cancel,
                        )
                    } else {
                        download::install_version(
                            Path::new(&game_dir),
                            &manifest,
                            &version_id,
                            &progress,
                            &cancel,
                        )
                    }
                    .map_err(|e| format!("{e:#}"))
                })();

                guard.disarm();
                match result {
                    Ok(report) => {
                        push_log(
                            &weak2,
                            format!(
                                "Installed '{}': {} downloaded ({}), {} already present",
                                report.version_id,
                                report.downloaded,
                                human_bytes(report.bytes),
                                report.skipped
                            ),
                        );
                        for w in &report.warnings {
                            push_log(&weak2, format!("Note: {w}"));
                        }
                        let installed = report.version_id.clone();
                        let installed_for_ui = installed.clone();
                        let _ = weak2.upgrade_in_event_loop(move |ui| {
                            ui.set_installing(false);
                            ui.set_busy(false);
                            ui.set_install_progress(1.0);
                            ui.set_active_tab("play".into());
                            ui.set_remote_status(format!("Installed {installed_for_ui}").into());
                            set_status(
                                &ui,
                                "success",
                                format!("Installed {installed_for_ui}. Ready to launch."),
                            );
                        });
                        // Refresh the installed list and select what we just installed.
                        refresh_versions_select(&weak2, false, Some(installed));
                    }
                    Err(e) => {
                        push_log(&weak2, format!("Install failed: {e}"));
                        let _ = weak2.upgrade_in_event_loop(move |ui| {
                            ui.set_installing(false);
                            ui.set_busy(false);
                            ui.set_remote_status(format!("Install failed: {e}").into());
                            ui.set_install_message(format!("Install failed: {e}").into());
                            set_status(&ui, "error", format!("Install failed: {e}"));
                        });
                    }
                }
            });
        }
    });

    app.on_install_cancel({
        let weak = app.as_weak();
        let install_cancel = install_cancel.clone();
        move || {
            let Some(ui) = weak.upgrade() else { return };
            if !ui.get_installing() {
                return;
            }
            install_cancel.store(true, Ordering::SeqCst);
            ui.set_install_message("Cancelling…".into());
            push_log(&weak, "Cancelling install…");
        }
    });

    app.run()?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Headless CLI modes (handy for testing without the GUI)
// ---------------------------------------------------------------------------

fn print_help() {
    println!(
        "Ferrum Launcher {ver}

USAGE:
    ferrum-launcher                        Start the graphical launcher
    ferrum-launcher --list [GAME_DIR]      List versions in a game folder
    ferrum-launcher --dry-run <GAME_DIR> <VERSION> [USERNAME] [JAVA]
                                           Build and print the Java command without running it
    ferrum-launcher --launch  <GAME_DIR> <VERSION> [USERNAME]
                                           Launch offline, streaming the game log to the terminal
    ferrum-launcher --install <GAME_DIR> <VERSION>
                                           Download a vanilla version (client, libraries, assets)
    ferrum-launcher --install-fabric <GAME_DIR> <GAME_VERSION>
                                           Download a vanilla version plus the latest stable Fabric loader

GAME_DIR defaults to the saved setting (or the platform's .minecraft folder) for
--list, --dry-run and --launch. Downloads need no account: they use Mojang's and
Fabric's public servers, verify SHA-1 checksums and skip files that are already
valid.
",
        ver = env!("CARGO_PKG_VERSION")
    );
}

fn cli_game_dir(args: &[String], idx: usize) -> String {
    args.get(idx)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| config::load_or_init().game_dir)
}

fn cli_dry_run(args: &[String]) -> Result<(), String> {
    let game_dir = cli_game_dir(args, 2);
    let version_id = args
        .get(3)
        .cloned()
        .ok_or_else(|| "usage: --dry-run <GAME_DIR> <VERSION> [USERNAME] [JAVA]".to_string())?;
    let username = args
        .get(4)
        .cloned()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Player".to_string());
    let java = args.get(5).cloned().filter(|s| !s.trim().is_empty());
    let account = auth::offline_account(&username).map_err(|e| e.to_string())?;
    let req = LaunchRequest {
        game_dir: PathBuf::from(&game_dir),
        version_id: version_id.clone(),
        java_override: java,
        account,
        memory_mb: None,
        width: None,
        height: None,
    };
    let plan = launch::build_plan(&req).map_err(|e| format!("{e:#}"))?;
    println!("Version:      {}", plan.version_id);
    println!("Java:         {}", plan.program.display());
    println!("Working dir:  {}", plan.cwd.display());
    println!("Natives dir:  {}", plan.natives_dir.display());
    println!("Main class:   {}", plan.main_class);
    println!("Classpath:    {} entries", plan.classpath.len());
    for p in &plan.classpath {
        println!("  - {}", p.display());
    }
    for w in &plan.warnings {
        println!("Warning:      {w}");
    }
    println!("\nCommand:");
    println!("{}", plan.describe());
    Ok(())
}

fn cli_launch(args: &[String]) -> Result<(), String> {
    let game_dir = cli_game_dir(args, 2);
    let version_id = args
        .get(3)
        .cloned()
        .ok_or_else(|| "usage: --launch <GAME_DIR> <VERSION> [USERNAME]".to_string())?;
    let username = args
        .get(4)
        .cloned()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Player".to_string());
    let account = auth::offline_account(&username).map_err(|e| e.to_string())?;
    // Apply the offline skin selected in the launcher (if any) for this launch.
    {
        let st = config::load_or_init();
        let skin_png = if st.offline_skin_path.trim().is_empty() {
            None
        } else {
            std::fs::read(st.offline_skin_path.trim()).ok()
        };
        match skin::apply_for_launch(
            Path::new(&game_dir),
            &version_id,
            Some(&account.uuid),
            skin_png.as_deref(),
            skin::SkinModel::parse(&st.offline_skin_model),
        ) {
            Ok(Some(report)) => println!("Offline skin: {}", report.describe()),
            Ok(None) => {}
            Err(e) => println!("Note: offline skin was not applied: {e:#}"),
        }
    }
    let req = LaunchRequest {
        game_dir: PathBuf::from(&game_dir),
        version_id: version_id.clone(),
        java_override: std::env::var("FERRUM_JAVA").ok().filter(|s| !s.trim().is_empty()),
        account,
        memory_mb: None,
        width: None,
        height: None,
    };
    let plan = launch::build_plan(&req).map_err(|e| format!("{e:#}"))?;
    println!("Launching {} with {} as {}", plan.version_id, plan.program.display(), username);
    for w in &plan.warnings {
        println!("Note: {w}");
    }
    let mut child = launch::spawn(&plan, |line| println!("{line}")).map_err(|e| format!("{e:#}"))?;
    let status = child.wait().map_err(|e| e.to_string())?;
    println!("Minecraft exited: {status}");
    if status.success() {
        Ok(())
    } else {
        Err(format!("Minecraft exited with {status}"))
    }
}

fn cli_progress_printer() -> impl Fn(download::InstallProgress) + Send + Sync {
    let last = Mutex::new(String::new());
    move |p: download::InstallProgress| {
        let mut last = last.lock().unwrap();
        if *last != p.message {
            *last = p.message.clone();
            println!("{}", p.message);
        }
    }
}

fn cli_install(args: &[String], fabric: bool) -> Result<(), String> {
    let usage = if fabric {
        "usage: --install-fabric <GAME_DIR> <GAME_VERSION>"
    } else {
        "usage: --install <GAME_DIR> <VERSION>"
    };
    let game_dir = args
        .get(2)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| usage.to_string())?;
    let version_id = args
        .get(3)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| usage.to_string())?;

    let manifest = download::fetch_manifest(manifest_cache_path().as_deref())
        .map_err(|e| format!("{e:#}"))?;
    let cancel = AtomicBool::new(false);
    let progress = cli_progress_printer();
    println!(
        "Installing {} into {game_dir} (no account needed)…",
        if fabric { format!("Minecraft {version_id} + Fabric") } else { version_id.clone() }
    );
    let report = if fabric {
        download::install_fabric(Path::new(&game_dir), &manifest, &version_id, &progress, &cancel)
    } else {
        download::install_version(Path::new(&game_dir), &manifest, &version_id, &progress, &cancel)
    }
    .map_err(|e| format!("{e:#}"))?;

    println!();
    println!("Installed '{}' into {game_dir}", report.version_id);
    println!(
        "  downloaded {} file(s), {}",
        report.downloaded,
        human_bytes(report.bytes)
    );
    println!("  already present and valid: {} file(s)", report.skipped);
    for w in &report.warnings {
        println!("  warning: {w}");
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() > 1 {
        let result = match args[1].as_str() {
            "--help" | "-h" => {
                print_help();
                return;
            }
            "--list" => cli_list(&args),
            "--dry-run" => cli_dry_run(&args),
            "--launch" => cli_launch(&args),
            "--install" => cli_install(&args, false),
            "--install-fabric" => cli_install(&args, true),
            other => Err(format!("unknown option '{other}' (try --help)")),
        };
        if let Err(e) = result {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
        return;
    }
    if let Err(e) = run_gui() {
        eprintln!("failed to start the launcher: {e}");
        std::process::exit(1);
    }
}

fn cli_list(args: &[String]) -> Result<(), String> {
    let game_dir = cli_game_dir(args, 2);
    let entries = version::list_versions(Path::new(&game_dir));
    if entries.is_empty() {
        println!("No versions found in {game_dir}");
        return Ok(());
    }
    println!("Versions in {game_dir}:");
    for e in &entries {
        println!("  {:<28} {:<10} {}", e.id, e.version_type, e.release_time);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn sign_in_slot_cancels_prior_attempt_and_rejects_stale_completion() {
        let mut slot = SignInSlot::default();
        let (id1, flag1) = slot.start();
        assert!(slot.is_current(id1));
        assert!(!flag1.load(Ordering::Relaxed));

        // Starting a second attempt supersedes and cancels the first.
        let (id2, flag2) = slot.start();
        assert_ne!(id1, id2);
        assert!(flag1.load(Ordering::Relaxed));
        assert!(!flag2.load(Ordering::Relaxed));
        assert!(!slot.is_current(id1));
        assert!(slot.is_current(id2));
        assert!(!slot.finish(id1));

        // Cancelling the active attempt sets its flag and prevents late commit.
        assert!(slot.cancel_active());
        assert!(flag2.load(Ordering::Relaxed));
        assert!(!slot.is_current(id2));
        assert!(!slot.finish(id2));
        assert!(!slot.cancel_active());
    }

    #[test]
    fn sign_in_slot_finish_clears_only_once() {
        let mut slot = SignInSlot::default();
        let (id, flag) = slot.start();
        assert!(slot.finish(id));
        assert!(!flag.load(Ordering::Relaxed));
        assert!(!slot.is_current(id));
        assert!(!slot.finish(id));
    }

    #[test]
    fn cleanup_guard_runs_only_when_not_disarmed() {
        let count = Arc::new(AtomicUsize::new(0));
        {
            let c = count.clone();
            let mut g = CleanupGuard::new(move || {
                c.fetch_add(1, Ordering::Relaxed);
            });
            g.disarm();
        }
        assert_eq!(count.load(Ordering::Relaxed), 0);

        {
            let c = count.clone();
            let _g = CleanupGuard::new(move || {
                c.fetch_add(1, Ordering::Relaxed);
            });
        }
        assert_eq!(count.load(Ordering::Relaxed), 1);
    }
}
