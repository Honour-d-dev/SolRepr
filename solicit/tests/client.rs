//! Tests that cross the public interface: a real child process for compiling,
//! fixture directories for discovery. No network, no real `$HOME`.

use std::fs;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::collections::HashMap;
#[cfg(unix)]
use std::ffi::OsString;

#[cfg(unix)]
use semver::Version;
#[cfg(unix)]
use solicit::schema::{ErrorComponent, ErrorType, Language, Severity, Source, StandardJSONInput};
#[cfg(unix)]
use solicit::{Error, Solc};
use solicit::{Store, Stores, installed};

/// Stores rooted in a fixture tree, with no `PATH` lookup unless a test adds one.
fn stores(home: &Path) -> Stores {
    Stores {
        home: home.to_path_buf(),
        svm: home.join(".svm"),
        caches: home.join(".cache"),
        path: None,
    }
}

#[cfg(unix)]
fn fake_solc_script(version: &str, response: &str) -> String {
    format!(
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then\n\
           echo 'Version: {version}+commit.01234567.Linux.g++'\n\
           exit 0\n\
         fi\n\
         printf '%s\\n' \"$@\" > \"$0.args\"\n\
         pwd > \"$0.cwd\"\n\
         cat > \"$0.stdin\"\n\
         cat <<'SOLC_JSON'\n\
         {response}\n\
         SOLC_JSON\n"
    )
}

#[cfg(unix)]
fn write_executable(path: &Path, contents: &str) {
    use std::os::unix::fs::PermissionsExt;

    fs::write(path, contents).unwrap();
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).unwrap();
}

/// A fake `solc` named `solc` in `directory`.
#[cfg(unix)]
fn fake_solc(directory: &Path, version: &str, response: &str) -> PathBuf {
    let path = directory.join("solc");
    write_executable(&path, &fake_solc_script(version, response));
    path
}

/// A full input document for `content`, so tests can split it into the parts
/// `compile` takes (sources) and the parts the configuration owns (settings).
#[cfg(unix)]
fn input(content: &str) -> StandardJSONInput {
    StandardJSONInput::new()
        .add_source("Test.sol", content)
        .output_selection(Vec::new(), Vec::new())
}

#[cfg(unix)]
fn no_sources() -> HashMap<PathBuf, Source> {
    HashMap::new()
}

/// `path` as a verified compiler, with the error visible when it fails.
#[cfg(unix)]
fn verified(path: &Path) -> Solc {
    Solc::at_path(path).unwrap_or_else(|error| panic!("Solc::at_path failed: {error:?}"))
}

#[cfg(unix)]
#[test]
fn a_binary_reports_the_version_it_was_built_to_report() {
    let temp = tempfile::tempdir().unwrap();
    let path = fake_solc(temp.path(), "0.8.28", "{}");

    let solc = verified(&path);
    assert_eq!(solc.version(), &Version::new(0, 8, 28));
}

#[cfg(unix)]
#[test]
fn a_binary_that_reports_no_version_is_not_solc() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("not-solc");
    write_executable(&path, "#!/bin/sh\necho hello\n");

    assert!(matches!(Solc::at_path(&path), Err(Error::Unrecognized { .. })));
}

#[cfg(unix)]
#[test]
fn compile_decodes_diagnostics() {
    let temp = tempfile::tempdir().unwrap();
    let path = fake_solc(
        temp.path(),
        "0.8.28",
        r#"{"errors":[{"component":"general","severity":"error","message":"Undeclared identifier.","formattedMessage":"Test.sol:4:20: Error: Undeclared identifier.","errorCode":"7576","type":"DeclarationError","sourceLocation":{"file":"Test.sol","start":10,"end":17}}]}"#,
    );
    let solc = verified(&path);

    let output = solc.compile(input("contract Test {}").sources).unwrap();

    assert!(output.has_errors());
    let diagnostic = &output.output.errors.as_ref().unwrap()[0];
    assert_eq!(diagnostic.severity, Severity::Error);
    assert_eq!(diagnostic.message, "Undeclared identifier.");
    assert_eq!(diagnostic.error_code.as_deref(), Some("7576"));
    assert_eq!(diagnostic.r#type, ErrorType::DeclarationError);
    assert_eq!(diagnostic.component, ErrorComponent::General);
    let location = diagnostic.source_location.as_ref().unwrap();
    assert_eq!(location.file, PathBuf::from("Test.sol"));
    assert_eq!((location.start, location.end), (10, 17));
}

#[cfg(unix)]
#[test]
fn compile_accepts_output_without_errors() {
    let temp = tempfile::tempdir().unwrap();
    let solc = verified(&fake_solc(temp.path(), "0.8.28", "{}"));

    let output = solc.compile(input("contract Test {}").sources).unwrap();

    assert!(!output.has_errors());
    assert!(output.output.errors.is_none());
    assert!(output.output.sources.is_empty());
    assert!(output.output.contracts.is_empty());
}

#[cfg(unix)]
#[test]
fn compile_rejects_output_that_is_not_json() {
    let temp = tempfile::tempdir().unwrap();
    let solc = verified(&fake_solc(temp.path(), "0.8.28", "not json"));

    let error = solc.compile(no_sources()).unwrap_err();

    assert!(matches!(error, Error::InvalidOutput { .. }), "{error}");
}

#[cfg(unix)]
#[test]
fn compile_can_be_cancelled() {
    use std::time::{Duration, Instant};

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("solc");
    write_executable(
        &path,
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then\n\
           echo 'Version: 0.8.28+commit.01234567.Linux.g++'\n\
           exit 0\n\
         fi\n\
         cat > /dev/null\n\
         exec sleep 30\n",
    );
    let solc = verified(&path);
    let handle = solc.start_compile(input("contract Test {}").sources).unwrap();
    let token = handle.cancel_token();

    let started = Instant::now();
    token.cancel();
    let error = handle.wait().unwrap_err();

    assert!(matches!(error, Error::Cancelled), "{error}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "cancellation should stop the child promptly: {:?}",
        started.elapsed()
    );
}

#[cfg(unix)]
#[test]
fn compile_passes_no_import_callback() {
    let temp = tempfile::tempdir().unwrap();
    let path = fake_solc(temp.path(), "0.8.28", "{}");
    let mut solc = verified(&path);
    solc.config_mut().no_import_callback = true;
    solc.compile(no_sources()).unwrap();

    let args = fs::read_to_string(path.with_extension("args")).unwrap();
    assert!(args.lines().any(|arg| arg == "--no-import-callback"), "{args}");
}

#[cfg(unix)]
#[test]
fn compile_passes_include_and_allow_paths() {
    let temp = tempfile::tempdir().unwrap();
    let path = fake_solc(temp.path(), "0.8.28", "{}");
    let mut solc = verified(&path);
    let include_path = temp.path().join("include");
    let first_allow_path = temp.path().join("first");
    let second_allow_path = temp.path().join("second");
    solc.config_mut().include_paths = vec![include_path.clone()];
    solc.config_mut().allow_paths = vec![first_allow_path.clone(), second_allow_path.clone()];
    solc.compile(no_sources()).unwrap();

    let args = fs::read_to_string(path.with_extension("args")).unwrap();
    assert!(args.lines().any(|arg| arg == include_path.to_string_lossy()), "{args}");
    let allow_paths = format!("{},{}", first_allow_path.to_string_lossy(), second_allow_path.to_string_lossy());
    assert!(args.lines().any(|arg| arg == allow_paths), "{args}");
}

#[cfg(unix)]
#[test]
fn compile_rejects_no_import_callback_with_allow_paths() {
    let temp = tempfile::tempdir().unwrap();
    let path = fake_solc(temp.path(), "0.8.28", "{}");
    let mut solc = verified(&path);
    solc.config_mut().no_import_callback = true;
    solc.config_mut().allow_paths = vec![temp.path().to_path_buf()];

    let error = solc.compile(no_sources()).unwrap_err();

    assert!(matches!(error, Error::NoImportCallbackWithAllowPaths), "{error}");
    assert!(!path.with_extension("args").exists());
}

#[cfg(unix)]
#[test]
fn compile_serializes_sources_and_configuration() {
    let temp = tempfile::tempdir().unwrap();
    let path = fake_solc(temp.path(), "0.8.28", "{}");
    let mut solc = verified(&path);

    let input = input("contract C { string x = \"a\\b\"; }");
    solc.config_mut().language = Language::Yul;
    solc.config_mut().settings = input.settings;
    solc.compile(input.sources).unwrap();

    let captured = fs::read_to_string(path.with_extension("stdin")).unwrap();
    let request: serde_json::Value = serde_json::from_str(&captured).unwrap();
    assert_eq!(request["language"], "Yul");
    assert_eq!(request["sources"]["Test.sol"]["content"], "contract C { string x = \"a\\b\"; }");
    assert_eq!(request["settings"]["outputSelection"]["*"]["*"], serde_json::json!([]));
    assert_eq!(request["settings"]["outputSelection"]["*"][""], serde_json::json!([]));
}

#[cfg(unix)]
#[test]
fn the_default_configuration_compiles_production_settings_without_artifacts() {
    let temp = tempfile::tempdir().unwrap();
    let path = fake_solc(temp.path(), "0.8.28", "{}");
    let solc = verified(&path);

    solc.compile(no_sources()).unwrap();

    let captured = fs::read_to_string(path.with_extension("stdin")).unwrap();
    let request: serde_json::Value = serde_json::from_str(&captured).unwrap();
    assert_eq!(request["settings"]["optimizer"], serde_json::json!({"enabled": true, "runs": 200}));
    assert!(request["settings"].get("outputSelection").is_none(), "{request}");
    assert!(request["settings"].get("evmVersion").is_none(), "{request}");
}

#[cfg(unix)]
#[test]
fn compile_runs_in_the_configured_root() {
    let temp = tempfile::tempdir().unwrap();
    let path = fake_solc(temp.path(), "0.8.28", "{}");
    let root = temp.path().join("project");
    fs::create_dir(&root).unwrap();

    let mut solc = verified(&path);
    solc.config_mut().root = Some(root.clone());
    solc.compile(no_sources()).unwrap();

    let cwd = fs::read_to_string(path.with_extension("cwd")).unwrap();
    let cwd = Path::new(cwd.trim()).canonicalize().unwrap();
    assert_eq!(cwd, root.canonicalize().unwrap());
}

#[test]
fn installed_lists_every_store() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let stores = stores(home);
    let suffix = std::env::consts::EXE_SUFFIX;

    let svm = stores.svm.join("0.8.28");
    fs::create_dir_all(&svm).unwrap();
    fs::write(svm.join("solc-0.8.28"), "").unwrap();

    let solc_select = home.join(".solc-select/artifacts/solc-0.8.27");
    fs::create_dir_all(&solc_select).unwrap();
    fs::write(solc_select.join(format!("solc-0.8.27{suffix}")), "").unwrap();

    let platform = hardhat_platform();
    let hardhat = hardhat_cache(&stores).join("compilers-v2").join(platform);
    fs::create_dir_all(&hardhat).unwrap();
    fs::write(hardhat.join(format!("solc-{platform}-v0.8.25+commit.46a2c3d4{suffix}")), "").unwrap();

    let found = installed(&stores);
    let versions: Vec<_> = found.iter().map(|installed| installed.version.to_string()).collect();
    assert_eq!(versions, ["0.8.28", "0.8.27", "0.8.25"]);
    assert_eq!(found[0].store, Store::Svm);
    assert_eq!(found[2].store, Store::Hardhat);
}

#[test]
fn installed_dedupes_by_version_keeping_the_preferred_store() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let stores = stores(home);
    let suffix = std::env::consts::EXE_SUFFIX;

    let svm = stores.svm.join("0.8.28");
    fs::create_dir_all(&svm).unwrap();
    fs::write(svm.join("solc-0.8.28"), "").unwrap();

    let solc_select = home.join(".solc-select/artifacts/solc-0.8.28");
    fs::create_dir_all(&solc_select).unwrap();
    fs::write(solc_select.join(format!("solc-0.8.28{suffix}")), "").unwrap();

    let found = installed(&stores);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].store, Store::Svm);
}

/// Hardhat's platform cache directory name on the current machine.
fn hardhat_platform() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64" | "aarch64") => "windows-amd64",
        ("macos", "x86_64" | "aarch64") => "macosx-amd64",
        ("linux", "aarch64") => "linux-arm64",
        _ => "linux-amd64",
    }
}

/// Where Hardhat keeps its compiler cache under the injected `Stores`.
fn hardhat_cache(stores: &Stores) -> PathBuf {
    #[cfg(windows)]
    {
        stores.caches.join("hardhat-nodejs").join("Cache")
    }
    #[cfg(not(windows))]
    {
        stores.caches.join("hardhat-nodejs")
    }
}

#[test]
fn installed_ignores_hardhat_binaries_for_other_platforms() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let stores = stores(home);
    let suffix = std::env::consts::EXE_SUFFIX;
    let current = hardhat_platform();
    let other = if current == "linux-amd64" { "windows-amd64" } else { "linux-amd64" };

    let cache = hardhat_cache(&stores).join("compilers-v2");
    for (platform, version) in [(current, "0.8.25"), (other, "0.8.28")] {
        let directory = cache.join(platform);
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join(format!("solc-{platform}-v{version}+commit.46a2c3d4{suffix}")), "").unwrap();
    }

    let found = installed(&stores);
    let versions: Vec<_> = found.iter().map(|installed| installed.version.to_string()).collect();
    assert_eq!(versions, ["0.8.25"], "only the current platform is discoverable");
}

#[cfg(unix)]
#[test]
fn new_skips_a_binary_whose_filename_lies() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let stores = stores(home);

    // svm claims 0.8.28, but the binary reports 0.8.29.
    let svm = stores.svm.join("0.8.28");
    fs::create_dir_all(&svm).unwrap();
    write_executable(&svm.join("solc-0.8.28"), &fake_solc_script("0.8.29", "{}"));

    // PATH has an honest 0.8.28.
    let bin = home.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let honest = bin.join("solc");
    write_executable(&honest, &fake_solc_script("0.8.28", "{}"));

    let stores = Stores {
        path: Some(OsString::from(&bin)),
        ..stores
    };

    let found = Solc::new(&stores, &Version::new(0, 8, 28)).unwrap();
    assert_eq!(found.path(), honest);

    // The lying svm entry does not make 0.8.29 findable either; only the
    // read-only build asserts it, since an install-capable build would hit the network.
    #[cfg(not(feature = "install"))]
    assert!(matches!(Solc::new(&stores, &Version::new(0, 8, 29)), Err(Error::NotFound { .. })));
}

#[cfg(unix)]
#[test]
fn new_matches_a_version_that_carries_build_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let stores = stores(home);

    let svm = stores.svm.join("0.8.28");
    fs::create_dir_all(&svm).unwrap();
    write_executable(&svm.join("solc-0.8.28"), &fake_solc_script("0.8.28", "{}"));

    assert!(Solc::new(&stores, &Version::new(0, 8, 28)).is_ok());
}

/// A build that cannot install has nothing to list either.
#[cfg(not(feature = "install"))]
#[test]
fn available_is_empty_without_install() {
    assert!(solicit::available().expect("no install means no list").is_empty());
}

/// A build that cannot install reports the version instead of fetching it.
#[cfg(not(feature = "install"))]
#[test]
fn new_reports_a_missing_version() {
    use semver::Version;
    use solicit::{Error, Solc};

    let temp = tempfile::tempdir().unwrap();
    let error = Solc::new(&stores(temp.path()), &Version::new(0, 8, 28)).unwrap_err();
    assert!(
        matches!(error, Error::NotFound { ref version } if version == &Version::new(0, 8, 28)),
        "{error}"
    );
}

/// Discovery runs before any download, so an installed compiler never reaches
/// the network — this holds in both builds.
#[cfg(unix)]
#[test]
fn new_prefers_an_installed_compiler() {
    let temp = tempfile::tempdir().unwrap();
    let stores = stores(temp.path());
    let svm = stores.svm.join("0.8.28");
    fs::create_dir_all(&svm).unwrap();
    write_executable(&svm.join("solc-0.8.28"), &fake_solc_script("0.8.28", "{}"));

    let solc = Solc::new(&stores, &Version::new(0, 8, 28)).unwrap();
    assert_eq!(solc.version(), &Version::new(0, 8, 28));
}

#[cfg(unix)]
#[test]
fn new_uses_the_injected_search_path() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let bin = home.join("bin");
    fs::create_dir_all(&bin).unwrap();
    write_executable(&bin.join("solc"), &fake_solc_script("0.8.28", "{}"));

    let stores = Stores {
        path: Some(OsString::from(&bin)),
        ..stores(home)
    };

    let found = installed(&stores);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].store, Store::Path);
    assert_eq!(found[0].version, Version::new(0, 8, 28));
}
