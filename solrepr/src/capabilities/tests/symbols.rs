use lsp_server::{Request, RequestId};
use lsp_types::request::{DocumentSymbolRequest, Request as LspRequest};
use lsp_types::{DocumentSymbol, DocumentSymbolParams, PartialResultParams, SymbolKind, TextDocumentIdentifier, WorkDoneProgressParams};

use crate::capabilities::symbols::document_symbols;
use crate::hir::tests::helper::make_test_db;
use crate::salsa::{Db, File};

const SOURCE: &str = r#"uint constant FILE_LIMIT = 1;

contract C {
    uint public counter;
    uint constant LIMIT = 2;

    struct Pair {
        uint a;
        address b;
    }

    enum Mode {
        Off,
        On
    }

    event Moved(uint indexed to);
    error Denied(address who);

    modifier onlyOwner() {
        _;
    }

    constructor() {
        counter = 0;
    }

    function set(uint next) public {
        counter = next;
    }
}
"#;

fn outline_request(db: &Db, file: File) -> Request {
    Request {
        id: RequestId::from(7),
        method: DocumentSymbolRequest::METHOD.to_string(),
        params: serde_json::to_value(DocumentSymbolParams {
            text_document: TextDocumentIdentifier {
                uri: file.path(db).to_url(),
            },
            work_done_progress_params: WorkDoneProgressParams::default(),
            partial_result_params: PartialResultParams::default(),
        })
        .expect("document symbol params"),
    }
}

fn outline(db: &Db, file: File) -> Vec<DocumentSymbol> {
    let response = document_symbols(db, outline_request(db, file)).expect("document symbols response");
    serde_json::from_value(response.result.expect("a result")).expect("document symbols")
}

fn names(symbols: &[DocumentSymbol]) -> Vec<(&str, SymbolKind)> {
    symbols.iter().map(|symbol| (symbol.name.as_str(), symbol.kind)).collect()
}

fn children_of<'a>(symbols: &'a [DocumentSymbol], name: &str) -> &'a [DocumentSymbol] {
    let symbol = symbols
        .iter()
        .find(|symbol| symbol.name == name)
        .unwrap_or_else(|| panic!("no symbol named {name} in {:?}", names(symbols)));
    symbol.children.as_deref().expect("a container symbol")
}

/// Every symbol a container holds, containers included — the shape the outline
/// renders as nesting.
fn flatten<'a>(symbols: &'a [DocumentSymbol], out: &mut Vec<&'a DocumentSymbol>) {
    for symbol in symbols {
        out.push(symbol);
        if let Some(children) = &symbol.children {
            flatten(children, out);
        }
    }
}

#[test]
fn the_outline_nests_members_under_their_container() {
    let (db, file) = make_test_db(SOURCE);
    let symbols = outline(&db, file);

    assert_eq!(names(&symbols), [(("FILE_LIMIT"), SymbolKind::CONSTANT), ("C", SymbolKind::CLASS)]);

    // Source order, which is the order the item tree keeps.
    assert_eq!(
        names(children_of(&symbols, "C")),
        [
            ("counter", SymbolKind::VARIABLE),
            ("LIMIT", SymbolKind::CONSTANT),
            ("Pair", SymbolKind::STRUCT),
            ("Mode", SymbolKind::ENUM),
            ("Moved", SymbolKind::EVENT),
            ("Denied", SymbolKind::EVENT),
            ("onlyOwner", SymbolKind::FUNCTION),
            ("constructor", SymbolKind::CONSTRUCTOR),
            ("set", SymbolKind::FUNCTION),
        ]
    );

    // Struct fields and enum variants are arenas on their own data, not items.
    assert_eq!(
        names(children_of(children_of(&symbols, "C"), "Pair")),
        [("a", SymbolKind::FIELD), ("b", SymbolKind::FIELD)]
    );
    assert_eq!(
        names(children_of(children_of(&symbols, "C"), "Mode")),
        [("Off", SymbolKind::ENUM_MEMBER), ("On", SymbolKind::ENUM_MEMBER)]
    );
}

/// The client reveals `selectionRange` and keeps the cursor in `range`, so the
/// name has to sit inside the declaration.
#[test]
fn every_selection_range_sits_inside_its_symbol_range() {
    let (db, file) = make_test_db(SOURCE);
    let symbols = outline(&db, file);

    let mut all = Vec::new();
    flatten(&symbols, &mut all);
    assert!(!all.is_empty(), "the fixture declares symbols");

    for symbol in all {
        let (range, selection) = (symbol.range, symbol.selection_range);
        let starts_inside = (selection.start.line, selection.start.character) >= (range.start.line, range.start.character);
        let ends_inside = (selection.end.line, selection.end.character) <= (range.end.line, range.end.character);
        assert!(starts_inside && ends_inside, "{} is outside its range: {symbol:?}", symbol.name);
        assert!(selection.start <= selection.end, "{} has an inverted name range", symbol.name);
    }
}

#[test]
fn a_file_without_declarations_answers_an_empty_outline() {
    let (db, file) = make_test_db("pragma solidity ^0.8.0;\n");
    let response = document_symbols(&db, outline_request(&db, file)).expect("document symbols response");

    assert_eq!(response.result.expect("a result"), serde_json::json!([]));
}

/// The kinds a file-level declaration and the remaining containers map to, and
/// the two items an outline leaves out: an import binds no name, a `using`
/// declares none.
#[test]
fn file_level_declarations_and_the_remaining_containers_keep_their_kinds() {
    const SOURCE: &str = r#"import "./Dep.sol";

type Price is uint128;

function free() pure returns (uint) {
    return 1;
}

interface I {
    function ping() external;
}

library L {
    using L for uint;

    function twice(uint x) internal pure returns (uint) {
        return x * 2;
    }
}
"#;
    let (db, file) = make_test_db(SOURCE);
    let symbols = outline(&db, file);

    assert_eq!(
        names(&symbols),
        [
            ("Price", SymbolKind::STRUCT),
            ("free", SymbolKind::FUNCTION),
            ("I", SymbolKind::INTERFACE),
            ("L", SymbolKind::MODULE),
        ]
    );
    assert_eq!(names(children_of(&symbols, "I")), [("ping", SymbolKind::FUNCTION)]);
    assert_eq!(names(children_of(&symbols, "L")), [("twice", SymbolKind::FUNCTION)]);
}
