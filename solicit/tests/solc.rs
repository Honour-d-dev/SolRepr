//! Real-compiler tests: the contract between `solicit` and actual `solc`.
//!
//! The fake-compiler tests pin what we send and how we react; these pin what
//! solc does with it — exit status, error shapes, ranges, imports, base path,
//! and stopping a running process. Pinned to one 0.8.x release, installed once
//! into the svm store on first use. Run with `--features solc-tests`.

#![cfg(feature = "solc-tests")]

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use semver::Version;
use solicit::schema::{Error as SolcError, ErrorType, Severity, Source, StandardJSONInput, StandardJSONOutput};
use solicit::{Error, Solc, Store, Stores, installed};

/// The pinned release: the highest 0.8.x, so the fixtures and pragmas we
/// already know apply. Absent from a fresh machine, so the first run proves
/// installation.
const PINNED: &str = "0.8.39";

fn pinned() -> Version {
    Version::parse(PINNED).expect("the pinned version parses")
}

/// Discovery over the real svm store only: no `PATH` or other stores can
/// satisfy the test, so a missing compiler is installed into svm.
fn stores() -> Stores {
    let mut stores = Stores::from_env();
    stores.path = None;
    let isolated = std::env::temp_dir().join(format!("solicit_real_solc_{}", std::process::id()));
    stores.home = isolated.clone();
    stores.caches = isolated;
    stores
}

/// The pinned compiler, installed on first use and shared by every test.
fn solc() -> Solc {
    static SOLC: OnceLock<Solc> = OnceLock::new();
    SOLC.get_or_init(|| {
        Solc::new(&stores(), &pinned())
            .unwrap_or_else(|error| panic!("real solc {PINNED} could not be provisioned: {error}"))
    })
    .clone()
}

fn sources(files: &[(&str, &str)]) -> HashMap<PathBuf, Source> {
    let mut input = StandardJSONInput::new();
    for (name, content) in files {
        input = input.add_source(*name, *content);
    }
    input.sources
}

fn error_diagnostic(output: &StandardJSONOutput) -> &SolcError {
    output
        .errors
        .as_ref()
        .expect("solc reported errors")
        .iter()
        .find(|error| error.severity == Severity::Error)
        .expect("an error diagnostic")
}

#[test]
fn the_provisioned_binary_reports_the_pinned_version() {
    let solc = solc();
    assert_eq!(solc.version(), &pinned());
    let probed = Solc::at_path(solc.path()).expect("--version on the real binary");
    assert_eq!(probed.version(), &pinned());
}

#[test]
fn available_lists_the_pinned_release_newest_first() {
    let versions = solicit::available().expect("release list");
    assert!(versions.contains(&pinned()), "{} is not in the release list", PINNED);
    assert!(
        versions.windows(2).all(|pair| pair[0] >= pair[1]),
        "the release list is not newest first"
    );
}

#[test]
fn discovery_finds_the_provisioned_compiler_in_the_svm_store() {
    let _ = solc();
    let stores = stores();
    let found = installed(&stores);
    let entry = found
        .iter()
        .find(|entry| entry.version == pinned())
        .expect("the provisioned compiler is discovered");
    assert_eq!(entry.store, Store::Svm);
    assert!(entry.path.is_file(), "{}", entry.path.display());
    assert!(Solc::new(&stores, &pinned()).is_ok());
}

#[test]
fn compiles_a_clean_source() {
    let source = "// SPDX-License-Identifier: MIT\npragma solidity ^0.8.20;\ncontract C {\n    uint256 public x = 1;\n}\n";

    let output = solc().compile(sources(&[("src/Test.sol", source)])).expect("compile");

    assert!(output.status.success(), "solc failed: {}", output.stderr);
    assert!(!output.has_errors(), "{:?}", output.output.errors);
    assert!(
        output.output.sources.contains_key(&PathBuf::from("src/Test.sol")),
        "{:?}",
        output.output.sources.keys().collect::<Vec<_>>()
    );
}

#[test]
fn reports_a_real_type_error_at_its_byte_range() {
    let source = "// SPDX-License-Identifier: MIT\npragma solidity ^0.8.20;\ncontract C {\n    uint256 x = nope;\n}\n";

    let output = solc().compile(sources(&[("src/Test.sol", source)])).expect("compile");

    assert!(output.status.success(), "solc exits 0 even when it reports errors");
    let error = error_diagnostic(&output.output);
    assert_eq!(error.r#type, ErrorType::DeclarationError);
    assert!(error.message.contains("Undeclared identifier"), "{}", error.message);
    let location = error.source_location.as_ref().expect("a location");
    assert_eq!(location.file, PathBuf::from("src/Test.sol"));
    let start = usize::try_from(location.start).expect("non-negative start");
    let end = usize::try_from(location.end).expect("non-negative end");
    assert_eq!(&source[start..end], "nope");
}

#[test]
fn resolves_a_remapped_import_from_the_inline_closure() {
    let temp = tempfile::tempdir().unwrap();
    let mut solc = solc();
    solc.config_mut().root = Some(temp.path().to_path_buf());
    solc.config_mut().no_import_callback = true;
    solc.config_mut().settings.remappings = Some(vec!["src:@x/=lib/".to_string()]);

    let test = "// SPDX-License-Identifier: MIT\npragma solidity ^0.8.20;\nimport \"@x/B.sol\";\ncontract C is B {}\n";
    let b = "// SPDX-License-Identifier: MIT\npragma solidity ^0.8.20;\ncontract B {}\n";
    let output = solc
        .compile(sources(&[("src/Test.sol", test), ("lib/B.sol", b)]))
        .expect("compile");

    assert!(output.status.success(), "solc failed: {}", output.stderr);
    assert!(!output.has_errors(), "{:?}", output.output.errors);
    let names = output.output.sources.keys().cloned().collect::<Vec<_>>();
    assert!(names.contains(&PathBuf::from("src/Test.sol")), "{names:?}");
    assert!(names.contains(&PathBuf::from("lib/B.sol")), "{names:?}");
}

#[test]
fn resolves_a_disk_import_from_the_configured_root() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    fs::create_dir_all(project.join("src")).unwrap();
    fs::create_dir_all(project.join("lib")).unwrap();
    let test = "// SPDX-License-Identifier: MIT\npragma solidity ^0.8.20;\nimport \"@x/B.sol\";\ncontract C is B {}\n";
    let b = "// SPDX-License-Identifier: MIT\npragma solidity ^0.8.20;\ncontract B {}\n";
    fs::write(project.join("src/Test.sol"), test).unwrap();
    fs::write(project.join("lib/B.sol"), b).unwrap();

    let mut solc = solc();
    solc.config_mut().root = Some(project.clone());
    solc.config_mut().allow_paths = vec![project.clone()];
    solc.config_mut().settings.remappings = Some(vec!["src:@x/=lib/".to_string()]);
    let output = solc.compile(sources(&[("src/Test.sol", test)])).expect("compile");
    assert!(output.status.success(), "solc failed: {}", output.stderr);
    assert!(!output.has_errors(), "{:?}", output.output.errors);

    // The same invocation from another directory cannot find the relative
    // import, so `root` really is solc's base path.
    let empty = temp.path().join("empty");
    fs::create_dir_all(&empty).unwrap();
    let mut elsewhere = solc;
    elsewhere.config_mut().root = Some(empty);
    let output = elsewhere.compile(sources(&[("src/Test.sol", test)])).expect("compile");
    let error = error_diagnostic(&output.output);
    assert_eq!(error.r#type, ErrorType::ParserError);
    assert!(error.message.contains("not found"), "{}", error.message);
}

#[test]
fn no_import_callback_does_not_read_a_missing_source_from_disk() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir_all(temp.path().join("lib")).unwrap();
    let b = "// SPDX-License-Identifier: MIT\npragma solidity ^0.8.20;\ncontract B {}\n";
    fs::write(temp.path().join("lib/B.sol"), b).unwrap();
    let test = "// SPDX-License-Identifier: MIT\npragma solidity ^0.8.20;\nimport \"@x/B.sol\";\ncontract C is B {}\n";

    let mut solc = solc();
    solc.config_mut().root = Some(temp.path().to_path_buf());
    solc.config_mut().no_import_callback = true;
    solc.config_mut().settings.remappings = Some(vec!["src:@x/=lib/".to_string()]);
    let output = solc.compile(sources(&[("src/Test.sol", test)])).expect("compile");

    assert!(output.status.success(), "solc reports the missing source as JSON");
    let error = error_diagnostic(&output.output);
    assert_eq!(error.r#type, ErrorType::ParserError);
    assert!(error.message.contains("not found"), "{}", error.message);
    let location = error.source_location.as_ref().expect("a location");
    assert_eq!(location.file, PathBuf::from("src/Test.sol"));
    let start = usize::try_from(location.start).expect("non-negative start");
    let end = usize::try_from(location.end).expect("non-negative end");
    let range = &test[start..end];
    assert!(range.starts_with("import") && range.contains("@x/B.sol"), "{range:?}");
}

#[test]
fn rejects_a_pragma_the_pinned_compiler_does_not_satisfy() {
    let source = "// SPDX-License-Identifier: MIT\npragma solidity ^0.7.0;\ncontract C {}\n";

    let output = solc().compile(sources(&[("src/Test.sol", source)])).expect("compile");

    assert!(output.status.success(), "a pragma mismatch is JSON, not an exit code");
    let error = error_diagnostic(&output.output);
    assert_eq!(error.r#type, ErrorType::ParserError);
    assert_eq!(error.error_code.as_deref(), Some("5333"));
}

#[test]
fn cancels_a_real_compile_in_flight() {
    let mut source = String::from("// SPDX-License-Identifier: MIT\npragma solidity ^0.8.20;\ncontract Big {\n");
    for index in 0..4000 {
        source.push_str(&format!(
            "    function f{index}(uint256 x) public pure returns (uint256) {{ return x + {index}; }}\n"
        ));
    }
    source.push_str("}\n");

    let handle = solc().start(sources(&[("src/Big.sol", &source)])).expect("start");
    std::thread::sleep(Duration::from_millis(100));
    let started = Instant::now();
    handle.cancel();
    let result = handle.wait();

    assert!(matches!(result, Err(Error::Cancelled)), "expected cancellation");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "cancellation waited for the compile: {:?}",
        started.elapsed()
    );
}
