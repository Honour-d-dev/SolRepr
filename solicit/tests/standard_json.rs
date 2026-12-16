//! Deserialization pinned to real output: both fixtures are the unedited stdout of
//! `solc 0.8.33 --standard-json` on a two-file project, one clean and one failing.

use std::path::PathBuf;

use solicit::schema::{ErrorComponent, ErrorType, Severity, StandardJSONOutput};

const FAILING: &str = include_str!("fixtures/failing.json");
const CLEAN: &str = include_str!("fixtures/clean.json");

#[test]
fn a_failing_compile_reports_every_error() {
    let output: StandardJSONOutput = serde_json::from_str(FAILING).unwrap();
    let errors = output.errors.as_ref().unwrap();
    assert_eq!(errors.len(), 3);
    assert!(errors.iter().any(|error| error.error_code.as_deref() == Some("6359")));
    // Compilation stopped before any file-level or contract output was produced.
    assert!(output.sources.is_empty());
    assert!(output.contracts.is_empty());
}

#[test]
fn a_locationless_diagnostic_uses_negative_offsets() {
    let output: StandardJSONOutput = serde_json::from_str(FAILING).unwrap();
    let spdx = output
        .errors
        .as_ref()
        .unwrap()
        .iter()
        .find(|error| error.error_code.as_deref() == Some("1878"))
        .expect("the SPDX warning");
    assert_eq!(spdx.severity, Severity::Warning);
    assert_eq!(spdx.r#type, ErrorType::Warning);
    assert_eq!(spdx.component, ErrorComponent::General);
    let location = spdx.source_location.as_ref().unwrap();
    assert_eq!(location.file, PathBuf::from("src/C.sol"));
    assert_eq!((location.start, location.end), (-1, -1));
}

#[test]
fn a_type_error_carries_its_range() {
    let output: StandardJSONOutput = serde_json::from_str(FAILING).unwrap();
    let error = output
        .errors
        .as_ref()
        .unwrap()
        .iter()
        .find(|error| error.error_code.as_deref() == Some("6359"))
        .expect("the type error");
    assert_eq!(error.severity, Severity::Error);
    assert_eq!(error.r#type, ErrorType::TypeError);
    let location = error.source_location.as_ref().unwrap();
    assert_eq!(location.file, PathBuf::from("src/C.sol"));
    assert!(location.start >= 0 && location.end >= 0);
}

#[test]
fn a_clean_compile_populates_the_source_and_contract_maps() {
    let output: StandardJSONOutput = serde_json::from_str(CLEAN).unwrap();
    assert!(output.errors.is_none());
    let mut names: Vec<_> = output.sources.keys().map(|path| path.to_string_lossy().into_owned()).collect();
    names.sort();
    assert_eq!(names, ["src/C.sol", "src/D.sol"]);
    assert!(output.sources.get(&PathBuf::from("src/C.sol")).unwrap().ast.is_some());
    assert!(!output.contracts.is_empty());
}
