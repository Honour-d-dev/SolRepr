use lsp_server::{Request, RequestId};
use lsp_types::request::{FoldingRangeRequest, Request as LspRequest};
use lsp_types::{FoldingRange, FoldingRangeKind, FoldingRangeParams, PartialResultParams, TextDocumentIdentifier, WorkDoneProgressParams};

use crate::capabilities::folding::folding_ranges;
use crate::hir::tests::helper::make_test_db;
use crate::paths::NormalizedPath;
use crate::salsa::{Db, File};

/// Line numbers below are load-bearing: each fold is asserted as a pair.
const SOURCE: &str = r#"import {
    A,
    B
} from "./deps.sol";

/* folded
   comment */
contract C {
    function f(uint x) public {
        if (x > 0) {
            g();
        }
    }

    function one() public { g(); }
}
"#;

fn folding_request(db: &Db, file: File) -> Request {
    Request {
        id: RequestId::from(9),
        method: FoldingRangeRequest::METHOD.to_string(),
        params: serde_json::to_value(FoldingRangeParams {
            text_document: TextDocumentIdentifier {
                uri: file.path(db).to_url(),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        })
        .expect("folding range params"),
    }
}

fn folds(db: &Db, file: File) -> Vec<(u32, u32, Option<FoldingRangeKind>)> {
    let response = folding_ranges(db, folding_request(db, file)).expect("folding range response");
    let mut ranges: Vec<FoldingRange> = serde_json::from_value(response.result.expect("a result")).expect("folding ranges");

    ranges.sort_by_key(|range| (range.start_line, range.end_line));
    ranges
        .into_iter()
        .map(|range| (range.start_line, range.end_line, range.kind))
        .collect()
}

#[test]
fn a_fold_covers_each_construct_once() {
    let (db, file) = make_test_db(SOURCE);

    assert_eq!(
        folds(&db, file),
        [
            (0, 3, Some(FoldingRangeKind::Imports)),
            (5, 6, Some(FoldingRangeKind::Comment)),
            // The declaration, not its body braces: a callable's own block would
            // put a second chevron on the line below the signature.
            (7, 15, None),
            (8, 12, None),
            (9, 11, None),
        ]
    );
}

#[test]
fn a_single_line_construct_does_not_fold() {
    let (db, file) = make_test_db("contract C { function f() public { g(); } }\n");

    assert_eq!(folds(&db, file), []);
}

#[test]
fn an_unloaded_document_answers_null() {
    let (db, _) = make_test_db("contract C {}\n");
    let path = NormalizedPath::new("/nonexistent/folding_ranges_absent.sol");

    let request = Request {
        id: RequestId::from(9),
        method: FoldingRangeRequest::METHOD.to_string(),
        params: serde_json::to_value(FoldingRangeParams {
            text_document: TextDocumentIdentifier { uri: path.to_url() },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        })
        .expect("folding range params"),
    };
    let response = folding_ranges(&db, request).expect("folding range response");

    assert_eq!(response.result.expect("a result"), serde_json::Value::Null);
}
