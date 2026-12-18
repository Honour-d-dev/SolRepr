//! Finding solc binaries on a machine. Discovery is a table over framework
//! store layouts — svm/Foundry, solc-select, Hardhat — then `PATH`, in that
//! order; within a store the first matching candidate wins.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use semver::Version;

use crate::{Error, Solc};

/// Where a discovered compiler came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Store {
    /// The svm data directory, shared by the `svm` CLI and Foundry.
    Svm,
    /// `solc-select`'s artifact directory.
    SolcSelect,
    /// Hardhat's downloaded-compiler cache.
    Hardhat,
    /// A `solc` found on `PATH`.
    Path,
}

impl Store {
    /// The name used in diagnostics and logs.
    pub fn name(self) -> &'static str {
        match self {
            Self::Svm => "svm",
            Self::SolcSelect => "solc-select",
            Self::Hardhat => "hardhat",
            Self::Path => "PATH",
        }
    }
}

/// A compiler binary found on the machine. `version` is a filename claim, or a
/// `--version` probe for [`Store::Path`], not a fact; `Solc::new` verifies it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    pub version: Version,
    pub path: PathBuf,
    pub store: Store,
}

/// The directories and search path discovery reads. Tests point it at fixture
/// trees so discovery never touches the real `$HOME`; `path` is `None` when no
/// `PATH` lookup should happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stores {
    /// The user's home directory; framework stores are relative to it.
    pub home: PathBuf,
    /// The svm data directory.
    pub svm: PathBuf,
    /// The platform cache directory; Hardhat's store is relative to it.
    pub caches: PathBuf,
    /// The search path to scan for a bare `solc`.
    pub path: Option<OsString>,
}

impl Stores {
    /// Read every location from the environment.
    pub fn from_env() -> Self {
        let home = home_dir();
        Self {
            svm: svm_dir(&home),
            caches: cache_dir(&home),
            home,
            path: std::env::var_os("PATH"),
        }
    }
}

/// Every compiler the machine has, newest first and deduplicated by version.
/// Equal versions keep the earlier store in discovery order, so the result says
/// which copy [`Solc::new`] would prefer.
pub fn installed(stores: &Stores) -> Vec<Installed> {
    let mut found = candidates(stores);
    found.sort_by(|a, b| b.version.cmp(&a.version));
    found.dedup_by(|a, b| a.version == b.version);
    found
}

/// The compiler for an exact version, verified against its `--version` output.
/// `None` when no candidate claims it or every candidate was unusable — a stale
/// file, a foreign-platform binary, or a lying filename is skipped, not reported.
pub(crate) fn find(stores: &Stores, version: &Version) -> Option<Solc> {
    for candidate in candidates(stores) {
        if &candidate.version != version {
            continue;
        }
        if let Ok(solc) = Solc::at_path(&candidate.path)
            && solc.version() == version
        {
            return Some(solc);
        }
    }
    None
}

fn candidates(stores: &Stores) -> Vec<Installed> {
    let mut found = svm_compilers(stores);
    found.extend(solc_select_compilers(stores));
    found.extend(hardhat_compilers(stores));
    found.extend(path_compilers(stores));
    found
}

fn svm_compilers(stores: &Stores) -> Vec<Installed> {
    entries(&stores.svm)
        .into_iter()
        .filter_map(|entry| {
            if !entry.path().is_dir() {
                return None;
            }
            let version = Version::parse(entry.file_name().to_str()?).ok()?;
            let path = svm_binary(&entry.path(), &version, exe_suffix())?;
            Some(Installed {
                version,
                path,
                store: Store::Svm,
            })
        })
        .collect()
}

/// svm-rs writes `solc-<version>` on every platform; accept a suffixed copy too
/// for tools that add one.
fn svm_binary(directory: &Path, version: &Version, suffix: &str) -> Option<PathBuf> {
    let plain = directory.join(format!("solc-{version}"));
    if plain.is_file() {
        return Some(plain);
    }
    if suffix.is_empty() {
        return None;
    }
    let suffixed = directory.join(format!("solc-{version}{suffix}"));
    suffixed.is_file().then_some(suffixed)
}

fn solc_select_compilers(stores: &Stores) -> Vec<Installed> {
    let root = stores.home.join(".solc-select").join("artifacts");
    entries(&root)
        .into_iter()
        .filter_map(|entry| {
            let name = entry.file_name();
            let version = Version::parse(name.to_str()?.strip_prefix("solc-")?).ok()?;
            let binary = entry.path().join(format!("solc-{version}{}", exe_suffix()));
            binary.is_file().then(|| Installed {
                version,
                path: binary,
                store: Store::SolcSelect,
            })
        })
        .collect()
}

fn hardhat_compilers(stores: &Stores) -> Vec<Installed> {
    let Some(current) = hardhat_platform() else {
        return Vec::new();
    };
    scan_hardhat(&hardhat_cache_root(stores), current, cfg!(windows))
}

fn scan_hardhat(root: &Path, current: &str, windows: bool) -> Vec<Installed> {
    let mut found = Vec::new();
    for cache in ["compilers-v2", "compilers-v3"] {
        for platform in entries(&root.join(cache)) {
            if !platform.file_name().to_str().is_some_and(|name| name.eq_ignore_ascii_case(current)) {
                continue;
            }
            for entry in entries(&platform.path()) {
                let name = entry.file_name();
                let Some(version) = name.to_str().and_then(hardhat_version) else {
                    continue;
                };
                if entry.path().is_file() {
                    found.push(Installed {
                        version,
                        path: entry.path(),
                        store: Store::Hardhat,
                    });
                }
            }
        }
    }
    if windows {
        // Hardhat 3 extracts zipped Windows builds to `compilers-v3/<version>/solc.exe`.
        for entry in entries(&root.join("compilers-v3")) {
            if !entry.path().is_dir() {
                continue;
            }
            let Some(version) = entry.file_name().to_str().and_then(|name| Version::parse(name).ok()) else {
                continue;
            };
            let binary = entry.path().join("solc.exe");
            if binary.is_file() {
                found.push(Installed {
                    version,
                    path: binary,
                    store: Store::Hardhat,
                });
            }
        }
    }
    found
}

fn hardhat_version(name: &str) -> Option<Version> {
    if name.ends_with(".zip") || name.ends_with(".does.not.work") {
        return None;
    }
    let (_, rest) = name.split_once("-v")?;
    let version = rest.split('+').next().unwrap_or(rest);
    let version = version.strip_suffix(exe_suffix()).unwrap_or(version);
    Version::parse(version).ok()
}

/// Hardhat's compiler cache root: env-paths puts a `Cache` component on Windows.
fn hardhat_cache_root(stores: &Stores) -> PathBuf {
    #[cfg(windows)]
    {
        stores.caches.join("hardhat-nodejs").join("Cache")
    }
    #[cfg(not(windows))]
    {
        stores.caches.join("hardhat-nodejs")
    }
}

/// Hardhat's compiler cache directory name for the current platform.
fn hardhat_platform() -> Option<&'static str> {
    hardhat_platform_for(std::env::consts::OS, std::env::consts::ARCH)
}

fn hardhat_platform_for(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("windows", "x86_64" | "aarch64") => Some("windows-amd64"),
        ("macos", "x86_64" | "aarch64") => Some("macosx-amd64"),
        ("linux", "x86_64") => Some("linux-amd64"),
        ("linux", "aarch64") => Some("linux-arm64"),
        _ => None,
    }
}

fn path_compilers(stores: &Stores) -> Vec<Installed> {
    let Some(path) = &stores.path else {
        return Vec::new();
    };
    std::env::split_paths(path)
        .map(|directory| directory.join(format!("solc{}", exe_suffix())))
        .filter(|binary| binary.is_file())
        .filter_map(|binary| {
            probe(&binary).ok().map(|version| Installed {
                version,
                path: binary,
                store: Store::Path,
            })
        })
        .take(1)
        .collect()
}

/// The version a binary reports, or an error explaining why it is unusable.
pub(crate) fn probe(path: &Path) -> Result<Version, Error> {
    let output = retrying(|| Command::new(path).arg("--version").output()).map_err(|source| Error::Spawn {
        path: path.to_path_buf(),
        source,
    })?;
    let reported = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if !output.status.success() {
        return Err(Error::Unrecognized {
            path: path.to_path_buf(),
            output: reported,
        });
    }
    reported_version(&reported).ok_or_else(|| Error::Unrecognized {
        path: path.to_path_buf(),
        output: reported,
    })
}

/// Run `run` until it stops failing with [`std::io::ErrorKind::ExecutableFileBusy`]:
/// a binary another process is still writing is a wait, not a verdict. Every
/// other error returns immediately.
pub(crate) fn retrying<T>(mut run: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    for _ in 0..100 {
        match run() {
            Err(source) if source.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                std::thread::sleep(std::time::Duration::from_millis(2))
            }
            result => return result,
        }
    }
    run()
}

/// The first Solidity version in `solc --version` output. Tokens are matched
/// whole so `0.8.2` is not read out of `0.8.28`, and metadata is cut at the
/// first `+` because it is not valid semver.
fn reported_version(output: &str) -> Option<Version> {
    output
        .split_whitespace()
        .map(|token| {
            token.trim_matches(|character: char| {
                !character.is_ascii_alphanumeric() && character != '.' && character != '+' && character != '-'
            })
        })
        .map(|token| token.trim_start_matches('v'))
        .find_map(|token| Version::parse(token.split('+').next().unwrap_or(token)).ok())
}

fn entries(path: &Path) -> Vec<std::fs::DirEntry> {
    let Ok(directory) = std::fs::read_dir(path) else {
        return Vec::new();
    };
    directory.filter_map(Result::ok).collect()
}

fn exe_suffix() -> &'static str {
    if cfg!(windows) { ".exe" } else { "" }
}

fn home_dir() -> PathBuf {
    home_from(std::env::var_os("HOME"), std::env::var_os("USERPROFILE"))
}

#[cfg(windows)]
fn home_from(home: Option<OsString>, userprofile: Option<OsString>) -> PathBuf {
    userprofile.or(home).map_or_else(|| PathBuf::from("."), PathBuf::from)
}

#[cfg(not(windows))]
fn home_from(home: Option<OsString>, userprofile: Option<OsString>) -> PathBuf {
    home.or(userprofile).map_or_else(|| PathBuf::from("."), PathBuf::from)
}

fn svm_dir(home: &Path) -> PathBuf {
    #[cfg(feature = "install")]
    {
        let _ = home;
        svm_rs::data_dir().to_path_buf()
    }
    #[cfg(not(feature = "install"))]
    {
        // Mirrors svm-rs: `~/.svm` unless absent and a data-directory copy exists.
        let legacy = home.join(".svm");
        let shared = data_dir(home).join("svm");
        if !legacy.exists() && shared.exists() { shared } else { legacy }
    }
}

#[cfg(not(feature = "install"))]
fn data_dir(home: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(directory) = std::env::var_os("APPDATA") {
            return PathBuf::from(directory);
        }
    }
    #[cfg(target_os = "macos")]
    {
        return home.join("Library").join("Application Support");
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        if let Some(directory) = std::env::var_os("XDG_DATA_HOME") {
            return PathBuf::from(directory);
        }
    }
    home.join(".local").join("share")
}

fn cache_dir(home: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(directory) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(directory);
        }
    }
    #[cfg(target_os = "macos")]
    {
        return home.join("Library").join("Caches");
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        if let Some(directory) = std::env::var_os("XDG_CACHE_HOME") {
            return PathBuf::from(directory);
        }
    }
    home.join(".cache")
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::PathBuf;

    use semver::Version;

    use super::{Store, hardhat_platform_for, home_from, reported_version, retrying, scan_hardhat, svm_binary};

    #[test]
    fn svm_binary_reads_both_naming_shapes() {
        let temp = tempfile::tempdir().expect("temp dir");
        let directory = temp.path().join("0.8.39");
        std::fs::create_dir_all(&directory).expect("version dir");
        let version = Version::new(0, 8, 39);
        std::fs::write(directory.join("solc-0.8.39"), "").expect("write");
        assert_eq!(svm_binary(&directory, &version, ".exe"), Some(directory.join("solc-0.8.39")));
        std::fs::remove_file(directory.join("solc-0.8.39")).expect("remove");
        std::fs::write(directory.join("solc-0.8.39.exe"), "").expect("write");
        assert_eq!(svm_binary(&directory, &version, ".exe"), Some(directory.join("solc-0.8.39.exe")));
        assert_eq!(svm_binary(&directory, &version, ""), None);
    }

    #[test]
    fn hardhat_platform_names_match_hardhat() {
        assert_eq!(hardhat_platform_for("windows", "x86_64"), Some("windows-amd64"));
        assert_eq!(hardhat_platform_for("windows", "aarch64"), Some("windows-amd64"));
        assert_eq!(hardhat_platform_for("macos", "x86_64"), Some("macosx-amd64"));
        assert_eq!(hardhat_platform_for("macos", "aarch64"), Some("macosx-amd64"));
        assert_eq!(hardhat_platform_for("linux", "x86_64"), Some("linux-amd64"));
        assert_eq!(hardhat_platform_for("linux", "aarch64"), Some("linux-arm64"));
        assert_eq!(hardhat_platform_for("freebsd", "x86_64"), None);
    }

    #[test]
    fn hardhat_scan_skips_archives_and_reads_windows_version_dirs() {
        let temp = tempfile::tempdir().expect("temp dir");
        let root = temp.path();
        let platform = root.join("compilers-v3").join("windows-amd64");
        std::fs::create_dir_all(&platform).expect("platform dir");
        std::fs::write(platform.join("solc-windows-amd64-v0.8.39+commit.ce47f2c8.exe"), "").expect("write");
        std::fs::write(platform.join("solc-windows-amd64-v0.8.38+commit.11111111.zip"), "").expect("write");
        std::fs::write(platform.join("solc-windows-amd64-v0.8.37+commit.22222222.does.not.work"), "").expect("write");
        let extracted = root.join("compilers-v3").join("0.8.36");
        std::fs::create_dir_all(&extracted).expect("version dir");
        std::fs::write(extracted.join("solc.exe"), "").expect("write");

        let found = scan_hardhat(root, "windows-amd64", true);
        let mut versions: Vec<_> = found.iter().map(|entry| entry.version.to_string()).collect();
        versions.sort();
        assert_eq!(versions, ["0.8.36", "0.8.39"]);
        assert!(found.iter().all(|entry| entry.store == Store::Hardhat));

        let mac = root.join("compilers-v2").join("macosx-amd64");
        std::fs::create_dir_all(&mac).expect("mac dir");
        std::fs::write(mac.join("solc-macosx-amd64-v0.8.35+commit.33333333"), "").expect("write");
        let found = scan_hardhat(root, "macosx-amd64", false);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].version.to_string(), "0.8.35");
    }

    #[test]
    fn home_prefers_the_platform_variable() {
        let home = OsString::from("/home/me");
        let profile = OsString::from("C:\\Users\\me");
        let preferred = if cfg!(windows) { profile.clone() } else { home.clone() };
        assert_eq!(home_from(Some(home.clone()), Some(profile.clone())), PathBuf::from(preferred));
        assert_eq!(home_from(None, Some(profile.clone())), PathBuf::from(profile));
        assert_eq!(home_from(Some(home.clone()), None), PathBuf::from(home));
        assert_eq!(home_from(None, None), PathBuf::from("."));
    }

    #[test]
    fn retrying_waits_for_a_busy_binary() {
        let mut attempts = 0;
        let result = retrying(|| {
            attempts += 1;
            if attempts < 3 {
                Err(std::io::Error::from(std::io::ErrorKind::ExecutableFileBusy))
            } else {
                Ok(attempts)
            }
        })
        .unwrap();
        assert_eq!(result, 3);
    }

    #[test]
    fn reported_versions_are_matched_as_tokens() {
        let output = "solc, the solidity compiler commandline interface\nVersion: 0.8.28+commit.7893614a.Linux.g++\n";
        assert_eq!(reported_version(output).unwrap().to_string(), "0.8.28");
    }

    #[test]
    fn build_metadata_is_not_mistaken_for_the_version() {
        let output = "Version: 0.8.2+commit.661d1103.Linux.g++";
        let version = reported_version(output).unwrap();
        assert_eq!(version, semver::Version::new(0, 8, 2));
    }

    #[test]
    fn output_without_a_version_is_none() {
        assert!(reported_version("solc, the solidity compiler").is_none());
    }
}
