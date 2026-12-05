use crate::ast::kinds::NodeKind;
use crate::capabilities::cursor::Cursor;
use crate::hir::tests::helper::*;
use crate::ir::def_map::DefId;
use crate::salsa::RootDb;

const FIXTURE: &str = r#"
import "./Foo.sol";
contract C {
    function h(address who) external returns (uint) {
        // who is a comment
        string memory s = "who";
        uint n = 42;
        (bool ok, bytes memory data) = who.
        return ns.D(who);
    }
}
"#;

fn at(text: &str, marker: &str, delta: usize) -> u32 {
    (text.find(marker).expect("marker") + delta) as u32
}

fn word_of(cursor: &Cursor) -> Option<&str> {
    let word = cursor.word?;
    Some(&cursor.source()[word.range.start as usize..word.range.end as usize])
}

fn kind_of(cursor: &Cursor) -> Option<NodeKind> {
    cursor.word.map(|word| word.kind)
}

fn receiver_of(cursor: &Cursor) -> Option<String> {
    let range = cursor.receiver()?;
    Some(cursor.source()[range.start as usize..range.end as usize].to_string())
}

/// Recovery gives `who.` a node spanning two lines, and the cursor on `who` must still name it.
#[test]
fn a_word_recovery_swallowed_still_names_the_word() {
    let (db, file) = make_test_db(FIXTURE);
    let text = db.text(file).to_string();
    let cursor = Cursor::at(&db, file, at(&text, "who.", 3)).expect("cursor");

    assert_eq!(word_of(&cursor), Some("who"));
    assert_eq!(kind_of(&cursor), Some(NodeKind::IDENTIFIER));
}

/// A word inside a token is not code: the cursor addresses the literal itself.
#[test]
fn words_inside_literals_and_comments_address_the_literal() {
    let (db, file) = make_test_db(FIXTURE);
    let text = db.text(file).to_string();

    let string = Cursor::at(&db, file, at(&text, "\"who\"", 2)).expect("cursor");
    assert_eq!(word_of(&string), Some("\"who\""));
    assert_ne!(kind_of(&string), Some(NodeKind::IDENTIFIER));

    let comment = Cursor::at(&db, file, at(&text, "who is a comment", 4)).expect("cursor");
    assert_eq!(word_of(&comment), Some("// who is a comment"));
    assert_eq!(kind_of(&comment), Some(NodeKind::COMMENT));

    let path = Cursor::at(&db, file, at(&text, "./Foo.sol", 2)).expect("cursor");
    assert_eq!(word_of(&path), Some("\"./Foo.sol\""));
    assert_ne!(kind_of(&path), Some(NodeKind::IDENTIFIER));
}

#[test]
fn a_number_addresses_itself() {
    let (db, file) = make_test_db(FIXTURE);
    let text = db.text(file).to_string();
    let cursor = Cursor::at(&db, file, at(&text, "42", 1)).expect("cursor");

    assert_eq!(word_of(&cursor), Some("42"));
    assert_eq!(kind_of(&cursor), Some(NodeKind::NUMBER_LITERAL));
}

/// A structure under the cursor names nothing, so there is no word.
#[test]
fn a_structure_under_the_cursor_addresses_nothing() {
    let (db, file) = make_test_db(FIXTURE);
    let text = db.text(file).to_string();
    let cursor = Cursor::at(&db, file, at(&text, "who.", 4)).expect("cursor");

    assert_eq!(word_of(&cursor), None);
}

/// Every literal addresses itself: a name inside `hex"…"` is not a name to rename.
#[test]
fn every_literal_addresses_itself() {
    let src = "contract C {\n    bytes b = hex\"1234\";\n    string s = unicode\"abc\";\n}\n";
    let (db, file) = make_test_db(src);
    let text = db.text(file).to_string();

    let hex = Cursor::at(&db, file, at(&text, "1234", 1)).expect("cursor");
    assert_eq!(word_of(&hex), Some("hex\"1234\""));
    assert_ne!(kind_of(&hex), Some(NodeKind::IDENTIFIER));

    let unicode = Cursor::at(&db, file, at(&text, "abc", 1)).expect("cursor");
    assert_eq!(word_of(&unicode), Some("unicode\"abc\""));
    assert_ne!(kind_of(&unicode), Some(NodeKind::IDENTIFIER));
}

/// A literal is a receiver like any other; its type decides whether it has members.
#[test]
fn a_literal_before_the_dot_is_the_receiver() {
    let cases = [
        (
            "contract C { function f() external { address a = 0x5B38Da6a701c568545dCfcB03FcB875f56beddC4.; } }",
            "beddC4.",
            "0x5B38Da6a701c568545dCfcB03FcB875f56beddC4",
        ),
        ("contract C { function f() external { uint x = 5.; } }", "= 5.", "5"),
        (
            "contract C { function f() external { string memory s = \"ab\".; } }",
            "\"ab\".",
            "\"ab\"",
        ),
    ];
    for (src, marker, expected) in cases {
        let (db, file) = make_test_db(src);
        let text = db.text(file).to_string();
        let cursor = Cursor::at(&db, file, at(&text, marker, marker.len())).expect("cursor");
        assert_eq!(receiver_of(&cursor).as_deref(), Some(expected), "{src}");
    }
}

/// The receiver is the whole expression, not its last segment: `a.b` and a call end at the dot.
#[test]
fn the_receiver_is_the_whole_expression_before_the_dot() {
    let cases = [
        ("contract C { function f() external { a.b.; } }", "a.b.", "a.b"),
        ("contract C { function f() external { g().; } }", "g().", "g()"),
    ];
    for (src, marker, expected) in cases {
        let (db, file) = make_test_db(src);
        let text = db.text(file).to_string();
        let cursor = Cursor::at(&db, file, at(&text, marker, marker.len())).expect("cursor");
        assert_eq!(receiver_of(&cursor).as_deref(), Some(expected), "{src}");
    }
}

/// An error node is not a token whatever its span: garbage lines parse as one ERROR leaf.
#[test]
fn an_error_leaf_addresses_nothing() {
    let src = "contract C {\n    @@@\n    @@@\n}\n";
    let (db, file) = make_test_db(src);
    let text = db.text(file).to_string();
    let cursor = Cursor::at(&db, file, at(&text, "@@@", 1)).expect("cursor");

    assert_eq!(word_of(&cursor), None);
}

#[test]
fn a_name_in_valid_code_is_its_own_word() {
    let (db, file) = make_test_db(FIXTURE);
    let text = db.text(file).to_string();
    let cursor = Cursor::at(&db, file, at(&text, "address who", 10)).expect("cursor");

    assert_eq!(word_of(&cursor), Some("who"));
    assert_eq!(kind_of(&cursor), Some(NodeKind::IDENTIFIER));
    assert!(matches!(cursor.container, DefId::Function(_)));
}

/// Comments are collected up to the cursor, from the declaration it sits in.
#[test]
fn comments_are_the_ones_before_the_cursor_in_the_declaration() {
    let (db, file) = make_test_db(FIXTURE);
    let text = db.text(file).to_string();
    let cursor = Cursor::at(&db, file, at(&text, "who is a comment", 4)).expect("cursor");
    let ranges = cursor.comments();

    assert_eq!(ranges.len(), 1);
    assert_eq!(&text[ranges[0].start as usize..ranges[0].end as usize], "// who is a comment");
}

/// The declaration is the bound, not the body: a cursor in a header sees no sibling's comments.
#[test]
fn a_sibling_functions_comments_are_not_collected() {
    let src = r#"
contract C {
    function h() external {
        // sibling comment
    }
    function g(uint x) external {
    }
}
"#;
    let (db, file) = make_test_db(src);
    let text = db.text(file).to_string();
    let cursor = Cursor::at(&db, file, at(&text, "uint x", 3)).expect("cursor");

    assert!(cursor.comments().is_empty());
}
