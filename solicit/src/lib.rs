//! A client for the Solidity compiler: find, verify, optionally install, and drive `solc`.
//!
//! solc is a process, not a library — there is no stable linkable API, so every
//! caller speaks Standard JSON to a child process. This module hides everything
//! around that: where compilers live on a machine, whether a binary really
//! reports the version its filename claims, how a missing version is installed,
//! and how solc's Standard JSON output is decoded.
//!
//! The interface has two halves:
//!
//! - **Provisioning.** [`installed`] lists what the machine has and
//!   [`Solc::new`] selects an exact version and verifies it, downloading a
//!   missing one when this build has the `install` feature.
//! - **Compiling.** [`Solc::compile`] pipes the sources and its [`Config`]
//!   through `solc --standard-json` and returns the decoded
//!   [`schema::StandardJSONOutput`].
//!
//! Invariants worth knowing before calling:
//!
//! - Versions are exact. A range or alias cannot be passed at all: the
//!   interface takes [`semver::Version`], not a string.
//! - `solc` exits 0 even when compilation fails, so the exit status is carried
//!   in [`CompileOutput`] rather than turned into an error. Only a failure to
//!   spawn the process or to parse its stdout is an [`Error`].
//! - [`installed`] reports filename-derived versions and does not verify them
//!   (`SOLC_PATH` and `PATH` are the exceptions: they have no version in their
//!   names, so they are probed once). [`Solc::new`] verifies the binary it returns.
//! - A download happens only in builds that enabled `install`: the default
//!   build reports [`Error::NotFound`] instead, so no call can fetch over the
//!   network by accident.
//! - Compilers found by [`Solc::new`] come from `SOLC_PATH` first, then
//!   framework-managed stores — svm/Foundry, solc-select, Hardhat — and only
//!   then from `PATH`.
//!
//! Standard JSON schema types are owned by the `solc` crate and re-exported as
//! `schema`; discovery types and layout are in `stores`; `Solc` and how it runs
//! are here.

mod stores;
mod types;

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use solc::{Source, StandardJSONInput};

use crate::stores::{probe, retrying};

pub use solc as schema;
pub use stores::{Installed, Store, Stores, installed};
pub use types::{CompileOutput, Config, Error};

/// A compiler binary, identified by where it is and what it reports, plus the
/// configuration it compiles with.
///
/// Constructing one runs `--version`, so the version is a fact rather than a
/// filename claim. The configuration starts as [`Config::default`] and is
/// tuned through [`Solc::config_mut`] — clone the compiler when the same
/// binary serves two projects or two configurations; cloning does not probe
/// again.
#[derive(Debug, Clone)]
pub struct Solc {
    executable: PathBuf,
    version: semver::Version,
    config: Config,
}

impl Solc {
    /// The compiler for `version`: found in `stores`, or downloaded when this
    /// build has the `install` feature.
    pub fn new(stores: &Stores, version: &semver::Version) -> Result<Self, Error> {
        if let Some(solc) = stores::find(stores, version) {
            return Ok(solc);
        }
        install(version)
    }

    /// The compiler at `executable`, after checking what it reports.
    pub fn at_path(executable: impl Into<PathBuf>) -> Result<Self, Error> {
        let executable = executable.into();
        let version = probe(&executable)?;
        Ok(Self {
            executable,
            version,
            config: Config::default(),
        })
    }

    pub fn version(&self) -> &semver::Version {
        &self.version
    }

    pub fn path(&self) -> &std::path::Path {
        &self.executable
    }

    /// The configuration this compiler applies to every compile.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Tune one configuration field at a time; the compiler applies them all
    /// on the next compile.
    pub fn config_mut(&mut self) -> &mut Config {
        &mut self.config
    }

    /// Compile `sources` under the current configuration, returning
    /// diagnostics and the raw output. The sources are the only per-compile
    /// input; everything else comes from [`Solc::config`].
    ///
    /// A non-zero exit is not an error here: solc exits 0 even when it reports
    /// compilation errors, so a non-zero status means the invocation itself
    /// went wrong and the caller can inspect [`CompileOutput::status`]. Only a
    /// spawn failure or unparseable stdout is an [`Error`].
    pub fn compile(&self, sources: HashMap<PathBuf, Source>) -> Result<CompileOutput, Error> {
        let config = &self.config;
        if config.no_import_callback && !config.allow_paths.is_empty() {
            return Err(Error::NoImportCallbackWithAllowPaths);
        }

        let mut command = Command::new(&self.executable);
        if let Some(root) = &config.root {
            command.current_dir(root);
        }
        command
            .arg("--standard-json")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        for path in &config.include_paths {
            command.arg("--include-path").arg(path);
        }
        if !config.allow_paths.is_empty() {
            let allow_paths = config
                .allow_paths
                .iter()
                .map(|path| path.to_string_lossy())
                .collect::<Vec<_>>()
                .join(",");
            command.arg("--allow-paths").arg(allow_paths);
        }
        if config.no_import_callback {
            command.arg("--no-import-callback");
        }

        let input = StandardJSONInput {
            language: config.language.clone(),
            sources,
            settings: config.settings.clone(),
        };

        let mut child = retrying(|| command.spawn()).map_err(|source| Error::Spawn {
            path: self.executable.clone(),
            source,
        })?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| Error::Io(std::io::Error::other("solc stdin was not piped")))?;
        stdin.write_all(standard_json(&input).as_bytes())?;
        drop(stdin);

        let output = child.wait_with_output()?;
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        let output_json: solc::StandardJSONOutput = if stdout.trim().is_empty() {
            solc::StandardJSONOutput::default()
        } else {
            serde_json::from_str(&stdout).map_err(|source| Error::InvalidOutput { source })?
        };

        Ok(CompileOutput {
            status: output.status,
            stderr,
            output: output_json,
        })
    }
}

/// What [`Solc::new`] does with a version the machine does not have: fetch it
/// when this build can, report it when it cannot.
#[cfg(feature = "install")]
fn install(version: &semver::Version) -> Result<Solc, Error> {
    let path = svm_rs::blocking_install(version).map_err(|error| Error::Install {
        version: version.clone(),
        error: error.to_string(),
    })?;
    let solc = Solc::at_path(&path)?;
    if solc.version() != version {
        return Err(Error::VersionMismatch {
            path,
            expected: version.clone(),
            reported: solc.version().to_string(),
        });
    }
    Ok(solc)
}

#[cfg(not(feature = "install"))]
fn install(version: &semver::Version) -> Result<Solc, Error> {
    Err(Error::NotFound { version: version.clone() })
}

/// The Standard JSON document for `input`.
fn standard_json(input: &StandardJSONInput) -> String {
    serde_json::to_string(input).expect("the Standard JSON input is serializable")
}
