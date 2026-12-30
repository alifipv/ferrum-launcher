//! Downloading game files from Mojang's public CDN (and Fabric's meta server).
//!
//! No account is needed for any of this: version manifests, the client jar,
//! libraries, natives, logging configs, the asset index and all asset objects
//! are public resources. Every downloaded file is verified (SHA-1 and size
//! where the source provides them) and written atomically, and files that are
//! already present and valid are skipped, so installing twice is cheap.
//!
//! Sources:
//!   * https://piston-meta.mojang.com/mc/game/version_manifest_v2.json
//!   * https://libraries.minecraft.net/<maven path>
//!   * https://resources.download.minecraft.net/<hash[0..2]>/<hash>
//!   * https://meta.fabricmc.net/v2/versions/loader/<game>/<loader>/profile/json

use crate::launch::maven_path_from_name;
use crate::version::{
    current_os_version, file_sha1, launch_features, legacy_native_classifier, rules_allow, Features,
    Library, OsKind, VersionJson,
};
use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use sha1::{Digest, Sha1};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

pub const MANIFEST_URL: &str = "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";
pub const LIBRARIES_BASE: &str = "https://libraries.minecraft.net/";
pub const RESOURCES_BASE: &str = "https://resources.download.minecraft.net/";
pub const FABRIC_META_BASE: &str = "https://meta.fabricmc.net/v2/versions/loader";

const WORKER_THREADS: usize = 12;
const DOWNLOAD_ATTEMPTS: u32 = 3;
const PROGRESS_INTERVAL_MS: u64 = 120;

// ---------------------------------------------------------------------------
// Public data types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RemoteVersion {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub url: String,
    #[serde(default)]
    pub sha1: Option<String>,
    #[serde(rename = "releaseTime", default)]
    pub release_time: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct LatestVersions {
    #[serde(default)]
    pub release: String,
    #[serde(default)]
    pub snapshot: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct VersionManifest {
    #[serde(default)]
    pub latest: LatestVersions,
    #[serde(default)]
    pub versions: Vec<RemoteVersion>,
}

impl VersionManifest {
    pub fn find(&self, id: &str) -> Option<&RemoteVersion> {
        self.versions.iter().find(|v| v.id == id)
    }
}

/// Versions matching the install dialog's filter, in manifest order
/// (newest first, as published by Mojang).
pub fn filter_versions<'a>(
    manifest: &'a VersionManifest,
    filter_text: &str,
    show_snapshots: bool,
) -> Vec<&'a RemoteVersion> {
    let needle = filter_text.trim().to_lowercase();
    manifest
        .versions
        .iter()
        .filter(|v| (show_snapshots || v.kind == "release") && (needle.is_empty() || v.id.to_lowercase().contains(&needle)))
        .collect()
}

#[derive(Debug, Clone)]
pub struct InstallProgress {
    pub done: usize,
    pub total: usize,
    pub bytes: u64,
    pub total_bytes: u64,
    pub message: String,
}

#[derive(Debug, Clone, Default)]
pub struct InstallReport {
    pub version_id: String,
    pub downloaded: usize,
    pub skipped: usize,
    pub bytes: u64,
    pub warnings: Vec<String>,
}

// ---------------------------------------------------------------------------
// HTTP helpers
// ---------------------------------------------------------------------------

fn http_client() -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(600))
        .user_agent(concat!("FerrumLauncher/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("building HTTP client")
}

fn sha1_hex(bytes: &[u8]) -> String {
    hex::encode(Sha1::digest(bytes))
}

fn http_get_text(url: &str) -> Result<String> {
    let client = http_client()?;
    let resp = client.get(url).send().with_context(|| format!("requesting {url}"))?;
    let status = resp.status();
    if !status.is_success() {
        bail!("{url} returned HTTP {}", status.as_u16());
    }
    resp.text().with_context(|| format!("reading response from {url}"))
}

fn http_get_json<T: for<'de> Deserialize<'de>>(url: &str) -> Result<T> {
    let text = http_get_text(url)?;
    serde_json::from_str(&text).with_context(|| format!("parsing response from {url}"))
}

/// Fetches Mojang's version manifest. When `cache_path` is given the raw
/// response is cached there and used as a fallback when offline.
pub fn fetch_manifest(cache_path: Option<&Path>) -> Result<VersionManifest> {
    let fetched: Result<String> = (|| {
        let client = http_client()?;
        let resp = client
            .get(MANIFEST_URL)
            .send()
            .context("contacting Mojang's version manifest")?;
        let status = resp.status();
        if !status.is_success() {
            bail!("Mojang's version manifest returned HTTP {}", status.as_u16());
        }
        resp.text().context("reading Mojang's version manifest")
    })();

    let raw = match fetched {
        Ok(text) => {
            if let Some(path) = cache_path {
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::write(path, &text);
            }
            text
        }
        Err(net_err) => match cache_path.and_then(|p| std::fs::read_to_string(p).ok()) {
            Some(cached) => cached,
            None => return Err(net_err),
        },
    };
    let manifest: VersionManifest =
        serde_json::from_str(&raw).context("parsing Mojang's version manifest")?;
    Ok(manifest)
}

// ---------------------------------------------------------------------------
// Download jobs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Job {
    url: String,
    dest: PathBuf,
    sha1: Option<String>,
    size: Option<u64>,
}

#[derive(Debug, Clone, Copy)]
enum JobOutcome {
    Skipped,
    Downloaded,
}

/// Marker error type so cancellation is distinguishable from real failures.
#[derive(Debug)]
struct Cancelled;
impl fmt::Display for Cancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "install cancelled")
    }
}
impl std::error::Error for Cancelled {}

fn part_path(dest: &Path) -> PathBuf {
    let mut s = dest.as_os_str().to_os_string();
    s.push(".part");
    PathBuf::from(s)
}

fn join_url(base: &str, rel: &str) -> String {
    format!("{}/{}", base.trim_end_matches('/'), rel.trim_start_matches('/'))
}

/// True when `dest` already holds the expected content. Size is checked
/// first (cheap); SHA-1 is computed only when a size is unknown or matches,
/// which keeps repeat installs fast while still catching corrupt files.
fn check_existing(job: &Job) -> Option<JobOutcome> {
    let meta = std::fs::metadata(&job.dest).ok()?;
    if !meta.is_file() {
        return None;
    }
    if let Some(size) = job.size {
        if meta.len() != size {
            return None;
        }
    }
    match &job.sha1 {
        Some(want) => match file_sha1(&job.dest) {
            Ok(actual) if actual.eq_ignore_ascii_case(want) => Some(JobOutcome::Skipped),
            _ => None,
        },
        None => {
            if job.size.is_some() || meta.len() > 0 {
                Some(JobOutcome::Skipped)
            } else {
                None
            }
        }
    }
}

/// Streams one URL into `<dest>.part`, hashing while writing, verifies size
/// and SHA-1, then atomically renames it into place.
fn fetch_to_file(
    client: &reqwest::blocking::Client,
    job: &Job,
    counter: &AtomicU64,
    cancel: &AtomicBool,
) -> Result<()> {
    let mut resp = client
        .get(&job.url)
        .send()
        .with_context(|| format!("requesting {}", job.url))?;
    let status = resp.status();
    if !status.is_success() {
        bail!("{} returned HTTP {}", job.url, status.as_u16());
    }
    if let Some(parent) = job.dest.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let tmp = part_path(&job.dest);
    let mut out = std::fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
    let mut hasher = Sha1::new();
    let mut written: u64 = 0;
    let mut buf = [0u8; 64 * 1024];

    let transfer: Result<()> = (|| {
        loop {
            if cancel.load(Ordering::Relaxed) {
                bail!(Cancelled);
            }
            let n = resp.read(&mut buf).with_context(|| format!("reading {}", job.url))?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n]).with_context(|| format!("writing {}", tmp.display()))?;
            hasher.update(&buf[..n]);
            written += n as u64;
            counter.fetch_add(n as u64, Ordering::Relaxed);
        }
        Ok(())
    })();
    drop(out);

    if let Err(e) = transfer {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Some(size) = job.size {
        if written != size {
            let _ = std::fs::remove_file(&tmp);
            bail!("size mismatch for {} (expected {size} bytes, got {written})", job.url);
        }
    }
    if let Some(want) = &job.sha1 {
        let actual = hex::encode(hasher.finalize());
        if !actual.eq_ignore_ascii_case(want) {
            let _ = std::fs::remove_file(&tmp);
            bail!("checksum mismatch for {} (expected {want}, got {actual})", job.url);
        }
    }
    if job.dest.exists() {
        let _ = std::fs::remove_file(&job.dest);
    }
    std::fs::rename(&tmp, &job.dest)
        .with_context(|| format!("moving downloaded file into {}", job.dest.display()))?;
    Ok(())
}

fn process_job(
    client: &reqwest::blocking::Client,
    job: &Job,
    counter: &AtomicU64,
    cancel: &AtomicBool,
) -> Result<JobOutcome> {
    if let Some(outcome) = check_existing(job) {
        return Ok(outcome);
    }
    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 1..=DOWNLOAD_ATTEMPTS {
        if cancel.load(Ordering::Relaxed) {
            bail!(Cancelled);
        }
        match fetch_to_file(client, job, counter, cancel) {
            Ok(()) => return Ok(JobOutcome::Downloaded),
            Err(e) => {
                if e.downcast_ref::<Cancelled>().is_some() {
                    return Err(e);
                }
                last_err = Some(e);
                if attempt < DOWNLOAD_ATTEMPTS {
                    std::thread::sleep(Duration::from_millis(250 * attempt as u64));
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("download failed")))
}

/// Downloads one job without progress reporting (used for the asset index,
/// which must be read before the asset objects can be enumerated).
fn fetch_job_blocking(job: &Job, cancel: &AtomicBool, agg: &mut Agg) -> Result<JobOutcome> {
    if let Some(outcome) = check_existing(job) {
        agg.skipped += 1;
        return Ok(outcome);
    }
    let client = http_client()?;
    let counter = AtomicU64::new(0);
    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 1..=DOWNLOAD_ATTEMPTS {
        if cancel.load(Ordering::Relaxed) {
            bail!(Cancelled);
        }
        match fetch_to_file(&client, job, &counter, cancel) {
            Ok(()) => {
                agg.downloaded += 1;
                agg.bytes += counter.load(Ordering::Relaxed);
                return Ok(JobOutcome::Downloaded);
            }
            Err(e) => {
                if e.downcast_ref::<Cancelled>().is_some() {
                    return Err(e);
                }
                last_err = Some(e);
                if attempt < DOWNLOAD_ATTEMPTS {
                    std::thread::sleep(Duration::from_millis(250 * attempt as u64));
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("download failed")))
}

#[derive(Default)]
struct Agg {
    downloaded: usize,
    skipped: usize,
    bytes: u64,
    warnings: Vec<String>,
}

fn format_progress(label: &str, done: usize, total: usize, bytes: u64, total_bytes: u64) -> String {
    let mb = |b: u64| b as f64 / (1024.0 * 1024.0);
    if bytes == 0 && done < total {
        format!("{label}: checking existing files… ({done}/{total})")
    } else if total_bytes > 0 {
        format!(
            "{label}: {done}/{total} files · {:.1} / {:.1} MB",
            mb(bytes),
            mb(total_bytes)
        )
    } else {
        format!("{label}: {done}/{total} files · {:.1} MB", mb(bytes))
    }
}

/// Downloads every pending job using a small worker pool, reporting throttled
/// progress and stopping early on error or cancellation.
fn run_jobs(
    jobs: Vec<Job>,
    label: &str,
    progress: &(dyn Fn(InstallProgress) + Send + Sync),
    cancel: &AtomicBool,
    agg: &mut Agg,
) -> Result<()> {
    if jobs.is_empty() {
        return Ok(());
    }
    let total = jobs.len();
    let total_bytes: u64 = jobs.iter().map(|j| j.size.unwrap_or(0)).sum();
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let bytes = AtomicU64::new(0);
    let skipped = AtomicUsize::new(0);
    let downloaded = AtomicUsize::new(0);
    let finished = AtomicBool::new(false);
    let error: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    let workers = total.min(WORKER_THREADS).max(1);

    std::thread::scope(|scope| {
        // Reporter thread: emits throttled progress until the workers finish.
        scope.spawn(|| {
            while !finished.load(Ordering::Relaxed) {
                let d = done.load(Ordering::Relaxed);
                let b = bytes.load(Ordering::Relaxed);
                progress(InstallProgress {
                    done: d,
                    total,
                    bytes: b,
                    total_bytes,
                    message: format_progress(label, d, total, b, total_bytes),
                });
                std::thread::sleep(Duration::from_millis(PROGRESS_INTERVAL_MS));
            }
        });

        // Worker threads.
        std::thread::scope(|workers_scope| {
            for _ in 0..workers {
                workers_scope.spawn(|| {
                    let client = match http_client() {
                        Ok(c) => c,
                        Err(e) => {
                            let mut slot = error.lock().unwrap();
                            if slot.is_none() {
                                *slot = Some(e);
                            }
                            return;
                        }
                    };
                    loop {
                        if cancel.load(Ordering::Relaxed) || error.lock().unwrap().is_some() {
                            break;
                        }
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= jobs.len() {
                            break;
                        }
                        match process_job(&client, &jobs[i], &bytes, cancel) {
                            Ok(JobOutcome::Skipped) => {
                                skipped.fetch_add(1, Ordering::Relaxed);
                                done.fetch_add(1, Ordering::Relaxed);
                            }
                            Ok(JobOutcome::Downloaded) => {
                                downloaded.fetch_add(1, Ordering::Relaxed);
                                done.fetch_add(1, Ordering::Relaxed);
                            }
                            Err(e) => {
                                let mut slot = error.lock().unwrap();
                                if slot.is_none() {
                                    *slot = Some(e.context(format!("downloading {}", jobs[i].url)));
                                }
                                break;
                            }
                        }
                    }
                });
            }
        });
        finished.store(true, Ordering::Relaxed);
    });

    agg.downloaded += downloaded.load(Ordering::Relaxed);
    agg.skipped += skipped.load(Ordering::Relaxed);
    agg.bytes += bytes.load(Ordering::Relaxed);

    if cancel.load(Ordering::Relaxed) {
        bail!(Cancelled);
    }
    if let Some(e) = error.into_inner().unwrap() {
        return Err(e);
    }

    let b = bytes.load(Ordering::Relaxed);
    progress(InstallProgress {
        done: total,
        total,
        bytes: b,
        total_bytes,
        message: format_progress(label, total, total, b, total_bytes),
    });
    Ok(())
}

// ---------------------------------------------------------------------------
// Asset index / virtual assets
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
struct AssetObject {
    hash: String,
    #[serde(default)]
    size: u64,
}

#[derive(Debug, Default, Deserialize)]
struct AssetIndexFile {
    #[serde(default)]
    objects: HashMap<String, AssetObject>,
    #[serde(rename = "virtual", default)]
    virtual_assets: bool,
    #[serde(default)]
    map_to_resources: bool,
}

/// Copies asset objects out of the hashed store for old versions that need
/// `assets/virtual/<index>/...` or `<game dir>/resources/...`.
fn copy_legacy_assets(game_dir: &Path, index_id: &str, index: &AssetIndexFile, warnings: &mut Vec<String>) {
    if !index.virtual_assets && !index.map_to_resources {
        return;
    }
    let objects_dir = game_dir.join("assets").join("objects");
    let virtual_dir = game_dir.join("assets").join("virtual").join(index_id);
    let resources_dir = game_dir.join("resources");
    let mut failures = 0usize;
    for (name, obj) in &index.objects {
        let rel: PathBuf = name.split('/').filter(|s| !s.is_empty() && *s != ".." && *s != ".").collect();
        if rel.as_os_str().is_empty() {
            continue;
        }
        let source = objects_dir
            .join(&obj.hash[..2.min(obj.hash.len())])
            .join(&obj.hash);
        let Ok(src_meta) = std::fs::metadata(&source) else {
            continue;
        };
        let mut targets: Vec<PathBuf> = Vec::new();
        if index.virtual_assets {
            targets.push(virtual_dir.join(&rel));
        }
        if index.map_to_resources {
            targets.push(resources_dir.join(&rel));
        }
        for target in targets {
            if let Ok(meta) = std::fs::metadata(&target) {
                if meta.is_file() && meta.len() == src_meta.len() {
                    continue;
                }
            }
            let result = (|| -> Result<()> {
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::copy(&source, &target)?;
                Ok(())
            })();
            if result.is_err() {
                failures += 1;
            }
        }
    }
    if failures > 0 {
        warnings.push(format!(
            "{failures} legacy asset file(s) could not be copied for index '{index_id}'"
        ));
    }
}

// ---------------------------------------------------------------------------
// Planning jobs from a version manifest
// ---------------------------------------------------------------------------

type OsEnv = (OsKind, String, Features);

fn current_env() -> OsEnv {
    (
        OsKind::current(),
        current_os_version().to_string(),
        launch_features(None, None),
    )
}

fn add_job(
    jobs: &mut Vec<Job>,
    seen: &mut HashSet<PathBuf>,
    url: String,
    dest: PathBuf,
    sha1: Option<String>,
    size: Option<u64>,
) {
    if seen.insert(dest.clone()) {
        jobs.push(Job { url, dest, sha1, size });
    }
}

fn library_job(
    lib: &Library,
    os: OsKind,
    env: &OsEnv,
    game_dir: &Path,
    jobs: &mut Vec<Job>,
    seen: &mut HashSet<PathBuf>,
    warnings: &mut Vec<String>,
) {
    let libraries_dir = game_dir.join("libraries");
    let dl = lib.downloads.as_ref();
    let artifact = dl.and_then(|d| d.artifact.as_ref());

    // Main artifact: either an explicit `downloads.artifact` entry, a plain
    // maven coordinate (pre-1.13 manifests, Fabric profiles), or nothing for
    // natives-only libraries.
    if artifact.is_some() || lib.natives.is_none() {
        let rel = artifact
            .and_then(|a| a.path.clone())
            .or_else(|| maven_path_from_name(&lib.name));
        match rel {
            Some(rel) => {
                let rel = rel.replace('\\', "/");
                let url = artifact
                    .and_then(|a| a.url.clone())
                    .or_else(|| lib.url.as_ref().map(|base| join_url(base, &rel)))
                    .unwrap_or_else(|| join_url(LIBRARIES_BASE, &rel));
                let sha1 = artifact.and_then(|a| a.sha1.clone()).or_else(|| lib.sha1.clone());
                let size = artifact.and_then(|a| a.size).or(lib.size);
                add_job(jobs, seen, url, libraries_dir.join(&rel), sha1, size);
            }
            None => warnings.push(format!("could not work out a download path for library {}", lib.name)),
        }
    }

    // Legacy natives: a classifier jar that the launcher unpacks at launch.
    if let Some(classifier) = legacy_native_classifier(lib, os) {
        let info = dl
            .and_then(|d| d.classifiers.as_ref())
            .and_then(|c| c.get(&classifier));
        let rel = info
            .and_then(|i| i.path.clone())
            .or_else(|| maven_path_from_name(&format!("{}:{}", lib.name, classifier)));
        if let Some(rel) = rel {
            let rel = rel.replace('\\', "/");
            let url = info
                .and_then(|i| i.url.clone())
                .or_else(|| lib.url.as_ref().map(|base| join_url(base, &rel)))
                .unwrap_or_else(|| join_url(LIBRARIES_BASE, &rel));
            let sha1 = info.and_then(|i| i.sha1.clone());
            let size = info.and_then(|i| i.size);
            add_job(jobs, seen, url, libraries_dir.join(&rel), sha1, size);
        } else {
            warnings.push(format!(
                "could not determine the native classifier for {}",
                lib.name
            ));
        }
    }
    let _ = &env;
}

/// Collects every file the given (single) manifest entry needs: client jar,
/// libraries, natives, logging config, the asset index and all asset objects.
/// Returns the parsed asset index so legacy virtual/resources copies can be
/// made after the downloads finish.
#[allow(clippy::too_many_arguments)]
fn collect_jobs(
    game_dir: &Path,
    version_id: &str,
    json: &VersionJson,
    progress: &(dyn Fn(InstallProgress) + Send + Sync),
    cancel: &AtomicBool,
    agg: &mut Agg,
) -> Result<(Vec<Job>, Option<(String, AssetIndexFile)>)> {
    let env = current_env();
    let os = env.0;
    let mut jobs: Vec<Job> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut warnings: Vec<String> = Vec::new();

    // Client jar.
    if let Some(client) = &json.downloads.client {
        if let Some(url) = &client.url {
            let dest = game_dir
                .join("versions")
                .join(version_id)
                .join(format!("{version_id}.jar"));
            add_job(&mut jobs, &mut seen, url.clone(), dest, client.sha1.clone(), client.size);
        }
    }

    // Libraries + legacy natives.
    for lib in &json.libraries {
        if let Some(rules) = &lib.rules {
            if !rules_allow(rules, &env.2, os, &env.1) {
                continue;
            }
        }
        library_job(lib, os, &env, game_dir, &mut jobs, &mut seen, &mut warnings);
    }

    // Logging config.
    if let Some(client) = json.logging.as_ref().and_then(|l| l.client.as_ref()) {
        if let (Some(url), Some(id)) = (&client.file.url, &client.file.id) {
            if !id.contains('/') && !id.contains('\\') && !id.contains("..") {
                let dest = game_dir.join("assets").join("log_configs").join(id);
                add_job(
                    &mut jobs,
                    &mut seen,
                    url.clone(),
                    dest,
                    client.file.sha1.clone(),
                    client.file.size,
                );
            }
        }
    }

    // Asset index (+ every asset object it references).
    let mut asset_info: Option<(String, AssetIndexFile)> = None;
    if let Some(ai) = &json.asset_index {
        if let Some(url) = &ai.url {
            if ai.id.is_empty() || ai.id.contains('/') || ai.id.contains('\\') || ai.id.contains("..") {
                warnings.push("asset index id looks unsafe; skipping assets".into());
            } else {
                let index_path = game_dir
                    .join("assets")
                    .join("indexes")
                    .join(format!("{}.json", ai.id));
                progress(InstallProgress {
                    done: 0,
                    total: 0,
                    bytes: 0,
                    total_bytes: 0,
                    message: format!("Fetching asset index '{}'…", ai.id),
                });
                let index_job = Job {
                    url: url.clone(),
                    dest: index_path.clone(),
                    sha1: ai.sha1.clone(),
                    size: ai.size,
                };
                fetch_job_blocking(&index_job, cancel, agg)
                    .with_context(|| format!("downloading asset index '{}'", ai.id))?;

                let raw = std::fs::read_to_string(&index_path)
                    .with_context(|| format!("reading asset index {}", index_path.display()))?;
                let index: AssetIndexFile = serde_json::from_str(&raw)
                    .with_context(|| format!("parsing asset index '{}'", ai.id))?;

                for obj in index.objects.values() {
                    let hash = &obj.hash;
                    if hash.len() < 2 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
                        warnings.push(format!("asset index '{}' contains an invalid hash; skipped", ai.id));
                        continue;
                    }
                    let prefix = &hash[..2];
                    let url = format!("{RESOURCES_BASE}{prefix}/{hash}");
                    let dest = game_dir.join("assets").join("objects").join(prefix).join(hash);
                    add_job(&mut jobs, &mut seen, url, dest, Some(hash.clone()), Some(obj.size));
                }
                asset_info = Some((ai.id.clone(), index));
            }
        }
    }

    agg.warnings.extend(warnings);
    Ok((jobs, asset_info))
}

// ---------------------------------------------------------------------------
// Installing
// ---------------------------------------------------------------------------

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    std::fs::rename(&tmp, path).with_context(|| format!("moving file into {}", path.display()))?;
    Ok(())
}

fn send_progress(progress: &(dyn Fn(InstallProgress) + Send + Sync), message: String) {
    progress(InstallProgress {
        done: 0,
        total: 0,
        bytes: 0,
        total_bytes: 0,
        message,
    });
}

/// Installs one concrete version JSON (plus everything it inherits from).
/// `raw_json` is written verbatim to `versions/<id>/<id>.json`.
#[allow(clippy::too_many_arguments)]
fn install_json(
    game_dir: &Path,
    manifest: &VersionManifest,
    id: &str,
    raw_json: &str,
    json: &VersionJson,
    progress: &(dyn Fn(InstallProgress) + Send + Sync),
    cancel: &AtomicBool,
    depth: usize,
    agg: &mut Agg,
) -> Result<String> {
    if depth > 4 {
        bail!("version inheritance chain is too deep");
    }

    // Install the parent (vanilla) version first so inherited libraries, the
    // client jar, assets and the asset index are all present.
    if let Some(parent_id) = json.inherits_from.clone().filter(|p| !p.trim().is_empty()) {
        let parent = manifest
            .find(&parent_id)
            .ok_or_else(|| {
                anyhow!("'{id}' inherits from '{parent_id}', which is not in the online version manifest")
            })?
            .clone();
        send_progress(progress, format!("Installing base version {parent_id} for {id}…"));
        let raw_parent = http_get_text(&parent.url)?;
        if let Some(want) = &parent.sha1 {
            let actual = sha1_hex(raw_parent.as_bytes());
            if !actual.eq_ignore_ascii_case(want) {
                bail!("checksum mismatch for manifest of {parent_id}");
            }
        }
        let parent_json: VersionJson = serde_json::from_str(&raw_parent)
            .with_context(|| format!("parsing manifest of {parent_id}"))?;
        let parent_folder = if parent_json.id.is_empty() { parent.id.clone() } else { parent_json.id.clone() };
        install_json(game_dir, manifest, &parent_folder, &raw_parent, &parent_json, progress, cancel, depth + 1, agg)?;
    }

    // Write this version's manifest into the game folder.
    let version_dir = game_dir.join("versions").join(id);
    write_atomic(&version_dir.join(format!("{id}.json")), raw_json.as_bytes())
        .with_context(|| format!("writing manifest for {id}"))?;

    send_progress(progress, format!("Checking and downloading files for {id}…"));
    let (jobs, asset_info) = collect_jobs(game_dir, id, json, progress, cancel, agg)?;
    run_jobs(jobs, "Downloading game files", progress, cancel, agg)?;

    if let Some((index_id, index)) = asset_info {
        copy_legacy_assets(game_dir, &index_id, &index, &mut agg.warnings);
    }

    send_progress(progress, format!("Finished installing {id}"));
    Ok(id.to_string())
}

fn finish_report(version_id: String, agg: Agg) -> InstallReport {
    InstallReport {
        version_id,
        downloaded: agg.downloaded,
        skipped: agg.skipped,
        bytes: agg.bytes,
        warnings: agg.warnings,
    }
}

/// Installs a version from Mojang's manifest (vanilla releases, snapshots,
/// old betas/alphas — anything the manifest lists).
pub fn install_version(
    game_dir: &Path,
    manifest: &VersionManifest,
    version_id: &str,
    progress: &(dyn Fn(InstallProgress) + Send + Sync),
    cancel: &AtomicBool,
) -> Result<InstallReport> {
    let entry = manifest
        .find(version_id)
        .ok_or_else(|| anyhow!("version '{version_id}' is not in the online version manifest"))?
        .clone();
    let mut agg = Agg::default();
    send_progress(progress, format!("Fetching manifest for {version_id}…"));
    let raw = http_get_text(&entry.url).with_context(|| format!("fetching manifest for {version_id}"))?;
    if let Some(want) = &entry.sha1 {
        let actual = sha1_hex(raw.as_bytes());
        if !actual.eq_ignore_ascii_case(want) {
            bail!("checksum mismatch for the manifest of {version_id}");
        }
    }
    let json: VersionJson =
        serde_json::from_str(&raw).with_context(|| format!("parsing manifest for {version_id}"))?;
    let folder = if json.id.is_empty() { entry.id.clone() } else { json.id.clone() };
    let installed = install_json(game_dir, manifest, &folder, &raw, &json, progress, cancel, 0, &mut agg)?;
    Ok(finish_report(installed, agg))
}

#[derive(Debug, Deserialize)]
struct FabricLoaderEntry {
    loader: FabricLoaderInfo,
}

#[derive(Debug, Deserialize)]
struct FabricLoaderInfo {
    version: String,
    #[serde(default)]
    stable: bool,
}

/// Installs Fabric on top of a vanilla version from Mojang's manifest: the
/// vanilla version is installed first, then Fabric's profile JSON (which
/// inherits from it) is written and its loader libraries are downloaded.
pub fn install_fabric(
    game_dir: &Path,
    manifest: &VersionManifest,
    game_version: &str,
    progress: &(dyn Fn(InstallProgress) + Send + Sync),
    cancel: &AtomicBool,
) -> Result<InstallReport> {
    if manifest.find(game_version).is_none() {
        bail!("vanilla version '{game_version}' is not in the online version manifest");
    }
    send_progress(progress, format!("Looking up a Fabric loader for Minecraft {game_version}…"));
    let loaders: Vec<FabricLoaderEntry> = http_get_json(&format!("{FABRIC_META_BASE}/{game_version}"))
        .with_context(|| format!("asking Fabric for loaders for Minecraft {game_version}"))?;
    let loader = loaders
        .iter()
        .find(|l| l.loader.stable)
        .or_else(|| loaders.first())
        .ok_or_else(|| anyhow!("Fabric has no loader for Minecraft {game_version} yet"))?;
    let loader_version = loader.loader.version.clone();
    let profile_url = format!("{FABRIC_META_BASE}/{game_version}/{loader_version}/profile/json");
    let raw = http_get_text(&profile_url).with_context(|| format!("fetching Fabric profile for loader {loader_version}"))?;
    let json: VersionJson = serde_json::from_str(&raw).context("parsing Fabric profile")?;
    if json.id.is_empty() {
        bail!("Fabric profile has no id");
    }
    let folder = json.id.clone();
    let mut agg = Agg::default();
    let installed = install_json(game_dir, manifest, &folder, &raw, &json, progress, cancel, 0, &mut agg)?;
    Ok(finish_report(installed, agg))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ferrum-download-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Minimal one-shot HTTP server: answers `requests` requests with the same body.
    fn serve(body: Vec<u8>, requests: usize) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for _ in 0..requests {
                let Ok((stream, _)) = listener.accept() else { break };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                }
                let mut stream = stream;
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        (format!("http://{addr}/file"), handle)
    }

    fn noop_progress() -> impl Fn(InstallProgress) + Send + Sync {
        |_p: InstallProgress| {}
    }

    #[test]
    fn filter_versions_hides_snapshots_unless_asked() {
        let manifest: VersionManifest = serde_json::from_value(json!({
            "latest": {"release": "1.21.4", "snapshot": "25w02a"},
            "versions": [
                {"id": "25w02a", "type": "snapshot", "url": "u1", "releaseTime": "2025-01-08T12:00:00+00:00"},
                {"id": "1.21.4", "type": "release", "url": "u2", "releaseTime": "2024-12-03T10:00:00+00:00"},
                {"id": "1.20.6", "type": "release", "url": "u3", "releaseTime": "2024-04-29T10:00:00+00:00"},
                {"id": "b1.7.3", "type": "old_beta", "url": "u4", "releaseTime": "2011-07-08T10:00:00+00:00"}
            ]
        }))
        .unwrap();
        let ids = |v: Vec<&RemoteVersion>| v.into_iter().map(|x| x.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(filter_versions(&manifest, "", false)), vec!["1.21.4", "1.20.6"]);
        assert_eq!(
            ids(filter_versions(&manifest, "", true)),
            vec!["25w02a", "1.21.4", "1.20.6", "b1.7.3"]
        );
        assert_eq!(ids(filter_versions(&manifest, "1.20", false)), vec!["1.20.6"]);
        assert_eq!(ids(filter_versions(&manifest, "  SNAP ", true)), Vec::<String>::new());
        assert_eq!(filter_versions(&manifest, "25W", false).len(), 0);
        assert_eq!(ids(filter_versions(&manifest, "25W", true)), vec!["25w02a"]);
    }

    #[test]
    fn downloads_verifies_and_then_skips_existing_file() {
        let dir = temp_dir("ok");
        let body = b"hello minecraft".to_vec();
        let sha1 = sha1_hex(&body);
        let (url, server) = serve(body.clone(), 1);
        let job = Job {
            url,
            dest: dir.join("nested").join("file.bin"),
            sha1: Some(sha1.clone()),
            size: Some(body.len() as u64),
        };
        let cancel = AtomicBool::new(false);

        // First run downloads and verifies.
        let mut agg = Agg::default();
        run_jobs(vec![job.clone()], "test", &noop_progress(), &cancel, &mut agg).unwrap();
        assert_eq!((agg.downloaded, agg.skipped, agg.bytes), (1, 0, body.len() as u64));
        assert_eq!(std::fs::read(&job.dest).unwrap(), body);
        assert!(!part_path(&job.dest).exists());
        server.join().unwrap();

        // Second run skips the file without touching the (now dead) server.
        let mut agg = Agg::default();
        run_jobs(vec![job.clone()], "test", &noop_progress(), &cancel, &mut agg).unwrap();
        assert_eq!((agg.downloaded, agg.skipped, agg.bytes), (0, 1, 0));

        // A corrupted local file is detected and replaced.
        std::fs::write(&job.dest, b"corrupted data").unwrap();
        let (url2, server2) = serve(body.clone(), 1);
        let job2 = Job { url: url2, ..job.clone() };
        let mut agg = Agg::default();
        run_jobs(vec![job2], "test", &noop_progress(), &cancel, &mut agg).unwrap();
        assert_eq!((agg.downloaded, agg.skipped), (1, 0));
        assert_eq!(std::fs::read(&job.dest).unwrap(), body);
        server2.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn checksum_mismatch_fails_and_leaves_no_file() {
        let dir = temp_dir("badsha");
        let body = b"tampered".to_vec();
        let (url, server) = serve(body.clone(), DOWNLOAD_ATTEMPTS as usize);
        let job = Job {
            url,
            dest: dir.join("bad.bin"),
            sha1: Some("0000000000000000000000000000000000000000".into()),
            size: Some(body.len() as u64),
        };
        let cancel = AtomicBool::new(false);
        let mut agg = Agg::default();
        let err = match run_jobs(vec![job.clone()], "test", &noop_progress(), &cancel, &mut agg) {
            Ok(()) => panic!("a checksum mismatch must fail the download"),
            Err(e) => format!("{e:#}"),
        };
        assert!(err.contains("checksum mismatch"), "unexpected error: {err}");
        assert!(!job.dest.exists());
        assert!(!part_path(&job.dest).exists());
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancellation_stops_downloads() {
        let dir = temp_dir("cancel");
        let (url, _server) = serve(vec![7u8; 4096], 1);
        let job = Job { url, dest: dir.join("c.bin"), sha1: None, size: Some(4096) };
        let cancel = AtomicBool::new(true);
        let mut agg = Agg::default();
        let err = run_jobs(vec![job.clone()], "test", &noop_progress(), &cancel, &mut agg).unwrap_err();
        assert!(err.downcast_ref::<Cancelled>().is_some(), "expected cancellation, got {err:#}");
        assert!(!job.dest.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn library_jobs_cover_artifact_classifier_maven_and_fabric_styles() {
        let dir = temp_dir("libs");
        let env = (OsKind::Windows, "10.0.19045".to_string(), launch_features(None, None));
        let mut jobs = Vec::new();
        let mut seen = HashSet::new();
        let mut warnings = Vec::new();

        // 1. Modern library with explicit downloads.artifact.
        let modern: Library = serde_json::from_value(json!({
            "name": "com.example:modern:1.0",
            "downloads": {"artifact": {"path": "com/example/modern/1.0/modern-1.0.jar", "url": "https://libraries.minecraft.net/com/example/modern/1.0/modern-1.0.jar", "sha1": "aa", "size": 10}}
        }))
        .unwrap();
        // 2. Fabric-style library: only maven base URL + name + sha1/size.
        let fabric: Library = serde_json::from_value(json!({
            "name": "net.fabricmc:tiny-mappings-parser:0.3.0", "url": "https://maven.fabricmc.net/", "sha1": "bb", "size": 20
        }))
        .unwrap();
        // 3. Old manifest library: plain name, no downloads, no sha1.
        let legacy: Library = serde_json::from_value(json!({
            "name": "org.lwjgl.lwjgl:lwjgl:2.9.4-nightly-20150209", "url": "https://libraries.minecraft.net/"
        }))
        .unwrap();
        // 4. Legacy natives library with a classifier and an `extract` block.
        let natives: Library = serde_json::from_value(json!({
            "name": "org.lwjgl.lwjgl:lwjgl-platform:2.9.4-nightly-20150209",
            "natives": {"windows": "natives-windows", "linux": "natives-linux"},
            "extract": {"exclude": ["META-INF/"]},
            "downloads": {"classifiers": {
                "natives-windows": {"path": "org/lwjgl/lwjgl/lwjgl-platform/2.9.4-nightly-20150209/lwjgl-platform-2.9.4-nightly-20150209-natives-windows.jar", "url": "https://libraries.minecraft.net/org/lwjgl/lwjgl/lwjgl-platform/2.9.4-nightly-20150209/lwjgl-platform-2.9.4-nightly-20150209-natives-windows.jar", "sha1": "cc", "size": 30}
            }}
        }))
        .unwrap();

        for lib in [&modern, &fabric, &legacy, &natives] {
            library_job(lib, OsKind::Windows, &env, &dir, &mut jobs, &mut seen, &mut warnings);
        }

        // modern: 1 job; fabric: 1; legacy: 1 (main artifact, no natives-only skip); natives: 1 (classifier only)
        assert_eq!(jobs.len(), 4, "jobs: {jobs:#?}");
        assert!(warnings.is_empty(), "warnings: {warnings:?}");

        let find = |suffix: &str| jobs.iter().find(|j| j.dest.ends_with(suffix)).unwrap_or_else(|| panic!("no job ending in {suffix}"));

        let j = find("modern-1.0.jar");
        assert_eq!(j.url, "https://libraries.minecraft.net/com/example/modern/1.0/modern-1.0.jar");
        assert_eq!(j.sha1.as_deref(), Some("aa"));
        assert_eq!(j.size, Some(10));

        let j = find("tiny-mappings-parser-0.3.0.jar");
        assert_eq!(j.url, "https://maven.fabricmc.net/net/fabricmc/tiny-mappings-parser/0.3.0/tiny-mappings-parser-0.3.0.jar");
        assert_eq!(j.sha1.as_deref(), Some("bb"));

        let j = find("lwjgl-2.9.4-nightly-20150209.jar");
        assert_eq!(j.url, "https://libraries.minecraft.net/org/lwjgl/lwjgl/lwjgl/2.9.4-nightly-20150209/lwjgl-2.9.4-nightly-20150209.jar");
        assert_eq!(j.sha1, None);

        let j = find("lwjgl-platform-2.9.4-nightly-20150209-natives-windows.jar");
        assert_eq!(j.sha1.as_deref(), Some("cc"));
        assert!(!jobs.iter().any(|j| j.dest.ends_with("lwjgl-platform-2.9.4-nightly-20150209.jar")), "natives-only library must not add its (non-existent) main jar");

        // Duplicate destinations are de-duplicated.
        library_job(&modern, OsKind::Windows, &env, &dir, &mut jobs, &mut seen, &mut warnings);
        assert_eq!(jobs.len(), 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_asset_copies_go_to_virtual_and_resources_dirs() {
        let dir = temp_dir("virtual");
        let hash = "ab".to_string() + &"c".repeat(38);
        let obj_dir = dir.join("assets").join("objects").join("ab");
        std::fs::create_dir_all(&obj_dir).unwrap();
        std::fs::write(obj_dir.join(&hash), b"asset-bytes").unwrap();

        let index: AssetIndexFile = serde_json::from_value(json!({
            "virtual": true,
            "map_to_resources": true,
            "objects": {
                "minecraft/sounds/a.ogg": {"hash": hash, "size": 11},
                "../../escape.txt": {"hash": hash, "size": 11}
            }
        }))
        .unwrap();
        let mut warnings = Vec::new();
        copy_legacy_assets(&dir, "legacy", &index, &mut warnings);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            std::fs::read(dir.join("assets/virtual/legacy/minecraft/sounds/a.ogg")).unwrap(),
            b"asset-bytes"
        );
        assert_eq!(std::fs::read(dir.join("resources/minecraft/sounds/a.ogg")).unwrap(), b"asset-bytes");
        // Path traversal names are neutralised (copy lands inside the target dir, never outside).
        assert!(dir.join("assets/virtual/legacy/escape.txt").exists());
        assert!(!dir.parent().unwrap().join("escape.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
