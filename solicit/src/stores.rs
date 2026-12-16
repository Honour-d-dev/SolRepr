//! Finding solc binaries on a machine.
//!
//! Each framework that compiles Solidity keeps its own compiler store, and a
//! machine commonly has several: Foundry and the `svm` CLI share one, solc-select
//! has its own, and Hardhat downloads into its cache. Discovery is a table over
//! those layouts rather than a trait per store — the variation is data (a
//! directory and a filename shape), not behaviour.
//!
//! Order is part of the interface: `SOLC_PATH` first because it is explicit,
//! then framework stores, then `PATH`. Within a store, the first matching
//! candidate wins.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use semver::Version;

use crate::{Error, Solc};

/// Where a discovered compiler came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Store {
    /// The executable named by `SOLC_PATH`.
    SolcPath,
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
            Self::SolcPath => "SOLC_PATH",
            Self::Svm => "svm",
            Self::SolcSelect => "solc-select",
            Self::Hardhat => "hardhat",
            Self::Path => "PATH",
        }
    }
}

/// A compiler binary found on the machine.
///
/// `version` comes from the filename, or from a single `--version` probe for
/// [`Store::SolcPath`] and [`Store::Path`]. It is a claim, not a fact;
/// `Solc::new` verifies the binary it returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    pub version: Version,
    pub path: PathBuf,
    pub store: Store,
}

/// The directories and search path discovery reads.
///
/// A parameter bundle, not configuration: tests point it at fixture trees so
/// discovery never touches the real `$HOME`, and `path` is `None` when no
/// `PATH` lookup should happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stores {
    /// The executable named by `SOLC_PATH`; explicit, so it wins every store.
    pub solc_path: Option<PathBuf>,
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
            solc_path: std::env::var_os("SOLC_PATH").map(PathBuf::from),
            svm: svm_dir(&home),
            caches: cache_dir(&home),
            home,
            path: std::env::var_os("PATH"),
        }
    }
}

/// Every compiler the machine has, newest first and deduplicated by version.
///
/// Equal versions found in more than one store collapse to the earlier store in
/// discovery order, so the result says which copy `Solc::new` would prefer.
pub fn installed(stores: &Stores) -> Vec<Installed> {
    let mut found = candidates(stores);
    found.sort_by(|a, b| b.version.cmp(&a.version));
    found.dedup_by(|a, b| a.version == b.version);
    found
}

/// The compiler for an exact version, verified against its `--version` output.
///
/// `None` when no candidate claims the version, or every candidate that did was
/// unusable — a stale file, a binary for another platform, or a filename that
/// lied. Verification failures are skipped rather than reported, because
/// discovery is allowed to find junk.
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
    let mut found = solc_path_compiler(stores);
    found.extend(svm_compilers(stores));
    found.extend(solc_select_compilers(stores));
    found.extend(hardhat_compilers(stores));
    found.extend(path_compilers(stores));
    found
}

fn solc_path_compiler(stores: &Stores) -> Vec<Installed> {
    let Some(binary) = &stores.solc_path else {
        return Vec::new();
    };
    if !binary.is_file() {
        return Vec::new();
    }
    probe(binary)
        .ok()
        .map(|version| Installed {
            version,
            path: binary.clone(),
            store: Store::SolcPath,
        })
        .into_iter()
        .collect()
}

fn svm_compilers(stores: &Stores) -> Vec<Installed> {
    entries(&stores.svm)
        .into_iter()
        .filter_map(|entry| {
            if !entry.path().is_dir() {
                return None;
            }
            let version = Version::parse(entry.file_name().to_str()?).ok()?;
            let binary = entry.path().join(format!("solc-{version}{}", exe_suffix()));
            binary.is_file().then(|| Installed {
                version,
                path: binary,
                store: Store::Svm,
            })
        })
        .collect()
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
    let root = stores.caches.join("hardhat-nodejs");
    let mut found = Vec::new();
    for cache in ["compilers-v2", "compilers-v3"] {
        for platform in entries(&root.join(cache)) {
            for entry in entries(&platform.path()) {
                let name = entry.file_name();
                let Some((_, rest)) = name.to_str().and_then(|name| name.split_once("-v")) else {
                    continue;
                };
                let version = rest.split('+').next().unwrap_or(rest);
                let Ok(version) = Version::parse(version) else {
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
    found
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

/// Run `run` until it stops failing with `ETXTBSY`.
///
/// A binary another process is still writing cannot be executed yet — a package
/// manager installing a compiler is the real case — and that is a wait rather
/// than a verdict. Every other error returns immediately.
pub(crate) fn retrying<T>(mut run: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    for _ in 0..100 {
        match run() {
            Err(source) if source.raw_os_error() == Some(26) => std::thread::sleep(std::time::Duration::from_millis(2)),
            result => return result,
        }
    }
    run()
}

/// The first Solidity version in `solc --version` output.
///
/// Tokens are matched whole rather than by substring: build metadata makes
/// `0.8.2` a substring of `0.8.28`, and the metadata suffix is not valid semver
/// (`+commit.7893614a.Linux.g++`), so it is cut at the first `+`.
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
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map_or_else(|| PathBuf::from("."), PathBuf::from)
}

fn svm_dir(home: &Path) -> PathBuf {
    #[cfg(feature = "install")]
    {
        let _ = home;
        svm_rs::data_dir().to_path_buf()
    }
    #[cfg(not(feature = "install"))]
    {
        // Mirrors `svm-rs`'s own resolution: `~/.svm` unless it is absent and a
        // data-directory copy exists.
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
    use super::reported_version;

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
