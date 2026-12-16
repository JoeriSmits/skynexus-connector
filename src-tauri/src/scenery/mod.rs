//! Installed airport scenery: which airports the pilot's MSFS 2020 and 2024
//! have as add-on or official airport packages, so the SkyNexus booking map
//! can label those destinations "SCENERY".
//!
//! Each MSFS install names its package folder in `UserCfg.opt`
//! (`InstalledPackagesPath "..."`), in the folders [`msfs_launch`] knows.
//! Under it, `Community` and every `Official*` folder (with its `OneStore`
//! or `Steam` subfolder) hold one folder per package. A package counts when
//! its `manifest.json` says `content_type` SCENERY and it is not one of the
//! base world or navdata packages ([`wanted`]). Its airports are the
//! airport records of its BGL files ([`bgl`]), listed in `layout.json`. A
//! package whose BGLs give no airport (an encrypted Marketplace package)
//! falls back to ICAO-shaped words in its title and folder name
//! ([`fallback_icaos`]); one with more than [`PACKAGE_AIRPORTS_MAX`]
//! airports is navdata or a world pack, not airport scenery, and is left out.
//!
//! Windows only: the runner starts there alone. It scans once at start,
//! after a credential exists, then at most every [`EVERY`], on a blocking
//! thread. [`CACHE_FILE`] in the app config folder keeps each package's
//! airports by the time its manifest or layout last changed, so a rescan
//! parses only changed packages. Every sim found is posted to
//! `POST /api/connector/scenery` ([`crate::api::ApiClient::post_scenery`]).

pub mod bgl;

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::api::{ApiClient, ApiError};
use crate::config::credential_fingerprint;
use crate::msfs_launch;

/// The file in the app config folder that keeps the scan cache.
pub const CACHE_FILE: &str = "installed-scenery.json";
/// Bump when the parser changes, so every package is read again.
pub const CACHE_VERSION: u32 = 1;
/// At most one scan (and post) per this long.
pub const EVERY: Duration = Duration::from_secs(6 * 3600);
/// How long after start the first scan waits, so it never competes with
/// start-up and the first sim connection.
pub const START_DELAY: Duration = Duration::from_secs(20);
/// The one retry of a failed post waits this long.
pub const RETRY_WAIT: Duration = Duration::from_secs(30);
/// The most ICAOs sent for one sim.
pub const ICAOS_MAX: usize = 20_000;
/// A package with more airports than this is navdata or a world pack.
pub const PACKAGE_AIRPORTS_MAX: usize = 500;
/// Bounds for walking a package without `layout.json`.
const WALK_DEPTH_MAX: usize = 8;
const WALK_FILES_MAX: usize = 20_000;

/// Base world, model library and navdata packages: never add-on scenery,
/// whatever their manifest says.
const SKIPPED_PREFIXES: [&str; 2] = ["fs-base", "asobo-modellib"];
const SKIPPED_WORDS: [&str; 1] = ["navdata"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Sim {
    Msfs2020,
    Msfs2024,
}

impl Sim {
    pub fn as_str(self) -> &'static str {
        match self {
            Sim::Msfs2020 => "msfs2020",
            Sim::Msfs2024 => "msfs2024",
        }
    }
}

/// The `InstalledPackagesPath` of a `UserCfg.opt`.
pub fn installed_packages_path(user_cfg: &str) -> Option<PathBuf> {
    user_cfg.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("InstalledPackagesPath")?;
        if !rest.starts_with(char::is_whitespace) {
            return None;
        }
        let path = rest.trim().trim_matches('"').trim();
        (!path.is_empty()).then(|| PathBuf::from(path))
    })
}

/// The package roots of each MSFS install in these folders (as
/// [`msfs_launch::exe_xml_dirs`] lists them), deduplicated, existing only.
pub fn package_roots(appdata: &Path, local_appdata: &Path) -> Vec<(Sim, PathBuf)> {
    let dirs = msfs_launch::exe_xml_dirs(appdata, local_appdata);
    let sims = [Sim::Msfs2020, Sim::Msfs2020, Sim::Msfs2024, Sim::Msfs2024];
    let mut roots: Vec<(Sim, PathBuf)> = Vec::new();
    for (sim, dir) in sims.into_iter().zip(dirs) {
        let Ok(cfg) = std::fs::read_to_string(dir.join("UserCfg.opt")) else {
            continue;
        };
        let Some(root) = installed_packages_path(&cfg) else {
            continue;
        };
        if root.is_dir() && !roots.iter().any(|(s, r)| *s == sim && *r == root) {
            roots.push((sim, root));
        }
    }
    roots
}

/// The package roots on this computer; none outside Windows.
pub fn installed_roots() -> Vec<(Sim, PathBuf)> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let (Some(appdata), Some(local)) = (std::env::var_os("APPDATA"), std::env::var_os("LOCALAPPDATA")) else {
        return Vec::new();
    };
    package_roots(Path::new(&appdata), Path::new(&local))
}

fn subdirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    out.sort();
    out
}

/// A folder with a `manifest.json` is a package; another folder holds
/// packages one level down (`Official\OneStore`, a folder in Community).
fn packages_in(dir: &Path, out: &mut Vec<PathBuf>) {
    for d in subdirs(dir) {
        if d.join("manifest.json").is_file() {
            out.push(d);
        } else {
            out.extend(subdirs(&d).into_iter().filter(|p| p.join("manifest.json").is_file()));
        }
    }
}

/// The package folders of a root: `Community` and every `Official*`.
pub fn package_dirs(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for d in subdirs(root) {
        let name = d.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.eq_ignore_ascii_case("Community") || name.to_ascii_lowercase().starts_with("official") {
            packages_in(&d, &mut out);
        }
    }
    out
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Manifest {
    #[serde(default)]
    pub content_type: String,
    #[serde(default)]
    pub title: String,
}

pub fn read_manifest(package: &Path) -> Option<Manifest> {
    let text = std::fs::read_to_string(package.join("manifest.json")).ok()?;
    serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
}

/// Whether a package can be airport scenery: SCENERY, and not a base world,
/// model library or navdata package.
pub fn wanted(folder: &str, manifest: &Manifest) -> bool {
    let name = folder.to_ascii_lowercase();
    manifest.content_type.trim().eq_ignore_ascii_case("SCENERY")
        && !SKIPPED_PREFIXES.iter().any(|p| name.starts_with(p))
        && !SKIPPED_WORDS.iter().any(|w| name.contains(w))
}

/// A four-character ICAO ident: a letter, then letters or digits.
pub fn is_icao(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 4 && b[0].is_ascii_uppercase() && b[1..].iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

/// Uppercase, ICAO-shaped only, sorted, deduplicated, at most [`ICAOS_MAX`].
pub fn finish(icaos: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = icaos
        .into_iter()
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| is_icao(s))
        .collect();
    out.sort();
    out.dedup();
    out.truncate(ICAOS_MAX);
    out
}

/// For a package whose BGLs give no airport: ICAO-shaped words written in
/// capitals in its title ("EHAM Amsterdam Schiphol"), and the word right
/// after "airport" in its folder name ("asobo-airport-ksea-seattle").
pub fn fallback_icaos(folder: &str, title: &str) -> Vec<String> {
    let mut out: Vec<String> = title
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| is_icao(w))
        .map(str::to_string)
        .collect();
    let words: Vec<String> = folder
        .split(|c: char| !c.is_ascii_alphanumeric())
        .map(|w| w.to_ascii_uppercase())
        .collect();
    out.extend(
        words
            .windows(2)
            .filter(|w| w[0] == "AIRPORT" && is_icao(&w[1]))
            .map(|w| w[1].clone()),
    );
    finish(out)
}

fn mtime_ms(path: &Path) -> Option<u64> {
    let t = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(t.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64)
}

/// When the package last changed: its manifest or layout, whichever is
/// later (an update rewrites both), else the folder itself.
pub fn package_mtime(package: &Path) -> u64 {
    [package.join("manifest.json"), package.join("layout.json")]
        .iter()
        .filter_map(|p| mtime_ms(p))
        .max()
        .or_else(|| mtime_ms(package))
        .unwrap_or(0)
}

#[derive(Deserialize)]
struct Layout {
    #[serde(default)]
    content: Vec<LayoutEntry>,
}

#[derive(Deserialize)]
struct LayoutEntry {
    #[serde(default)]
    path: String,
}

fn is_bgl(path: &str) -> bool {
    let b = path.as_bytes();
    b.len() > 4 && b[b.len() - 4..].eq_ignore_ascii_case(b".bgl")
}

/// A relative path inside the package, never above it.
fn inside(package: &Path, rel: &str) -> Option<PathBuf> {
    let rel = Path::new(rel);
    rel.components()
        .all(|c| matches!(c, Component::Normal(_)))
        .then(|| package.join(rel))
}

/// The package's BGL files: from `layout.json`, else by walking it.
pub fn bgl_files(package: &Path) -> Vec<PathBuf> {
    if let Some(layout) = std::fs::read_to_string(package.join("layout.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Layout>(t.trim_start_matches('\u{feff}')).ok())
    {
        return layout
            .content
            .iter()
            .filter(|e| is_bgl(&e.path))
            .filter_map(|e| inside(package, &e.path.replace('\\', "/")))
            .collect();
    }
    let mut out = Vec::new();
    let mut stack = vec![(package.to_path_buf(), 0usize)];
    let mut seen = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            seen += 1;
            if seen > WALK_FILES_MAX {
                return out;
            }
            let p = e.path();
            match e.file_type() {
                Ok(t) if t.is_dir() && depth < WALK_DEPTH_MAX => stack.push((p, depth + 1)),
                Ok(t) if t.is_file() && p.to_str().is_some_and(is_bgl) => out.push(p),
                _ => {}
            }
        }
    }
    out
}

/// The airports of one package; nothing when it is not airport scenery.
pub fn scan_package(package: &Path) -> Vec<String> {
    let folder = package.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let Some(manifest) = read_manifest(package) else {
        return Vec::new();
    };
    if !wanted(folder, &manifest) {
        return Vec::new();
    }
    let mut found = Vec::new();
    for file in bgl_files(package) {
        let Ok(mut f) = std::fs::File::open(&file) else {
            continue;
        };
        if let Some(idents) = bgl::airport_idents(&mut f) {
            found.extend(idents);
        }
    }
    let found = finish(found);
    if found.len() > PACKAGE_AIRPORTS_MAX {
        log::info!(
            "scenery: {folder} has {} airports; navdata or a world pack, left out",
            found.len()
        );
        return Vec::new();
    }
    if found.is_empty() {
        return fallback_icaos(folder, &manifest.title);
    }
    found
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedPackage {
    pub mtime: u64,
    pub icaos: Vec<String>,
}

/// What the last scan found, per package folder, and when it ran for which
/// credential (by [`credential_fingerprint`], never the credential itself).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cache {
    #[serde(default)]
    pub version: u32,
    /// Seconds since the epoch.
    #[serde(default)]
    pub scanned_at: u64,
    #[serde(default)]
    pub credential: String,
    #[serde(default)]
    pub packages: BTreeMap<String, CachedPackage>,
}

/// None when there is no file, it does not parse, or it is of another version.
pub fn load_cache(file: &Path) -> Option<Cache> {
    let c: Cache = serde_json::from_str(&std::fs::read_to_string(file).ok()?).ok()?;
    (c.version == CACHE_VERSION).then_some(c)
}

pub fn save_cache(file: &Path, c: &Cache) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = file.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(c)?)?;
    std::fs::rename(tmp, file)
}

/// How long until the next scan is due: now for another credential (or a
/// clock that went back), else [`EVERY`] after the last.
pub fn due_in(cache: &Cache, fingerprint: &str, now_s: u64) -> Duration {
    if cache.credential != fingerprint || cache.scanned_at > now_s {
        return Duration::ZERO;
    }
    Duration::from_secs((cache.scanned_at + EVERY.as_secs()).saturating_sub(now_s))
}

/// The airports of these packages: from `old` for a package unchanged since,
/// else parsed. Each package's result goes into `new`.
pub fn scan_packages(packages: &[PathBuf], old: &Cache, new: &mut Cache) -> Vec<String> {
    let mut all = Vec::new();
    for p in packages {
        let key = p.display().to_string();
        let mtime = package_mtime(p);
        let icaos = match old.packages.get(&key) {
            Some(c) if c.mtime == mtime => c.icaos.clone(),
            _ => scan_package(p),
        };
        all.extend(icaos.iter().cloned());
        new.packages.insert(key, CachedPackage { mtime, icaos });
    }
    finish(all)
}

/// Scans every root: one list per sim found, and the new cache.
pub fn scan_roots(
    roots: &[(Sim, PathBuf)],
    old: &Cache,
    fingerprint: &str,
    now_s: u64,
) -> (Vec<(Sim, Vec<String>)>, Cache) {
    let mut new = Cache {
        version: CACHE_VERSION,
        scanned_at: now_s,
        credential: fingerprint.to_string(),
        packages: BTreeMap::new(),
    };
    let mut per_sim: BTreeMap<Sim, Vec<String>> = BTreeMap::new();
    for (sim, root) in roots {
        let found = scan_packages(&package_dirs(root), old, &mut new);
        per_sim.entry(*sim).or_default().extend(found);
    }
    let lists = per_sim.into_iter().map(|(sim, icaos)| (sim, finish(icaos))).collect();
    (lists, new)
}

fn now_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Posts one sim's list, retrying once after `retry_wait` on a transient
/// failure. A 404 (SkyNexus without the route yet) is silent.
pub async fn post(api: &ApiClient, credential: &str, sim: Sim, icaos: &[String], retry_wait: Duration) {
    let body = serde_json::json!({ "sim": sim.as_str(), "icaos": icaos });
    for attempt in 0..2 {
        match api.post_scenery(credential, &body).await {
            Ok(()) => {
                log::info!("scenery: {} airports reported for {}", icaos.len(), sim.as_str());
                return;
            }
            Err(ApiError::NotFound) => {
                log::debug!("scenery: SkyNexus has no scenery route yet");
                return;
            }
            Err(e @ (ApiError::Unauthorized | ApiError::Protocol(_))) => {
                log::warn!("scenery: {} not reported: {e}", sim.as_str());
                return;
            }
            Err(e) if attempt == 0 => {
                log::info!("scenery: {} not reported ({e}); one retry", sim.as_str());
                tokio::time::sleep(e.retry_after().map_or(retry_wait, |r| r.min(RETRY_WAIT))).await;
            }
            Err(e) => log::warn!("scenery: {} not reported: {e}", sim.as_str()),
        }
    }
}

async fn signed_in(credential: &mut watch::Receiver<Option<String>>) -> Option<String> {
    loop {
        if let Some(c) = credential.borrow_and_update().clone() {
            return Some(c);
        }
        credential.changed().await.ok()?;
    }
}

/// The runner: waits for a credential, scans when due, posts, and waits for
/// the next scan or another credential.
pub async fn run(mut credential: watch::Receiver<Option<String>>, api: ApiClient, cache_file: Option<PathBuf>) {
    tokio::time::sleep(START_DELAY).await;
    let mut cache = cache_file.as_deref().and_then(load_cache).unwrap_or_default();
    loop {
        let Some(cred) = signed_in(&mut credential).await else {
            return;
        };
        let fingerprint = credential_fingerprint(&cred);
        let wait = due_in(&cache, &fingerprint, now_s());
        if !wait.is_zero() {
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                changed = credential.changed() => if changed.is_err() { return },
            }
            continue;
        }
        let old = std::mem::take(&mut cache);
        let file = cache_file.clone();
        let scanned = tokio::task::spawn_blocking(move || {
            let started = std::time::Instant::now();
            let roots = installed_roots();
            let (lists, new) = scan_roots(&roots, &old, &fingerprint, now_s());
            log::info!(
                "scenery: {} package roots, {} packages scanned in {} ms",
                roots.len(),
                new.packages.len(),
                started.elapsed().as_millis()
            );
            if let Some(file) = file {
                if let Err(e) = save_cache(&file, &new) {
                    log::warn!("scenery: cache {}: {e}", file.display());
                }
            }
            (lists, new)
        })
        .await;
        let lists = match scanned {
            Ok((lists, new)) => {
                cache = new;
                lists
            }
            Err(e) => {
                log::warn!("scenery: scan failed: {e}");
                // Still wait a full period before the next try.
                cache = Cache {
                    version: CACHE_VERSION,
                    scanned_at: now_s(),
                    credential: credential_fingerprint(&cred),
                    packages: BTreeMap::new(),
                };
                Vec::new()
            }
        };
        for (sim, icaos) in lists {
            post(&api, &cred, sim, &icaos, RETRY_WAIT).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::bgl::tests::synthetic_bgl;
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("skynexus-scenery-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn package(dir: &Path, content_type: &str, title: &str, bgls: &[(&str, Vec<u8>)]) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("manifest.json"),
            serde_json::json!({ "content_type": content_type, "title": title }).to_string(),
        )
        .unwrap();
        let content: Vec<_> = bgls
            .iter()
            .map(|(rel, bytes)| {
                let p = dir.join(rel);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(&p, bytes).unwrap();
                serde_json::json!({ "path": rel, "size": bytes.len(), "date": 0 })
            })
            .collect();
        std::fs::write(
            dir.join("layout.json"),
            serde_json::json!({ "content": content }).to_string(),
        )
        .unwrap();
    }

    fn set_mtime(file: &Path, secs: u64) {
        std::fs::File::options()
            .write(true)
            .open(file)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(secs))
            .unwrap();
    }

    #[test]
    fn user_cfg_names_the_package_folder() {
        let cfg = "Version 1\r\n{Graphics\r\n\tPreset Custom\r\n}\r\nInstalledPackagesPath \"D:\\MSFS\\Packages\"\r\n";
        assert_eq!(installed_packages_path(cfg), Some(PathBuf::from(r"D:\MSFS\Packages")));
        assert_eq!(
            installed_packages_path("  InstalledPackagesPath\t\"C:\\a b\\Packages\"  \n"),
            Some(PathBuf::from(r"C:\a b\Packages"))
        );
        assert_eq!(installed_packages_path("InstalledPackagesPath \"\"\n"), None);
        assert_eq!(installed_packages_path("InstalledPackagesPathX \"C:\\x\"\n"), None);
        assert_eq!(installed_packages_path("Version 1\n"), None);
    }

    #[test]
    fn roots_come_from_each_install_s_user_cfg() {
        let d = temp("roots");
        let (appdata, local) = (d.join("Roaming"), d.join("Local"));
        let p2020 = d.join("P2020");
        let p2024 = d.join("P2024");
        std::fs::create_dir_all(&p2020).unwrap();
        std::fs::create_dir_all(&p2024).unwrap();
        let write = |dir: PathBuf, root: &Path| {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("UserCfg.opt"),
                format!("InstalledPackagesPath \"{}\"\n", root.display()),
            )
            .unwrap();
        };
        write(appdata.join("Microsoft Flight Simulator"), &p2020);
        // The Store copy of 2020 points at the same folder: one root.
        write(
            local.join("Packages/Microsoft.FlightSimulator_8wekyb3d8bbwe/LocalCache"),
            &p2020,
        );
        write(
            local.join("Packages/Microsoft.Limitless_8wekyb3d8bbwe/LocalCache"),
            &p2024,
        );
        // A 2024 Steam config pointing at a folder that is gone.
        write(appdata.join("Microsoft Flight Simulator 2024"), &d.join("gone"));
        assert_eq!(
            package_roots(&appdata, &local),
            vec![(Sim::Msfs2020, p2020), (Sim::Msfs2024, p2024)]
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn manifests_filter_packages() {
        let m = |ct: &str| Manifest {
            content_type: ct.into(),
            title: String::new(),
        };
        assert!(wanted("flytampa-eham-amsterdam", &m("SCENERY")));
        assert!(wanted("asobo-airport-kjfk", &m("scenery")));
        assert!(!wanted("flytampa-eham-amsterdam", &m("AIRCRAFT")));
        assert!(!wanted("some-livery", &m("LIVERY")));
        assert!(!wanted("x", &m("")));
        assert!(!wanted("fs-base", &m("SCENERY")));
        assert!(!wanted("fs-base-nav", &m("SCENERY")));
        assert!(!wanted("fs-base-genericairports", &m("SCENERY")));
        assert!(!wanted("asobo-modellib-texture", &m("SCENERY")));
        assert!(!wanted("navigraph-navdata", &m("SCENERY")));
    }

    #[test]
    fn icaos_are_uppercased_deduplicated_sorted_and_capped() {
        assert_eq!(
            finish(["ehrd", "EHAM", " eham ", "A320", "EH", "12AB", "EHAM1"].map(String::from)),
            vec!["A320".to_string(), "EHAM".into(), "EHRD".into()]
        );
        let many = (0..30_000u32)
            .map(|i| format!("K{:03}", i % 1000))
            .chain((0..26_000u32).map(|i| {
                let l = |n: u32| (b'A' + (n % 26) as u8) as char;
                format!("{}{}{}{}", l(i / 17_576), l(i / 676), l(i / 26), l(i))
            }));
        let out = finish(many);
        assert_eq!(out.len(), ICAOS_MAX);
        assert!(out.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn the_fallback_reads_titles_and_airport_folder_names() {
        assert_eq!(
            fallback_icaos("flytampa-amsterdam", "EHAM Amsterdam Schiphol"),
            vec!["EHAM"]
        );
        assert_eq!(
            fallback_icaos("asobo-airport-ksea-seattle", "Seattle Tacoma"),
            vec!["KSEA"]
        );
        // Lowercase title words and folder words not after "airport" are no ident.
        assert!(fallback_icaos("orbx-landmarks-london", "Orbx London Landmarks").is_empty());
        assert!(fallback_icaos("orbx-airfields-pack", "Orbx airport pack").is_empty());
    }

    #[test]
    fn packages_are_read_from_bgls_with_the_fallback_after() {
        let d = temp("packages");
        let root = d.join("Packages");
        package(
            &root.join("Community/flytampa-eham"),
            "SCENERY",
            "Amsterdam",
            &[
                ("scenery/eham/eham.bgl", synthetic_bgl(&[("EHAM", 0x44)])),
                ("scenery/global/x.BGL", synthetic_bgl(&[("EHRD", 0x44), ("EHAM", 0x44)])),
            ],
        );
        // Encrypted BGL: the title says the airport.
        package(
            &root.join("Official/OneStore/vendor-lfpg"),
            "SCENERY",
            "LFPG Paris",
            &[("scenery/a.bgl", vec![0x5a; 512])],
        );
        package(
            &root.join("Official/Steam/fs-base-nav"),
            "SCENERY",
            "",
            &[("a.bgl", synthetic_bgl(&[("KJFK", 0x44)]))],
        );
        package(
            &root.join("Community/some-aircraft"),
            "AIRCRAFT",
            "B738",
            &[("a.bgl", synthetic_bgl(&[("KLAX", 0x44)]))],
        );
        // Folders that are no package and a root that is neither.
        std::fs::create_dir_all(root.join("Community/empty")).unwrap();
        package(&root.join("Other/x"), "SCENERY", "KBOS", &[]);
        let roots = vec![(Sim::Msfs2020, root.clone())];
        let (lists, cache) = scan_roots(&roots, &Cache::default(), "fp", 1_000);
        assert_eq!(
            lists,
            vec![(Sim::Msfs2020, vec!["EHAM".to_string(), "EHRD".into(), "LFPG".into()])]
        );
        assert_eq!(cache.packages.len(), 4);
        assert_eq!(
            (cache.version, cache.scanned_at, cache.credential.as_str()),
            (CACHE_VERSION, 1_000, "fp")
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_package_without_layout_is_walked() {
        let d = temp("walk");
        let p = d.join("pkg-kbos");
        package(
            &p,
            "SCENERY",
            "",
            &[("deep/er/kbos.bgl", synthetic_bgl(&[("KBOS", 0x44)]))],
        );
        std::fs::remove_file(p.join("layout.json")).unwrap();
        assert_eq!(scan_package(&p), vec!["KBOS"]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn layout_paths_never_leave_the_package() {
        let d = temp("layout");
        let p = d.join("pkg");
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(
            p.join("layout.json"),
            r#"{"content":[{"path":"../outside.bgl"},{"path":"scenery\\in.bgl"},{"path":"a.xml"}]}"#,
        )
        .unwrap();
        assert_eq!(bgl_files(&p), vec![p.join("scenery/in.bgl")]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_package_with_too_many_airports_is_left_out() {
        let d = temp("toomany");
        let p = d.join("world-pack");
        let idents: Vec<String> = (0..=PACKAGE_AIRPORTS_MAX).map(|i| format!("K{i:03}")).collect();
        let airports: Vec<(&str, u32)> = idents.iter().map(|s| (s.as_str(), 0x44)).collect();
        package(&p, "SCENERY", "KXXX world", &[("a.bgl", synthetic_bgl(&airports))]);
        assert!(scan_package(&p).is_empty());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn unchanged_packages_come_from_the_cache_and_changed_ones_are_read_again() {
        let d = temp("cache");
        let root = d.join("Packages");
        let p = root.join("Community").join("vendor-eham");
        package(&p, "SCENERY", "", &[("a.bgl", synthetic_bgl(&[("EHAM", 0x44)]))]);
        set_mtime(&p.join("manifest.json"), 1_000_000);
        set_mtime(&p.join("layout.json"), 1_000_000);
        let roots = vec![(Sim::Msfs2024, root.clone())];
        let (lists, mut cache) = scan_roots(&roots, &Cache::default(), "fp", 1);
        assert_eq!(lists, vec![(Sim::Msfs2024, vec!["EHAM".to_string()])]);

        // Unchanged: what the cache says, without reading the BGL.
        let key = p.display().to_string();
        cache.packages.get_mut(&key).unwrap().icaos = vec!["ZZZZ".into()];
        let (lists, cache2) = scan_roots(&roots, &cache, "fp", 2);
        assert_eq!(lists, vec![(Sim::Msfs2024, vec!["ZZZZ".to_string()])]);

        // An update rewrites the layout: read again.
        set_mtime(&p.join("layout.json"), 2_000_000);
        let (lists, cache3) = scan_roots(&roots, &cache2, "fp", 3);
        assert_eq!(lists, vec![(Sim::Msfs2024, vec!["EHAM".to_string()])]);

        // A removed package leaves the cache.
        std::fs::remove_dir_all(&p).unwrap();
        let (lists, cache4) = scan_roots(&roots, &cache3, "fp", 4);
        assert_eq!(lists, vec![(Sim::Msfs2024, vec![])]);
        assert!(cache4.packages.is_empty());

        // The file round-trips; another version is no cache.
        let file = d.join("cfg").join(CACHE_FILE);
        save_cache(&file, &cache3).unwrap();
        assert_eq!(load_cache(&file), Some(cache3.clone()));
        let old = Cache { version: 0, ..cache3 };
        save_cache(&file, &old).unwrap();
        assert_eq!(load_cache(&file), None);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_scan_is_due_every_six_hours_or_for_another_credential() {
        let c = Cache {
            version: CACHE_VERSION,
            scanned_at: 10_000,
            credential: "fp".into(),
            packages: BTreeMap::new(),
        };
        assert_eq!(due_in(&Cache::default(), "fp", 10_000), Duration::ZERO);
        assert_eq!(due_in(&c, "fp", 10_000), EVERY);
        assert_eq!(due_in(&c, "fp", 10_000 + 3600), EVERY - Duration::from_secs(3600));
        assert_eq!(due_in(&c, "fp", 10_000 + EVERY.as_secs()), Duration::ZERO);
        assert_eq!(due_in(&c, "other", 10_001), Duration::ZERO);
        assert_eq!(due_in(&c, "fp", 9_000), Duration::ZERO);
    }

    #[tokio::test]
    async fn posts_retry_once_and_a_missing_route_is_silent() {
        use wiremock::matchers::{body_json, header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let s = MockServer::start().await;
        let api = ApiClient::new(&s.uri());
        let icaos = vec!["EHAM".to_string()];

        Mock::given(method("POST"))
            .and(path("/api/connector/scenery"))
            .and(header("authorization", "Bearer snc_1"))
            .and(header("x-connector-version", env!("CARGO_PKG_VERSION")))
            .and(body_json(serde_json::json!({ "sim": "msfs2020", "icaos": ["EHAM"] })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&s)
            .await;
        post(&api, "snc_1", Sim::Msfs2020, &icaos, Duration::ZERO).await;
        s.verify().await;
        s.reset().await;

        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503))
            .expect(2)
            .mount(&s)
            .await;
        post(&api, "snc_1", Sim::Msfs2024, &icaos, Duration::ZERO).await;
        s.verify().await;
        s.reset().await;

        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&s)
            .await;
        post(&api, "snc_1", Sim::Msfs2024, &icaos, Duration::ZERO).await;
        s.verify().await;
    }
}
