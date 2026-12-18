//! The process-facing types the crate's interface is made of: what configures
//! the child process, what the process gives back, and the error taxonomy.
//!
//! Standard JSON schema types are owned by the `solc` crate and re-exported as
//! `schema`; this module keeps only the facts the schema cannot express.

use std::fmt;
use std::path::PathBuf;
use std::process::ExitStatus;

use semver::Version;
use solc::{Language, Optimizer, Settings, Severity, StandardJSONOutput};

// ── What we pass ─────────────────────────────────────────────────────────

/// Everything fixed about how a compiler is invoked: the process context and
/// the schema halves of the Standard JSON document. Only the sources vary per
/// compile, so they are not here — they are [`Solc::compile`]'s argument.
///
/// [`Solc::compile`]: crate::Solc::compile
#[derive(Debug, Clone)]
pub struct Config {
    /// The working directory for the child process; relative imports and
    /// `--include-path` entries resolve against it, and solc's base path
    /// defaults to it. `None` inherits the calling process's directory.
    pub root: Option<PathBuf>,
    /// Directories added with `--include-path`.
    pub include_paths: Vec<PathBuf>,
    /// Directories added with `--allow-paths`, comma-joined.
    pub allow_paths: Vec<PathBuf>,
    /// `--no-import-callback`: solc must not read any source it was not handed.
    pub no_import_callback: bool,
    /// The source language; Solidity unless changed.
    pub language: Language,
    /// The compilation settings; output selection lives inside.
    pub settings: Settings,
}

/// Defaults: Solidity, the caller's working directory, diagnostics without
/// artifacts, optimizer enabled at 200 runs. `evm_version` stays `None` —
/// pinned, it would hard-error compilers too old to know it.
impl Default for Config {
    fn default() -> Self {
        Self {
            root: None,
            include_paths: Vec::new(),
            allow_paths: Vec::new(),
            no_import_callback: false,
            language: Language::Solidity,
            settings: Settings {
                optimizer: Some(Optimizer {
                    enabled: Some(true),
                    runs: Some(200),
                    details: None,
                }),
                ..Settings::default()
            },
        }
    }
}

// ── Output ──────────────────────────────────────────────────────────

/// What one invocation produced: the process's own output plus its JSON.
#[derive(Debug)]
pub struct CompileOutput {
    /// solc's exit status. Zero does not mean the code compiled.
    pub status: ExitStatus,
    /// Whatever solc wrote to stderr; it is not part of the JSON contract.
    pub stderr: String,
    /// The decoded Standard JSON output.
    pub output: StandardJSONOutput,
}

impl CompileOutput {
    /// Whether solc reported at least one error, regardless of exit status.
    pub fn has_errors(&self) -> bool {
        self.output
            .errors
            .as_ref()
            .is_some_and(|errors| errors.iter().any(|diagnostic| diagnostic.severity == Severity::Error))
    }
}

// ── Errors ───────────────────────────────────────────────────────────────

/// Everything that can go wrong between asking for a compiler and reading its
/// diagnostics.
#[derive(Debug)]
pub enum Error {
    /// A file operation around the compiler failed.
    Io(std::io::Error),
    /// The binary could not be executed at all: missing, not executable, or
    /// built for another platform.
    Spawn { path: PathBuf, source: std::io::Error },
    /// No installed compiler matches the requested version.
    NotFound { version: Version },
    /// The binary ran but did not report a Solidity version, so it is not a
    /// solc binary.
    Unrecognized { path: PathBuf, output: String },
    /// A freshly installed compiler reports a different version than the one
    /// requested.
    VersionMismatch {
        path: PathBuf,
        expected: Version,
        reported: String,
    },
    /// Downloading the requested version failed.
    Install { version: Version, error: String },
    /// Fetching the list of installable releases failed.
    Releases { error: String },
    /// The compiler wrote something other than Standard JSON to stdout.
    InvalidOutput { source: serde_json::Error },
    /// `--no-import-callback` forbids disk reads while `--allow-paths` grants
    /// them, so solc rejects the pair.
    NoImportCallbackWithAllowPaths,
    /// The caller cancelled the compile before it finished.
    Cancelled,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "I/O error: {error}"),
            Self::Spawn { path, source } => write!(f, "failed to run `{}`: {source}", path.display()),
            Self::NotFound { version } => write!(f, "no Solidity {version} compiler is installed"),
            Self::Unrecognized { path, output } => {
                write!(f, "`{}` did not report a Solidity version: {}", path.display(), output.trim())
            }
            Self::VersionMismatch { path, expected, reported } => {
                write!(f, "`{}` reports Solidity {reported}, expected {expected}", path.display())
            }
            Self::Install { version, error } => {
                write!(f, "installing Solidity {version} failed: {error}")
            }
            Self::Releases { error } => write!(f, "listing Solidity releases failed: {error}"),
            Self::InvalidOutput { source } => write!(f, "solc returned invalid JSON: {source}"),
            Self::NoImportCallbackWithAllowPaths => {
                write!(f, "`--no-import-callback` cannot be combined with `--allow-paths`")
            }
            Self::Cancelled => write!(f, "compilation was cancelled"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Spawn { source, .. } => Some(source),
            Self::InvalidOutput { source } => Some(source),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// A shared flag that stops a running compile.
#[derive(Clone, Debug, Default)]
pub struct CancelToken {
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl CancelToken {
    pub fn cancel(&self) {
        self.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::Relaxed)
    }
}
