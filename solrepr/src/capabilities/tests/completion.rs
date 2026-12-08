use crate::capabilities::completion::*;
use crate::capabilities::cursor::Cursor;
use crate::hir::body_map::BodyOwnerId;
use crate::hir::exprs::Expr;
use crate::hir::resolver::Resolver;
use crate::hir::tests::helper::*;
use crate::ir::def_map::DefId;
use crate::paths::NormalizedPath;
use crate::salsa::{Db, File, HirDb, RootDb};
use crate::workspace::{LoadedFile, Remapping};
use lsp_types::{CompletionItem as LspCompletionItem, CompletionTextEdit, CompletionTriggerKind};
use ropey::Rope;

/// A two-file workspace, for the slots whose receiver only exists across an
/// import (`import * as M`).
fn db_with(files: &[(&str, &str)]) -> Db {
    let root = root();
    Db::new(crate::workspace::WorkspaceWithFiles {
        ignored_roots: Vec::new(),
        packages: vec![crate::workspace::Package {
            root: NormalizedPath::new(root.clone()),
            remappings: Vec::new(),
        }],
        roots: vec![crate::workspace::RootWithFiles {
            path: NormalizedPath::new(root.clone()),
            package_id: crate::workspace::PackageId(NormalizedPath::new(root.clone())),
            is_dependency: false,
            files: files
                .iter()
                .map(|(path, text)| LoadedFile {
                    path: NormalizedPath::new(root.join(path)),
                    text: Some(Rope::from_str(text)),
                })
                .collect(),
        }],
    })
}

fn root() -> camino::Utf8PathBuf {
    camino::Utf8PathBuf::from_path_buf(std::env::temp_dir().join("completion_tests")).expect("temp dir is UTF-8")
}

fn path(relative: &str) -> camino::Utf8PathBuf {
    root().join(relative)
}

fn cursor(db: &Db, file: File, offset: u32) -> Cursor {
    Cursor::at(db, file, offset).expect("cursor")
}

/// Drive the dot-completion path the way `completion()` does, using a
/// literal marker string to locate the cursor.
fn dot_labels(db: &Db, file: File, marker: &str) -> Vec<String> {
    let text = db.text(file);
    let offset = (text.find(marker).expect("marker") + marker.len()) as u32;
    let cursor = cursor(db, file, offset);
    let container = cursor.container;
    let resolver = Resolver::build(db, container);
    let kind = detect_ctx(&cursor, CompletionTriggerKind::INVOKED, None).expect("container");
    let CompletionContextKind::DotAccess { receiver, filter } = kind else {
        panic!("expected dot access at {marker:?}");
    };
    complete_dot(db, &resolver, container, receiver, filter)
        .into_iter()
        .map(|item| item.label)
        .collect()
}

const FIXTURE: &str = r#"
    interface IERC20 { function transfer(address to, uint256 v) external returns (bool); }
    interface IERC1363 is IERC20 { function transferAndCall(address to, uint256 v) external returns (bool); }
    library SafeERC20 {
        function safeTransfer(IERC20 token, address to, uint256 v) internal {}
        function transferAndCallRelaxed(IERC1363 token, address to, uint256 v, bytes memory d) internal {}
    }
    contract C {
        using SafeERC20 for IERC20;
        function p1(IERC20 alpha) external { alpha.; }
        function p2(IERC20 beta) external { IERC20(beta).; }
        function p3() external { IERC20.transfer.; }
        function p4(IERC20 delta) external { IERC20(delta).transfer.; }
        function p5(IERC20 epsilon) external { epsilon.safeTransfer.; }
    }
"#;

#[test]
fn dot_completion_on_interface_value() {
    let (db, file) = make_test_db(FIXTURE);
    let labels = dot_labels(&db, file, "alpha.");
    assert!(labels.iter().any(|l| l.starts_with("transfer")), "got {labels:?}");
    assert!(labels.iter().any(|l| l.starts_with("safeTransfer")), "got {labels:?}");
    // A library function whose first parameter is a *subtype* must not be
    // attached to the supertype receiver.
    assert!(!labels.iter().any(|l| l.starts_with("transferAndCallRelaxed")), "got {labels:?}");
}

#[test]
fn dot_completion_on_cast_receiver() {
    let (db, file) = make_test_db(FIXTURE);
    let labels = dot_labels(&db, file, "IERC20(beta).");
    assert!(labels.iter().any(|l| l.starts_with("transfer")), "got {labels:?}");
    assert!(labels.iter().any(|l| l.starts_with("safeTransfer")), "got {labels:?}");
    assert!(!labels.iter().any(|l| l.starts_with("transferAndCallRelaxed")), "got {labels:?}");
}

#[test]
fn dot_completion_on_parenthesized_receiver() {
    let source = r#"contract C { struct S { uint x; } function f(S memory s) external { (s). ; ((s)). ; } }"#;
    let (db, file) = make_test_db(source);
    for marker in ["(s).", "((s))."] {
        let labels = dot_labels(&db, file, marker);
        assert_eq!(labels, ["x"], "{marker}");
    }
}

#[test]
fn dot_completion_on_types_function() {
    let (db, file) = make_test_db(FIXTURE);
    let labels = dot_labels(&db, file, "IERC20.transfer.");
    assert!(labels.iter().any(|l| l == "selector"), "got {labels:?}");
}

#[test]
fn dot_completion_on_external_function_value() {
    let (db, file) = make_test_db(FIXTURE);
    let labels = dot_labels(&db, file, "IERC20(delta).transfer.");
    assert!(labels.iter().any(|l| l == "selector"), "got {labels:?}");
    assert!(labels.iter().any(|l| l == "address"), "got {labels:?}");
}

#[test]
fn dot_completion_on_bound_internal_function_is_empty() {
    let (db, file) = make_test_db(FIXTURE);
    let labels = dot_labels(&db, file, "epsilon.safeTransfer.");
    assert!(labels.is_empty(), "got {labels:?}");
}

/// A `using`-attached function's label carries the *unbound* parameter list —
/// the member access already binds the receiver parameter.
#[test]
fn dot_completion_elides_the_bound_receiver_parameter() {
    let (db, file) = make_test_db(FIXTURE);
    let text = db.text(file);
    let offset = (text.find("alpha.").expect("marker") + "alpha.".len()) as u32;
    let cursor = cursor(&db, file, offset);
    let container = cursor.container;
    let resolver = Resolver::build(&db, container);
    let kind = detect_ctx(&cursor, CompletionTriggerKind::INVOKED, None).expect("container");
    let CompletionContextKind::DotAccess { receiver, filter } = kind else {
        panic!("expected dot access");
    };
    let items = complete_dot(&db, &resolver, container, receiver, filter);

    let attached = items
        .iter()
        .find(|item| item.label.starts_with("safeTransfer"))
        .expect("attached `safeTransfer` should be offered");
    assert_eq!(attached.label, "safeTransfer(address, uint256)");
    assert_eq!(
        attached.label_details.as_ref().and_then(|details| details.description.as_deref()),
        Some("function (address, uint256) "),
        "the bound `IERC20 token` receiver must not appear in the signature"
    );
}

/// Overloads stay distinct items — the signature is part of the label.
#[test]
fn dot_completion_keeps_overloads_apart() {
    let (db, file) = make_test_db(
        r#"
        contract C {
            function f(uint8 a) external {}
            function f(uint256 a) external {}
            function probe(C c) external { c.; }
        }
        "#,
    );
    let labels = dot_labels(&db, file, "c.");
    assert!(labels.iter().any(|l| l == "f(uint8)"), "got {labels:?}");
    assert!(labels.iter().any(|l| l == "f(uint256)"), "got {labels:?}");
}

/// The labels a dot offers at a `|` cursor marker. The marker is removed before
/// parsing, so the tree is the one a user typing into a real buffer produces.
fn dot_labels_at_cursor(marked: &str) -> Vec<String> {
    let offset = marked.find('|').expect("cursor marker") as u32;
    let source = marked.replace('|', "");
    let (db, file) = make_test_db(&source);
    let cursor = cursor(&db, file, offset);
    let container = cursor.container;
    let resolver = Resolver::build(&db, container);
    let kind = detect_ctx(&cursor, CompletionTriggerKind::INVOKED, None).expect("a context");
    assert!(
        matches!(&kind, CompletionContextKind::DotAccess { .. }),
        "expected dot access at the cursor, got {kind:?}"
    );
    let CompletionContextKind::DotAccess { receiver, filter } = kind else {
        unreachable!("just asserted")
    };
    complete_dot(&db, &resolver, container, receiver, filter)
        .into_iter()
        .map(|item| item.label)
        .collect()
}

/// A type path still being written has no member expression, so the receiver is
/// the last segment the user typed — and the slot decides what that segment
/// offers: a type slot takes types, not the prefix's functions.
#[test]
fn a_dotted_type_in_a_type_slot_offers_only_types() {
    let source = r#"
        library Lib {
            struct S { uint a; }
            function f() internal {}
        }
        contract C {
            function g(Lib.| x) external {}
        }
    "#;
    let labels = dot_labels_at_cursor(source);
    assert!(labels.iter().any(|l| l == "S"), "the type slot offers the struct: {labels:?}");
    assert!(
        !labels.iter().any(|l| l.starts_with("f(")),
        "the type slot offers no function: {labels:?}"
    );
}

/// A partially typed member still belongs to the segment before the dot:
/// `Lib.S|` completes `S` from `Lib`, rather than treating `S` as the receiver.
#[test]
fn a_partial_prefix_after_a_dot_completes_the_receiver_members() {
    for marked in [
        "library Lib { struct S { uint a; } function f() internal {} } contract C { function g(Lib.S| x) external {} }",
        "library Lib { struct S { uint a; } function f() internal {} } contract C { mapping(uint256 => Lib.S|) m; }",
    ] {
        let labels = dot_labels_at_cursor(marked);
        assert!(labels.iter().any(|label| label == "S"), "the partial type is offered: {labels:?}");
        assert!(
            !labels.iter().any(|label| label.starts_with("f(")),
            "a type slot filters out the function: {labels:?}"
        );
    }
}

/// Recovery stretches `x.` past the dot, and solc treats a comment as whitespace.
#[test]
fn a_comment_between_the_receiver_and_the_dot_is_transparent() {
    for marked in [
        "contract C { function h(address who) external { who /* some text */ .| } }",
        "contract C {\n    function h(address who) external {\n        who // some text\n            .|\n    }\n}",
        "contract C { function h(address who) external { who/*c*/.| } }",
    ] {
        let labels = dot_labels_at_cursor(marked);
        assert_offered(&labels, &["balance", "code"]);
    }
}

#[test]
fn an_unterminated_statement_still_completes_the_receiver() {
    for marked in [
        "// SPDX-License-Identifier: MIT
pragma solidity ^0.8.30;

import * as ns from \"./Base.sol\";

contract X is ns.D {
    function h(address who) external returns (ns.D) {
        (bool ok, bytes memory data) = who.|
        return ns.D(who);
    }
}
",
        "// SPDX-License-Identifier: MIT
pragma solidity ^0.8.30;

import * as ns from \"./Base.sol\";

contract X is ns.D {
    function h(address who) external returns (ns.D) {
        (bool ok, bytes memory data) = who.ca|
        return ns.D(who);
    }
}
",
    ] {
        let labels = dot_labels_at_cursor(marked);
        assert!(
            labels.iter().any(|label| label == "balance"),
            "the receiver's members are offered before the statement is terminated: {labels:?}"
        );
    }
}

/// The receiver is the *last* segment, not the path's head: `Lib.S.|` asks for
/// `S`'s members, and a struct type has none — taking the head would wrongly
/// offer `Lib`'s struct and function instead.
#[test]
fn a_dotted_type_reaches_the_last_segment_not_the_head() {
    let source = r#"
        library Lib {
            struct S { uint a; bool b; }
            function f() internal {}
        }
        contract C {
            function g(Lib.S.| x) external {}
        }
    "#;
    let labels = dot_labels_at_cursor(source);
    assert!(labels.is_empty(), "a struct type has no members: {labels:?}");
}

/// A mapping value is a type slot whose error swallows the dot, so the segment
/// lives inside the completed prefix rather than beside it.
#[test]
fn a_dotted_mapping_value_offers_the_prefixes_types() {
    let source = r#"
        library Lib {
            struct S { uint a; }
            function f() internal {}
        }
        contract C {
            mapping(uint256 => Lib.|) m;
        }
    "#;
    let labels = dot_labels_at_cursor(source);
    assert!(labels.iter().any(|l| l == "S"), "the mapping value offers the struct: {labels:?}");
    assert!(
        !labels.iter().any(|l| l.starts_with("f(")),
        "the mapping value offers no function: {labels:?}"
    );
}

/// A base list takes only contracts and interfaces, so a library prefix's
/// functions and structs are filtered out — the `CONTRACTS` arm of the rule.
#[test]
fn a_dotted_base_offers_only_contracts_and_interfaces() {
    let source = r#"
        library Lib {
            struct S { uint a; }
            function f() internal {}
        }
        contract D is Lib.| {}
    "#;
    let labels = dot_labels_at_cursor(source);
    assert!(labels.is_empty(), "a base list takes neither a struct nor a function: {labels:?}");
}

/// The other half of that rule: a prefix whose members *are* contracts keeps
/// them. `import * as M` makes `M` a namespace, and only `Base` is inheritable.
#[test]
fn a_dotted_base_keeps_the_contracts_it_offers() {
    let db = db_with(&[
        ("src/Base.sol", "contract Base {} struct NotBase { uint a; }"),
        ("src/Main.sol", "import * as M from \"./Base.sol\"; contract D is M. {}"),
    ]);
    let main = db.file(path("src/Main.sol")).expect("Main.sol is loaded");
    let source = db.text(main);
    let offset = (source.find("M.").expect("the base list") + 2) as u32;
    let cursor = cursor(&db, main, offset);
    let container = cursor.container;
    let resolver = Resolver::build(&db, container);
    let kind = detect_ctx(&cursor, CompletionTriggerKind::INVOKED, None).expect("a context");
    let CompletionContextKind::DotAccess { receiver, filter } = kind else {
        panic!("expected dot access, got {kind:?}");
    };
    let labels: Vec<String> = complete_dot(&db, &resolver, container, receiver, filter)
        .into_iter()
        .map(|item| item.label)
        .collect();
    assert!(labels.iter().any(|l| l == "Base"), "the contract is inheritable: {labels:?}");
    assert!(!labels.iter().any(|l| l == "NotBase"), "a struct is not inheritable: {labels:?}");
}

/// A namespace is not inheritable, but `is M.Base` is, so the alias must be offered.
#[test]
fn a_bare_base_list_offers_a_namespace_alias() {
    let db = db_with(&[
        ("src/Base.sol", "contract Base {} struct NotBase { uint a; }"),
        ("src/Main.sol", "import * as M from \"./Base.sol\"; contract D is /*here*/ {}"),
    ]);
    let main = db.file(path("src/Main.sol")).expect("Main.sol is loaded");
    let labels = labels_at(&db, main, "/*here*/");
    assert_offered(&labels, &["M"]);
    assert_absent(&labels, &["Base", "NotBase"]);
}

/// A dangling path is not an item, so the receiver is read from the text.
#[test]
fn a_dangling_namespace_path_offers_its_types() {
    let db = db_with(&[
        ("src/Base.sol", "contract D {} struct Pair { uint a; }"),
        (
            "src/User.sol",
            "import * as ns from \"./Base.sol\";\ncontract Y {\n    ns.D private d;\n    ns.\n}\n",
        ),
    ]);
    let user = db.file(path("src/User.sol")).expect("User.sol is loaded");
    let source = db.text(user);
    let offset = (source.rfind("ns.").expect("the dangling path") + 3) as u32;
    let labels = dot_labels_at(&db, user, offset);
    assert_offered(&labels, &["D", "Pair"]);
    assert_absent(&labels, &["uint256", "msg"]);
}

/// One segment further: a declaration slot keeps only the type-level members.
#[test]
fn a_dangling_qualified_type_offers_its_nested_types() {
    let db = db_with(&[
        ("src/Base.sol", "contract D { enum E { A } function f() public pure {} }"),
        ("src/User.sol", "import * as ns from \"./Base.sol\";\ncontract Y {\n    ns.D.\n}\n"),
    ]);
    let user = db.file(path("src/User.sol")).expect("User.sol is loaded");
    let source = db.text(user);
    let offset = (source.rfind("ns.D.").expect("the dangling path") + 5) as u32;
    let labels = dot_labels_at(&db, user, offset);
    assert_offered(&labels, &["E"]);
    assert_absent(&labels, &["f"]);
}

/// The receiver is read from the text before the cursor, so it must not fire
/// where there is no dot — an incomplete declaration is not a member access.
#[test]
fn an_incomplete_declaration_is_not_a_member_access() {
    for marked in [
        "library Lib { struct S { uint a; } } contract C { function g(Lib |",
        "contract Base {} contract D is Base |",
    ] {
        let offset = marked.find('|').expect("cursor marker") as u32;
        let source = marked.replace('|', "");
        let (db, file) = make_test_db(&source);
        let cursor = cursor(&db, file, offset);
        assert!(
            !matches!(
                detect_ctx(&cursor, CompletionTriggerKind::INVOKED, None),
                Some(CompletionContextKind::DotAccess { .. })
            ),
            "`{}` has no dot to complete on",
            source.trim_end()
        );
    }
}

/// An expression slot accepts both namespaces, so filtering must not narrow it.
#[test]
fn a_dotted_type_in_an_expression_slot_offers_both() {
    let source = r#"
        library Lib {
            struct S { uint a; }
            function f() internal {}
        }
        contract C {
            function g() external { Lib.| }
        }
    "#;
    let labels = dot_labels_at_cursor(source);
    assert!(labels.iter().any(|l| l == "S"), "an expression slot offers the struct: {labels:?}");
    assert!(
        labels.iter().any(|l| l.starts_with("f(")),
        "an expression slot offers the function: {labels:?}"
    );
}

/// Bare-name completion inside a derived contract enumerates the inherited
/// members that named lookup would resolve — internal/public — and omits the
/// ones it would deny: base `private` and `external` declarations (solc
/// reports both as "Undeclared identifier").
#[test]
fn bare_completion_lists_accessible_inherited_members() {
    let (db, file) = make_test_db(
        r#"
        contract A {
            uint internal n;
            uint private p;
            function inter() internal {}
            function pub_() public {}
            function ext() external {}
        }
        contract C is A {
            function probe() external { marker }
        }
        "#,
    );
    let text = db.text(file);
    let offset = (text.find("marker").expect("marker") + "marker".len()) as u32;
    let container = cursor(&db, file, offset).container;
    let resolver = Resolver::build(&db, container);
    let labels: Vec<String> = complete_expr(&db, &resolver, container, offset, CompletionFilter::EXPR)
        .into_iter()
        .map(|item| item.label)
        .collect();

    for offered in ["n", "inter()", "pub_()"] {
        assert!(
            labels.iter().any(|l| l == offered),
            "inherited `{offered}` should be offered; got {labels:?}"
        );
    }
    for denied in ["p", "ext"] {
        assert!(
            !labels.iter().any(|l| l == denied || *l == format!("{denied}()")),
            "inaccessible `{denied}` must not be offered"
        );
    }
}

/// Within the declaring contract the same rule applies: `private` is visible,
/// but an `external` function cannot be called by bare name.
#[test]
fn bare_completion_filters_by_visibility_in_the_own_contract() {
    let (db, file) = make_test_db(
        "contract C { uint256 private priv; function fpriv() private {} function fext() external {} function probe() public { /*here*/ } }",
    );
    let labels = labels_at(&db, file, "/*here*/");
    assert_offered(&labels, &["priv", "fpriv()"]);
    assert_absent(&labels, &["fext"]);
}

// MARK: Braced groups — named arguments and call options

/// Drive the braced-group path the way `completion()` does, using a comment
/// marker to place the cursor. A comment is a tree-sitter *extra*, so it does
/// not disturb the group's shape.
fn group_items(db: &Db, file: File, marker: &str) -> Vec<LspCompletionItem> {
    let text = db.text(file);
    let offset = (text.find(marker).expect("marker") + marker.len()) as u32;
    let cursor = cursor(db, file, offset);
    let container = cursor.container;
    match detect_ctx(&cursor, CompletionTriggerKind::INVOKED, None).expect("a braced group at the marker") {
        CompletionContextKind::BracedGroup {
            kind,
            callee_node,
            existing,
            insert_separator,
        } => complete_braced_group(db, container, kind, &callee_node, &existing, insert_separator),
        other => panic!("expected a braced group, got {other:?}"),
    }
}

fn group_labels(db: &Db, file: File, marker: &str) -> Vec<String> {
    group_items(db, file, marker).into_iter().map(|item| item.label).collect()
}

/// Whether the cursor at `marker` is a braced-group key position.
fn is_group_key(db: &Db, file: File, marker: &str) -> bool {
    let text = db.text(file);
    let offset = (text.find(marker).expect("marker") + marker.len()) as u32;
    matches!(
        detect_ctx(&cursor(db, file, offset), CompletionTriggerKind::INVOKED, None),
        Some(CompletionContextKind::BracedGroup { .. })
    )
}

const GROUP_FIXTURE: &str = r#"
    struct S { uint x; uint y; }
    interface I { function t(address to, uint amount) external; }
    library L { function h(uint first, uint second) internal {} }
    library L2 { function wrapped(I self, address to, uint amount) internal {} }
    contract B { constructor(uint seed) {} }
    contract C {
        using L2 for I;
        function g(uint alpha, uint beta) public payable {}
        function probe() external {
            g({ /*empty*/ });
            g({ alpha: 1, /*second*/ });
            g({ alpha: 1, beta: 2, /*full*/ });
            g({ alpha: /*value*/ 1 });
            S({ /*struct*/ });
            L.h({ /*lib*/ });
            this.g({ /*this*/ });
            this.g{ /*options*/ }(1, 2);
            this.g{ value: 1, /*optionSecond*/ }(1, 2);
            this.g{ value: 1, gas: 1, /*optionFull*/ }(1, 2);
            this.g{ val/*editingOption*/: 1 }(1, 2);
            B b = new B{ /*new*/ }(1);
            I i;
            i.t({ /*iface*/ });
            i.wrapped({ /*bound*/ });
        }
    }
"#;

/// A named-argument key offers the callee's parameter names.
#[test]
fn named_arg_keys_are_the_callee_parameters() {
    let (db, file) = make_test_db(GROUP_FIXTURE);
    let labels = group_labels(&db, file, "/*empty*/");
    assert!(labels.contains(&"alpha".to_string()), "got {labels:?}");
    assert!(labels.contains(&"beta".to_string()), "got {labels:?}");
}

/// The key is inserted with its separator and a snippet stop, since the cursor
/// sits before the `:` and the value is what comes next.
#[test]
fn named_arg_keys_insert_the_separator() {
    let (db, file) = make_test_db(GROUP_FIXTURE);
    let item = group_items(&db, file, "/*empty*/")
        .into_iter()
        .find(|item| item.label == "alpha")
        .expect("`alpha` should be offered");
    assert_eq!(item.insert_text.as_deref(), Some("alpha: $0"));
    assert_eq!(
        item.label_details.and_then(|details| details.description),
        Some("uint256".to_string()),
        "the key carries the parameter's declared type"
    );
}

/// A key that has already been written is not offered again.
#[test]
fn named_arg_keys_skip_the_ones_already_written() {
    let (db, file) = make_test_db(GROUP_FIXTURE);
    assert_eq!(group_labels(&db, file, "/*second*/"), ["beta"]);
    assert!(group_labels(&db, file, "/*full*/").is_empty());
}

/// After the `:` the cursor is in the value, which is an ordinary expression.
#[test]
fn a_value_position_is_not_a_key_position() {
    let (db, file) = make_test_db(GROUP_FIXTURE);
    assert!(!is_group_key(&db, file, "/*value*/"));
}

/// `S({ … })` names a struct's fields.
#[test]
fn named_arg_keys_cover_a_struct_construction() {
    let (db, file) = make_test_db(GROUP_FIXTURE);
    assert_eq!(group_labels(&db, file, "/*struct*/"), ["x", "y"]);
}

/// A member callee works the same as a bare one.
#[test]
fn named_arg_keys_cover_member_callees() {
    let (db, file) = make_test_db(GROUP_FIXTURE);
    for (marker, expected) in [
        ("/*lib*/", ["first", "second"]),
        ("/*this*/", ["alpha", "beta"]),
        ("/*iface*/", ["to", "amount"]),
    ] {
        assert_eq!(
            group_labels(&db, file, marker),
            expected,
            "`{marker}` should offer the callee's parameters"
        );
    }
}

/// A `using`-attached function's receiver parameter is implicit, so it has no
/// key.
#[test]
fn named_arg_keys_skip_a_bound_receiver() {
    let (db, file) = make_test_db(GROUP_FIXTURE);
    assert_eq!(group_labels(&db, file, "/*bound*/"), ["to", "amount"]);
}

/// Call options are `value`/`gas` for an external call, and `value`/`salt` for
/// a contract creation — `gas` is refused on `new`.
#[test]
fn call_option_keys_depend_on_the_callee() {
    let (db, file) = make_test_db(GROUP_FIXTURE);
    assert_eq!(group_labels(&db, file, "/*options*/"), ["value", "gas"]);
    assert_eq!(group_labels(&db, file, "/*optionSecond*/"), ["gas"]);
    assert!(group_labels(&db, file, "/*optionFull*/").is_empty());
    assert_eq!(group_labels(&db, file, "/*new*/"), ["value", "salt"]);
}

#[test]
fn editing_a_call_option_key_does_not_duplicate_its_colon() {
    let (db, file) = make_test_db(GROUP_FIXTURE);
    let item = group_items(&db, file, "/*editingOption*/")
        .into_iter()
        .find(|item| item.label == "value")
        .expect("value remains a candidate while editing its key");
    assert_eq!(item.insert_text.as_deref(), Some("value"));
}

const OVERLOAD_FIXTURE: &str = r#"
    contract C {
        function f() internal {}
        function f(uint256 a, uint256 b) internal {}
        function f(uint256 a, uint256 b, uint256 c, uint256 d, uint256 e) internal {}
        function f(uint256 a, uint256 b, uint256 c, uint256 d, uint256 e, uint256 f) internal {}
        function g() external {
            f({ /*all*/ });
            f({ c: 1, /*two*/ });
            f({ c: 1, f: 1, /*one*/ });
            f({ bogus: 1, /*bogus*/ });
        }
    }
"#;

/// A key is optional when a surviving overload does not take it. The `f()`
/// overload has no named parameters, so it cannot mark `a`/`b` optional; the
/// keys already written prune overloads that do not take them, and a key no
/// overload takes falls back to the whole set.
#[test]
fn named_arg_keys_mark_overload_optional_parameters() {
    let (db, file) = make_test_db(OVERLOAD_FIXTURE);
    assert_eq!(group_labels(&db, file, "/*all*/"), ["a", "b", "?c", "?d", "?e", "?f"]);
    assert_eq!(group_labels(&db, file, "/*two*/"), ["a", "b", "d", "e", "?f"]);
    assert_eq!(group_labels(&db, file, "/*one*/"), ["a", "b", "d", "e"]);
    assert_eq!(group_labels(&db, file, "/*bogus*/"), ["a", "b", "?c", "?d", "?e", "?f"]);
}

/// The `?` is a label marker only: the filter and insert text use the bare
/// name, and required keys sort before optional ones.
#[test]
fn optional_keys_filter_and_insert_the_bare_name() {
    let (db, file) = make_test_db(OVERLOAD_FIXTURE);
    let items = group_items(&db, file, "/*all*/");
    let optional = items.iter().find(|item| item.label == "?c").expect("`?c` should be offered");
    assert_eq!(optional.filter_text.as_deref(), Some("c"));
    assert_eq!(optional.insert_text.as_deref(), Some("c: $0"));
    let required = items.iter().find(|item| item.label == "a").expect("`a` should be offered");
    assert!(
        required.sort_text < optional.sort_text,
        "required keys sort before optional ones: {:?} vs {:?}",
        required.sort_text,
        optional.sort_text
    );
}

// MARK: Partial and broken source

/// The state a user is in the moment they type the `,`: the closing brace may
/// not exist yet, so the parser folds the statement into an `ERROR`. The callee
/// is still inferred — `infer_call` infers it *before* the arguments, and
/// `infer_all`'s sweep types it even when no call was formed.
const PARTIAL_FIXTURE: &str = r#"
    contract C {
        function g(uint alpha, uint beta) public payable {}
        function probe() external {
            g({ alpha: 1, /*unclosed*/ );
            g({ /*opened*/ );
            this.g{ /*opts*/ (1, 2);
        }
    }
"#;

#[test]
fn named_arg_keys_survive_an_unclosed_brace() {
    let (db, file) = make_test_db(PARTIAL_FIXTURE);
    assert_eq!(
        group_labels(&db, file, "/*unclosed*/"),
        ["beta"],
        "the callee is still resolved with no closing brace"
    );
    let mut opened = group_labels(&db, file, "/*opened*/");
    opened.sort();
    assert_eq!(opened, ["alpha", "beta"]);
}

#[test]
fn call_option_keys_survive_an_unclosed_brace() {
    let (db, file) = make_test_db(PARTIAL_FIXTURE);
    assert_eq!(group_labels(&db, file, "/*opts*/"), ["value", "gas"]);
}

const EXTRA_CALLEE_FIXTURE: &str = r#"
    contract B { constructor(uint alpha, uint beta) {} }
    contract C {
        event Ev(uint alpha, uint beta);
        error Er(uint alpha, uint beta);
        modifier m(uint alpha, uint beta) { _; }
        function f(uint alpha, uint beta) public m({ /*modifier*/ }) {}
        function probe() external {
            emit Ev({ /*emit*/ });
            revert Er({ /*revert*/ });
            new B({ /*newNamed*/ });
        }
    }
"#;

#[test]
fn named_group_callees_include_emit_revert_new_and_modifier() {
    let (db, file) = make_test_db(EXTRA_CALLEE_FIXTURE);
    for marker in ["/*emit*/", "/*revert*/", "/*newNamed*/", "/*modifier*/"] {
        assert_eq!(
            group_labels(&db, file, marker),
            ["alpha", "beta"],
            "failed to complete the braced group at {marker}"
        );
    }
}

#[test]
fn nested_named_arguments_do_not_pollute_outer_existing_keys() {
    let (db, file) = make_test_db(
        r#"
        contract C {
            function inner(uint x) internal pure returns (uint) { return x; }
            function outer(uint a, uint x, uint y) internal pure {}
            function probe() external {
                outer({ a: inner({ x: 1 }), /*outer*/ });
            }
        }
        "#,
    );
    assert_eq!(group_labels(&db, file, "/*outer*/"), ["x", "y"]);
}

#[test]
fn delimiters_in_strings_and_comments_do_not_change_the_current_key() {
    let (db, file) = make_test_db(
        r#"
        contract C {
            function outer(string memory a, uint x, uint y) internal pure {}
            function probe() external {
                outer({ a: "comma, colon: brace }", /* : , { } */ });
            }
        }
        "#,
    );
    assert_eq!(group_labels(&db, file, "/* : , { } */"), ["x", "y"]);
}

#[test]
fn external_function_pointer_options_are_offered() {
    let (db, file) = make_test_db(
        r#"
        contract C {
            function() external payable fp;
            function probe() external { fp{ /*fnptr*/ }(); }
        }
        "#,
    );
    assert_eq!(group_labels(&db, file, "/*fnptr*/"), ["value", "gas"]);
}

#[test]
fn editing_a_key_before_its_colon_does_not_insert_another_colon() {
    let (db, file) = make_test_db(
        r#"
        contract C {
            function g(uint256 alpha) public {}
            function probe() external { g({ alp/*editing*/: 1 }); }
        }
        "#,
    );
    let item = group_items(&db, file, "/*editing*/")
        .into_iter()
        .find(|item| item.label == "alpha")
        .expect("alpha remains a candidate while editing its name");
    assert_eq!(item.insert_text.as_deref(), Some("alpha"));
}

#[test]
fn incomplete_pair_does_not_discard_completed_named_pairs() {
    let (db, file) = make_test_db(
        r#"
        contract C {
            function g(uint256 alpha, uint256 beta) public {}
            function probe() external { g({ alpha: 1, beta: }); }
        }
        "#,
    );
    let def = find_function(&db, file, "probe");
    let body = db.body_map(BodyOwnerId::Function(match def {
        DefId::Function(id) => id,
        _ => unreachable!(),
    }));
    let pairs = body
        .syntax_store
        .exprs
        .iter()
        .find_map(|(_, expr)| match expr {
            Expr::NamedArgs(named) => Some(named),
            _ => None,
        })
        .expect("the braced argument should still lower");
    assert_eq!(pairs.len(), 1);
    assert_eq!(body.syntax_store.key_name(pairs[0].key).as_str(), "alpha");
}

#[test]
fn incomplete_call_option_does_not_discard_completed_options() {
    let (db, file) = make_test_db(
        r#"
        contract C {
            function g() public payable {}
            function probe() external { this.g{ value: 1, gas: }(); }
        }
        "#,
    );
    let def = find_function(&db, file, "probe");
    let body = db.body_map(BodyOwnerId::Function(match def {
        DefId::Function(id) => id,
        _ => unreachable!(),
    }));
    let options = body
        .syntax_store
        .exprs
        .iter()
        .find_map(|(_, expr)| match expr {
            Expr::CallOptions { options, .. } => Some(options),
            _ => None,
        })
        .expect("the call-options group should still lower");
    assert_eq!(options.len(), 1);
    assert_eq!(body.syntax_store.key_name(options[0].key).as_str(), "value");
}

// MARK: Label rendering

/// The client concatenates `label` and `label_details.detail` with nothing
/// between them, so a detail that does not start with a separator glues the
/// type onto the name (`amountuint256`).
#[test]
fn local_completion_separates_its_type_hint() {
    let (db, file) = make_test_db(
        r#"
        contract C {
            function f() public {
                uint256 amount = 1;
                /*here*/;
            }
        }
        "#,
    );
    let text = db.text(file);
    let marker = "/*here*/";
    let offset = (text.find(marker).expect("marker") + marker.len()) as u32;
    let container = cursor(&db, file, offset).container;
    let resolver = Resolver::build(&db, container);
    let item = complete_expr(&db, &resolver, container, offset, CompletionFilter::EXPR)
        .into_iter()
        .find(|item| item.label == "amount")
        .expect("the local should be offered");

    let details = item.label_details.expect("label details");
    assert_eq!(
        format!("{}{}", item.label, details.detail.expect("a type hint")),
        "amount uint256",
        "the type hint must not be glued to the label"
    );
}

// MARK: Context detection

const CONTEXT_FIXTURE: &str = r#"
    import "./A.sol" /*importHere*/;
    interface IERC20 { function transfer(address to, uint256 amount) external returns (bool); }
    contract Base {}
    contract Other {}
    library Lib { function helper() internal {} }
    struct Pair { uint256 a; uint256 b; }
    contract C is Base {
        /*itemHere*/
        uint256 state;
        event Paid(address indexed from);
        error Failed(uint256 code);
        modifier onlyOwner() { _; }
        function f(uint256 param) public onlyOwner {
            uint256 local;
            /*bodyHere*/
        }
        function g(/*typeHere*/ uint256) public {}
        function h() public /*modifierHere*/ onlyOwner {}
        function i() public onlyOwner(/*modifierArgsHere*/) {}
        function j() public { emit /*emitHere*/; }
        function k() public { emit Paid(/*emitArgsHere*/); }
        function l() public { revert /*revertHere*/; }
        function m() public { revert Failed(/*revertArgsHere*/); }
    }
    contract D is Base /*inheritanceHere*/ {}
    contract E { modifier onlyDeployer() { _; } constructor() /*ctorHere*/ {} }
    /*fileHere*/
"#;

/// Drive `detect_ctx` + dispatch the way `completion()` does, with the cursor
/// at the start of a comment marker so the comment's text never leaks into the
/// context's text window.
fn items_at(db: &Db, file: File, marker: &str) -> Vec<LspCompletionItem> {
    let text = db.text(file);
    let offset = text.find(marker).expect("marker") as u32;
    let cursor = cursor(db, file, offset);
    let container = cursor.container;
    let resolver = Resolver::build(db, container);
    let Some(kind) = detect_ctx(&cursor, CompletionTriggerKind::INVOKED, None) else {
        return Vec::new();
    };
    complete_at(db, &resolver, container, offset, kind)
}

fn labels_at(db: &Db, file: File, marker: &str) -> Vec<String> {
    items_at(db, file, marker).into_iter().map(|item| item.label).collect()
}

/// Dot completion at a byte offset, for the two-file workspaces a namespace needs.
fn dot_labels_at(db: &Db, file: File, offset: u32) -> Vec<String> {
    let cursor = cursor(db, file, offset);
    let container = cursor.container;
    let resolver = Resolver::build(db, container);
    let Some(CompletionContextKind::DotAccess { receiver, filter }) = detect_ctx(&cursor, CompletionTriggerKind::INVOKED, None) else {
        return Vec::new();
    };
    complete_dot(db, &resolver, container, receiver, filter)
        .into_iter()
        .map(|item| item.label)
        .collect()
}

fn assert_offered(labels: &[String], expected: &[&str]) {
    for label in expected {
        assert!(
            labels
                .iter()
                .any(|offered| offered == label || offered.starts_with(&format!("{label}("))),
            "`{label}` should be offered; got {labels:?}"
        );
    }
}

fn assert_absent(labels: &[String], denied: &[&str]) {
    for label in denied {
        assert!(
            !labels
                .iter()
                .any(|offered| offered == label || offered.starts_with(&format!("{label}("))),
            "`{label}` must not be offered; got {labels:?}"
        );
    }
}

#[test]
fn expression_position_offers_values_and_casts() {
    let (db, file) = make_test_db(CONTEXT_FIXTURE);
    let labels = labels_at(&db, file, "/*bodyHere*/");
    assert_offered(&labels, &["local", "param", "state", "Base"]);
    assert_absent(&labels, &["Paid", "Failed", "onlyOwner"]);
}

#[test]
fn modifier_position_offers_only_modifiers() {
    let (db, file) = make_test_db(CONTEXT_FIXTURE);
    let labels = labels_at(&db, file, "/*modifierHere*/");
    assert_offered(&labels, &["onlyOwner"]);
    assert_absent(&labels, &["state", "local", "param", "Base", "msg", "contract"]);
}

/// Only a parameterless modifier inserts its bare name: modifier use sites can
/// omit the list, while functions still need their parentheses.
#[test]
fn callable_insert_text_matches_the_callable_kind() {
    let (db, file) = make_test_db(
        r#"
        contract C {
            modifier onlyOwner() { _; }
            modifier onlyRole(uint256 id) { _; }
            function ping() public {}
            function send(uint256 amount) public {}
            function f() public /*modifierHere*/ {}
            function g() public { /*exprHere*/ }
        }
        "#,
    );

    let items = items_at(&db, file, "/*modifierHere*/");
    let zero = items
        .iter()
        .find(|item| item.label == "onlyOwner()")
        .expect("`onlyOwner` is offered");
    assert_eq!(zero.insert_text.as_deref(), Some("onlyOwner"));
    let one = items
        .iter()
        .find(|item| item.label == "onlyRole(uint256)")
        .expect("`onlyRole` is offered");
    assert_eq!(one.insert_text.as_deref(), Some("onlyRole($0)"));

    let items = items_at(&db, file, "/*exprHere*/");
    let zero = items.iter().find(|item| item.label == "ping()").expect("`ping` is offered");
    assert_eq!(zero.insert_text.as_deref(), Some("ping()"));
    let one = items.iter().find(|item| item.label == "send(uint256)").expect("`send` is offered");
    assert_eq!(one.insert_text.as_deref(), Some("send($0)"));
}

#[test]
fn modifier_arguments_are_expressions() {
    let (db, file) = make_test_db(CONTEXT_FIXTURE);
    let labels = labels_at(&db, file, "/*modifierArgsHere*/");
    assert_absent(&labels, &["onlyOwner", "Paid", "Failed"]);
}

#[test]
fn type_position_offers_only_types() {
    let (db, file) = make_test_db(CONTEXT_FIXTURE);
    let labels = labels_at(&db, file, "/*typeHere*/");
    assert_offered(&labels, &["Base", "uint256", "Pair"]);
    assert_absent(&labels, &["state", "local", "onlyOwner", "msg"]);
}

#[test]
fn inheritance_offers_only_contracts_and_never_the_declared_one() {
    let (db, file) = make_test_db(CONTEXT_FIXTURE);
    let labels = labels_at(&db, file, "/*inheritanceHere*/");
    assert_offered(&labels, &["Base", "Other"]);
    assert_absent(
        &labels,
        &["D", "Lib", "Pair", "uint256", "state", "local", "onlyOwner", "msg", "contract"],
    );
}

#[test]
fn a_constructor_header_offers_contracts_and_modifiers() {
    let (db, file) = make_test_db(CONTEXT_FIXTURE);
    let labels = labels_at(&db, file, "/*ctorHere*/");
    assert_offered(&labels, &["Base", "Other", "onlyDeployer"]);
    assert_absent(&labels, &["E", "state", "uint256", "msg"]);
}

/// A contract header with no `is` yet has nothing to complete: the next token
/// is `is`, `{`, or a name of the contract's own.
#[test]
fn a_contract_header_before_its_base_list_offers_nothing() {
    let (db, file) = make_test_db("contract Base {}\ncontract C /*here*/ {}");
    let labels = labels_at(&db, file, "/*here*/");
    assert!(labels.is_empty(), "nothing is valid here: {labels:?}");

    // The `is` clause is still the base list, not the body.
    let (db, file) = make_test_db("contract Base {}\ncontract C is /*here*/ {}");
    assert_offered(&labels_at(&db, file, "/*here*/"), &["Base"]);
}

#[test]
fn a_contract_body_offers_declaration_snippets_and_types() {
    let (db, file) = make_test_db(CONTEXT_FIXTURE);
    let labels = labels_at(&db, file, "/*itemHere*/");
    assert_offered(&labels, &["function", "uint256", "Base"]);
    assert_absent(&labels, &["msg", "state", "onlyOwner", "local"]);
}

#[test]
fn a_file_item_list_offers_top_level_declarations() {
    let (db, file) = make_test_db(CONTEXT_FIXTURE);
    let labels = labels_at(&db, file, "/*fileHere*/");
    assert_offered(&labels, &["contract", "interface", "library", "uint256", "Base"]);
    assert_absent(&labels, &["constructor", "modifier", "msg", "state"]);
}

#[test]
fn a_function_body_has_no_declaration_snippets() {
    let (db, file) = make_test_db(CONTEXT_FIXTURE);
    let labels = labels_at(&db, file, "/*bodyHere*/");
    assert_absent(&labels, &["function", "contract", "modifier", "struct"]);
}

#[test]
fn emit_position_offers_events() {
    let (db, file) = make_test_db(CONTEXT_FIXTURE);
    let labels = labels_at(&db, file, "/*emitHere*/");
    assert_offered(&labels, &["Paid"]);
    assert_absent(&labels, &["Failed", "state", "msg"]);
}

#[test]
fn revert_position_offers_errors() {
    let (db, file) = make_test_db(CONTEXT_FIXTURE);
    let labels = labels_at(&db, file, "/*revertHere*/");
    assert_offered(&labels, &["Failed"]);
    assert_absent(&labels, &["Paid", "state", "msg"]);
}

#[test]
fn emit_and_revert_arguments_are_expressions() {
    let (db, file) = make_test_db(CONTEXT_FIXTURE);
    for marker in ["/*emitArgsHere*/", "/*revertArgsHere*/"] {
        let labels = labels_at(&db, file, marker);
        assert_absent(&labels, &["Paid", "Failed"]);
    }
}

#[test]
fn import_position_offers_nothing() {
    let (db, file) = make_test_db(CONTEXT_FIXTURE);
    assert!(labels_at(&db, file, "/*importHere*/").is_empty());
}

const IMPORT_DEP: &str = r#"
    import {Helper} from "./Helper.sol";
    import "./Global.sol";
    contract Base { function transfer() public {} }
    interface IERC20 {}
    library Lib { function f() internal {} }
    struct Pair { uint256 a; }
    enum Kind { A }
    error Failed();
    event Paid();
    uint256 constant X = 1;
    function helper() {}
    using Lib for uint256;
"#;

const IMPORT_HELPER: &str = "contract Helper {}\n";
const IMPORT_GLOBAL: &str = "contract Reexported {}\n";

const PATH_DEP: &str = "contract Dep {}\n";
const PATH_HELPER: &str = "contract Helper {}\n";
const PATH_NESTED: &str = "contract Nested {}\n";
const PATH_TOKEN: &str = "contract Token {}\n";

/// `src/{Dep,Helper,sub/Nested}.sol`, `lib/Token.sol`, and `@lib/` → `lib/`.
fn import_path_db(main: &str) -> (Db, File) {
    let mut workspace = test_workspace(main);
    let root = workspace.roots[0].path.clone();
    for (name, text) in [
        ("src/Dep.sol", PATH_DEP),
        ("src/Helper.sol", PATH_HELPER),
        ("src/sub/Nested.sol", PATH_NESTED),
        ("lib/Token.sol", PATH_TOKEN),
    ] {
        workspace.roots[0].files.push(LoadedFile {
            path: NormalizedPath::new(root.join(name)),
            text: Some(Rope::from_str(text)),
        });
    }
    workspace.packages[0].remappings.push(Remapping {
        context: None,
        prefix: "@lib/".to_string(),
        target: NormalizedPath::new(root.join("lib")),
    });
    let main_path = workspace.roots[0].files[0].path.clone();
    let db = Db::new(workspace);
    let file = db.file(&main_path).expect("Main is indexed");
    (db, file)
}

/// The text a completion replaces the string contents with.
fn replaced_with(items: &[LspCompletionItem], label: &str) -> String {
    let item = items.iter().find(|item| item.label == label).unwrap_or_else(|| {
        panic!(
            "`{label}` not offered; got {:?}",
            items.iter().map(|i| &i.label).collect::<Vec<_>>()
        )
    });
    match item.text_edit.as_ref().expect("a text edit") {
        CompletionTextEdit::Edit(edit) => edit.new_text.clone(),
        CompletionTextEdit::InsertAndReplace(edit) => edit.new_text.clone(),
    }
}

/// A workspace with `main` plus the three files `IMPORT_DEP` references.
fn import_db(main: &str) -> (Db, File) {
    let mut workspace = test_workspace(main);
    let root = workspace.roots[0].path.clone();
    for (name, text) in [
        ("src/Dep.sol", IMPORT_DEP),
        ("src/Helper.sol", IMPORT_HELPER),
        ("src/Global.sol", IMPORT_GLOBAL),
    ] {
        workspace.roots[0].files.push(LoadedFile {
            path: NormalizedPath::new(root.join(name)),
            text: Some(Rope::from_str(text)),
        });
    }
    let main_path = workspace.roots[0].files[0].path.clone();
    let db = Db::new(workspace);
    let file = db.file(&main_path).expect("Main is indexed");
    (db, file)
}

/// A named-import list offers the dep's own symbols plus what it re-exports,
/// and never a member or a `using`.
#[test]
fn a_named_import_list_offers_the_dep_symbols() {
    let (db, file) = import_db("import { /*here*/ } from \"./Dep.sol\";\ncontract C {}\n");
    let labels = labels_at(&db, file, "/*here*/");
    assert_offered(
        &labels,
        &[
            "Base",       // own contract
            "IERC20",     // own interface
            "Lib",        // own library
            "Pair",       // own struct
            "Kind",       // own enum
            "Failed",     // own error
            "Paid",       // own event
            "X",          // own constant
            "helper",     // own free function
            "Helper",     // named import in the dep
            "Reexported", // global import in the dep
        ],
    );
    assert_absent(&labels, &["transfer", "using", "C"]);
}

/// A symbol already listed is not offered again.
#[test]
fn a_named_import_list_skips_symbols_already_listed() {
    let (db, file) = import_db("import { Base, /*here*/ } from \"./Dep.sol\";\ncontract C {}\n");
    let labels = labels_at(&db, file, "/*here*/");
    assert_absent(&labels, &["Base"]);
    assert_offered(&labels, &["IERC20"]);
}

/// After `as` the position is a fresh alias, not a symbol.
#[test]
fn an_import_alias_position_offers_nothing() {
    let (db, file) = import_db("import { Base as /*here*/ } from \"./Dep.sol\";\ncontract C {}\n");
    assert!(labels_at(&db, file, "/*here*/").is_empty());
}

/// An unresolvable source has no symbols to offer.
#[test]
fn an_unresolved_import_list_offers_nothing() {
    let (db, file) = import_db("import { /*here*/ } from \"./Missing.sol\";\ncontract C {}\n");
    assert!(labels_at(&db, file, "/*here*/").is_empty());
}

/// `{` and `,` inside an import list open the symbol list.
#[test]
fn import_list_braces_and_commas_trigger_symbols() {
    for (source, trigger) in [
        ("import { /*here*/ } from \"./Dep.sol\";\ncontract C {}\n", "{"),
        ("import { Base, /*here*/ } from \"./Dep.sol\";\ncontract C {}\n", ","),
    ] {
        let (db, file) = import_db(source);
        assert!(
            matches!(
                trigger_context_at(&db, file, "/*here*/", trigger),
                Some(CompletionContextKind::ImportNames { .. })
            ),
            "`{trigger}` in an import list should open the symbol list"
        );
        assert_offered(&labels_at(&db, file, "/*here*/"), &["IERC20"]);
    }
}

/// An `override(…)` list offers only the bases that define the member — not the
/// unrelated base, and no values or builtins.
#[test]
fn an_override_list_offers_only_the_defining_bases() {
    let (db, file) = make_test_db(
        "contract A { function f() public virtual {} } \
         contract B { function f() public virtual {} } \
         contract D {} \
         contract C is A, B, D { function f() public override(/*here*/) {} }",
    );
    let labels = labels_at(&db, file, "/*here*/");
    assert_offered(&labels, &["A", "B"]);
    assert_absent(&labels, &["D", "C", "f", "uint256", "msg"]);
}

/// A base already listed in the specifier is not offered again.
#[test]
fn an_override_list_skips_bases_already_listed() {
    let (db, file) = make_test_db(
        "contract A { function f() public virtual {} } \
         contract B { function f() public virtual {} } \
         contract C is A, B { function f() public override(A, /*here*/) {} }",
    );
    let labels = labels_at(&db, file, "/*here*/");
    assert_offered(&labels, &["B"]);
    assert_absent(&labels, &["A"]);
}

/// An unclosed `override(` is recognised from the text and offers the same set.
#[test]
fn an_unclosed_override_list_offers_the_defining_bases() {
    let (db, file) =
        make_test_db("contract A { function f() public virtual {} } contract C is A { function f() public override(/*here*/ {} }");
    let labels = labels_at(&db, file, "/*here*/");
    assert_offered(&labels, &["A"]);
    assert_absent(&labels, &["uint256", "msg"]);
}

/// Modifiers carry the same override list as functions.
#[test]
fn an_override_list_covers_modifiers() {
    let (db, file) = make_test_db("contract A { modifier m() virtual { _; } } contract C is A { modifier m() override(/*here*/) { _; } }");
    let labels = labels_at(&db, file, "/*here*/");
    assert_offered(&labels, &["A"]);
    assert_absent(&labels, &["uint256", "msg"]);
}

/// A path lists one directory level: files and the next directories, never a
/// nested file directly. A directory is inserted without its `/`, so typing it
/// fires the trigger for the next level.
#[test]
fn an_import_path_lists_one_directory_level() {
    let (db, file) = import_path_db("import \".//*here*/\";\ncontract C {}\n");
    let items = items_at(&db, file, "/*here*/");
    let labels: Vec<String> = items.iter().map(|item| item.label.clone()).collect();
    assert_offered(&labels, &["Dep.sol", "Helper.sol", "sub"]);
    assert_absent(&labels, &["Nested.sol", "Token.sol", "sub/"]);
    assert_eq!(replaced_with(&items, "Dep.sol"), "./Dep.sol");
    assert_eq!(replaced_with(&items, "sub"), "./sub");
}

/// The typed segment narrows the list; a nested file stays behind its directory.
#[test]
fn an_import_path_narrows_on_the_typed_segment() {
    let (db, file) = import_path_db("import \"./D/*here*/\";\ncontract C {}\n");
    let labels = labels_at(&db, file, "/*here*/");
    assert_offered(&labels, &["Dep.sol"]);
    assert_absent(&labels, &["Helper.sol", "sub/"]);
}

/// A `/` descends one directory, and the edit keeps the typed directory.
#[test]
fn an_import_path_descends_a_directory() {
    let (db, file) = import_path_db("import \"./sub//*here*/\";\ncontract C {}\n");
    let items = items_at(&db, file, "/*here*/");
    let labels: Vec<String> = items.iter().map(|item| item.label.clone()).collect();
    assert_offered(&labels, &["Nested.sol"]);
    assert_absent(&labels, &["Dep.sol"]);
    assert_eq!(replaced_with(&items, "Nested.sol"), "./sub/Nested.sol");
}

/// A bare path is package-root relative, not relative to the importing file.
#[test]
fn an_import_path_from_the_package_root() {
    let (db, file) = import_path_db("import \"/*here*/\";\ncontract C {}\n");
    let labels = labels_at(&db, file, "/*here*/");
    assert_offered(&labels, &["src", "lib"]);
    assert_absent(&labels, &["Dep.sol"]);
}

/// A remapped prefix resolves through the package's remappings.
#[test]
fn an_import_path_follows_a_remapping() {
    let (db, file) = import_path_db("import \"@lib//*here*/\";\ncontract C {}\n");
    let items = items_at(&db, file, "/*here*/");
    let labels: Vec<String> = items.iter().map(|item| item.label.clone()).collect();
    assert_offered(&labels, &["Token.sol"]);
    assert_absent(&labels, &["@lib/"]);
    assert_eq!(replaced_with(&items, "Token.sol"), "@lib/Token.sol");
}

/// A partial remapping prefix completes to the remapping itself — without the
/// trailing `/`, so typing it fires the trigger for the next level.
#[test]
fn a_partial_remapping_prefix_completes() {
    let (db, file) = import_path_db("import \"@li/*here*/\";\ncontract C {}\n");
    let items = items_at(&db, file, "/*here*/");
    assert_offered(&items.iter().map(|item| item.label.clone()).collect::<Vec<_>>(), &["@lib"]);
    assert_eq!(replaced_with(&items, "@lib"), "@lib");

    let (db, file) = import_path_db("import \"@li//*here*/\";\ncontract C {}\n");
    let items = items_at(&db, file, "/*here*/");
    assert_offered(&items.iter().map(|item| item.label.clone()).collect::<Vec<_>>(), &["@lib/"]);
    assert_eq!(replaced_with(&items, "@lib/"), "@lib/");
}

/// `.` inside an import string is a path separator, not a member access.
#[test]
fn a_dot_in_an_import_path_is_not_a_member_access() {
    let (db, file) = import_path_db("import \"./Dep.\";\ncontract C {}\n");
    let text = db.text(file);
    let offset = (text.find("Dep.").expect("the typed path segment") + "Dep.".len()) as u32;
    let cursor = cursor(&db, file, offset);
    for kind in [
        detect_ctx(&cursor, CompletionTriggerKind::TRIGGER_CHARACTER, Some(".")),
        detect_ctx(&cursor, CompletionTriggerKind::INVOKED, None),
    ] {
        assert!(
            matches!(kind, Some(CompletionContextKind::ImportPath { .. })),
            "expected an import path, got {kind:?}"
        );
    }
}

/// An address literal is an `address`, so it completes address members and any `using`.
#[test]
fn an_address_literal_completes_like_an_address() {
    let (db, file) = make_test_db(
        r#"
        library Send { function twice(address a) internal pure returns (address) { return a; } }
        contract C {
            using Send for address;
            function f() external view {
                0x5B38Da6a701c568545dCfcB03FcB875f56beddC4.
            }
        }
        "#,
    );
    let labels = dot_labels(&db, file, "0x5B38Da6a701c568545dCfcB03FcB875f56beddC4.");
    assert_offered(&labels, &["balance", "code", "twice"]);
}

#[test]
fn a_numeric_dot_offers_no_members() {
    let (db, file) = make_test_db("contract C { function f() external { uint x = 5.\n } }");
    let text = db.text(file);
    let offset = (text.find("5.").expect("the literal") + 2) as u32;
    let cursor = cursor(&db, file, offset);
    let container = cursor.container;
    let resolver = Resolver::build(&db, container);
    let kind = detect_ctx(&cursor, CompletionTriggerKind::INVOKED, None).expect("a dot context");
    let labels: Vec<String> = complete_at(&db, &resolver, container, offset, kind)
        .into_iter()
        .map(|item| item.label)
        .collect();

    assert_eq!(cursor.receiver().map(|r| &text[r.start as usize..r.end as usize]), Some("5"));
    assert!(labels.is_empty(), "{labels:?}");
}

/// An imported declaration's byte range means nothing in the importing file:
/// only a declaration in the current file can overlap the cursor.
#[test]
fn an_imported_base_overlapping_cursor_offset_is_not_excluded() {
    let main = "import {Base} from \"./Base.sol\";\ncontract C is /*here*/ {}\n";
    let cursor_offset = main.find("/*here*/").expect("marker");
    let padding = " ".repeat(cursor_offset + 30);
    let base = format!("contract Base {{\n{padding}\n}}\n");

    let mut workspace = test_workspace(main);
    let root = workspace.roots[0].path.clone();
    workspace.roots[0].files.push(LoadedFile {
        path: NormalizedPath::new(root.join("src/Base.sol")),
        text: Some(Rope::from_str(&base)),
    });
    let main_path = workspace.roots[0].files[0].path.clone();
    let db = Db::new(workspace);
    let file = db.file(&main_path).expect("Main is indexed");

    let labels = labels_at(&db, file, "/*here*/");
    assert_offered(&labels, &["Base"]);
    assert_absent(&labels, &["C"]);
}

#[test]
fn a_partial_identifier_in_an_item_list_keeps_declaration_snippets() {
    let (db, file) = make_test_db("contract C { uint256 state; fun/*here*/ }");
    let labels = labels_at(&db, file, "/*here*/");
    assert_offered(&labels, &["function", "uint256"]);
    assert_absent(&labels, &["msg", "state"]);

    let (db, file) = make_test_db("con/*here*/");
    let labels = labels_at(&db, file, "/*here*/");
    assert_offered(&labels, &["contract"]);
    assert_absent(&labels, &["msg"]);
}

#[test]
fn variable_initializers_are_expressions_not_item_lists() {
    let (db, file) = make_test_db("contract C { uint256 constant X = 1; uint256 y = /*here*/; }");
    let labels = labels_at(&db, file, "/*here*/");
    assert_offered(&labels, &["X"]);
    assert_absent(&labels, &["function", "contract"]);

    let (db, file) = make_test_db("uint256 constant A = 1; uint256 constant B = /*here*/;");
    let labels = labels_at(&db, file, "/*here*/");
    assert_offered(&labels, &["A"]);
    assert_absent(&labels, &["function", "contract"]);
}

#[test]
fn struct_bodies_offer_types_and_enum_bodies_offer_nothing() {
    for source in ["contract C { struct S { /*here*/ } }", "contract C { struct S { ui/*here*/ } }"] {
        let (db, file) = make_test_db(source);
        let labels = labels_at(&db, file, "/*here*/");
        assert_offered(&labels, &["uint256"]);
        assert_absent(&labels, &["function", "msg"]);
    }

    let (db, file) = make_test_db("contract C { enum E { A, /*here*/ } }");
    assert!(labels_at(&db, file, "/*here*/").is_empty());

    let (db, file) = make_test_db("contract C { mapping(address => /*here*/) public m; }");
    let labels = labels_at(&db, file, "/*here*/");
    assert_offered(&labels, &["uint256"]);
    assert_absent(&labels, &["msg", "function"]);
}

/// Once a declaration's type is complete only a fresh name can follow, so
/// nothing is offered. An unfinished type (`mapping(address =>`) is still a
/// type position, and a comment after a completed member does not start a
/// name slot.
#[test]
fn a_completed_type_leaves_only_the_name_slot() {
    for source in [
        "contract C { struct S { uint256 /*here*/ } }",
        "contract C { struct S { mapping(address => uint256) /*here*/ } }",
        "contract C { struct S { function(uint256) external /*here*/ } }",
        "contract C { uint256 /*here*/ }",
        "contract C { function f(uint256 /*here*/) public {} }",
        "contract C { function f() public returns (uint256 /*here*/) {} }",
    ] {
        let (db, file) = make_test_db(source);
        assert!(labels_at(&db, file, "/*here*/").is_empty(), "`{source}` should offer nothing");
    }

    for source in [
        "contract C { struct S { mapping(address => /*here*/ } }",
        "contract C { struct S { uint256 a; /*here*/ } }",
        "contract C { struct S { uint256 a; // note\n    /*here*/ } }",
        "contract C { function f(uint256 a, /*here*/) public {} }",
        "contract C { function f() public returns (/*here*/) {} }",
        "contract C { function f() public returns (uint256, /*here*/) {} }",
    ] {
        let (db, file) = make_test_db(source);
        let labels = labels_at(&db, file, "/*here*/");
        assert!(
            labels.iter().any(|label| label == "uint256"),
            "`{source}` should offer types; got {labels:?}"
        );
    }
}

#[test]
fn an_undelimited_keyword_prefix_stays_an_expression() {
    let (db, file) = make_test_db("contract C { event Paid(); function f() public { uint256 emitter = 1; emit/*here*/ } }");
    let labels = labels_at(&db, file, "/*here*/");
    assert_offered(&labels, &["emitter"]);
    assert_absent(&labels, &["Paid"]);
}

/// Items are bucketed: locals, members, file declarations, builtins, snippets.
#[test]
fn completions_are_bucketed_by_scope() {
    let (db, file) = make_test_db(
        "contract Base {}\ncontract C is Base { uint256 state; function f(uint256 param) public { uint256 local; /*here*/ } }",
    );
    let items = items_at(&db, file, "/*here*/");
    let tier = |label: &str| {
        items
            .iter()
            .find(|item| item.label == label)
            .and_then(|item| item.sort_text.clone())
            .unwrap_or_else(|| panic!("`{label}` not offered"))
    };

    assert!(tier("local").starts_with("0_"), "{}", tier("local"));
    assert!(tier("state").starts_with("1_"), "{}", tier("state"));
    assert!(tier("Base").starts_with("2_"), "{}", tier("Base"));
    assert!(tier("uint256").starts_with("3_"), "{}", tier("uint256"));
}

/// Interfaces and libraries cannot declare the contract-only snippets.
#[test]
fn item_list_snippets_respect_the_container_kind() {
    let (db, file) = make_test_db("interface I { /*here*/ }");
    let labels = labels_at(&db, file, "/*here*/");
    assert_offered(&labels, &["function", "event", "struct"]);
    assert_absent(&labels, &["constructor", "fallback", "receive", "modifier", "mapping", "contract"]);

    let (db, file) = make_test_db("library L { /*here*/ }");
    let labels = labels_at(&db, file, "/*here*/");
    assert_offered(&labels, &["function", "event", "struct"]);
    assert_absent(&labels, &["constructor", "fallback", "receive", "mapping", "contract"]);

    let (db, file) = make_test_db("contract C { /*here*/ }");
    let labels = labels_at(&db, file, "/*here*/");
    assert_offered(&labels, &["constructor", "fallback", "receive", "modifier", "mapping"]);
    assert_absent(&labels, &["contract", "interface", "library"]);
}

fn context_at(db: &Db, file: File, marker: &str) -> Option<CompletionContextKind> {
    let text = db.text(file);
    let offset = text.find(marker).expect("marker") as u32;
    detect_ctx(&cursor(db, file, offset), CompletionTriggerKind::INVOKED, None)
}

fn trigger_context_at(db: &Db, file: File, marker: &str, trigger: &str) -> Option<CompletionContextKind> {
    let text = db.text(file);
    let offset = text.find(marker).expect("marker") as u32;
    detect_ctx(&cursor(db, file, offset), CompletionTriggerKind::TRIGGER_CHARACTER, Some(trigger))
}

/// The body after `is Base` must not be classified by the header's `is`.
#[test]
fn a_contract_body_is_an_item_list_not_an_inheritance_list() {
    let (db, file) = make_test_db("contract Base {}\ncontract C is Base { /*here*/ }");
    assert!(matches!(context_at(&db, file, "/*here*/"), Some(CompletionContextKind::ItemList)));
}

/// A return list is a type position even though it is the second `(`.
#[test]
fn a_return_parameter_list_is_a_type_position() {
    let (db, file) = make_test_db("contract C { function f() public returns (/*here*/) {} }");
    assert!(matches!(context_at(&db, file, "/*here*/"), Some(CompletionContextKind::Type)));
}

/// A partial type name after `for` is still the `for` target.
#[test]
fn a_using_for_target_accepts_a_partial_type() {
    let (db, file) = make_test_db("contract C { using L for ui/*here*/; }");
    assert!(matches!(context_at(&db, file, "/*here*/"), Some(CompletionContextKind::Type)));
}

/// A statement that was never terminated merges with the next line, so its own keyword decides.
#[test]
fn a_merged_statement_is_classified_from_its_own_keyword() {
    for source in [
        "contract C { function f() external { uint x =\n using L for /*here*/; } }",
        "contract C { function f(\n using L for /*here*/; } }",
    ] {
        let (db, file) = make_test_db(source);
        assert!(
            matches!(context_at(&db, file, "/*here*/"), Some(CompletionContextKind::Type)),
            "the `using` directive's target is a type slot in {source:?}: {:?}",
            context_at(&db, file, "/*here*/")
        );
    }

    let (db, file) = make_test_db("contract C { function f(function(uint) external cb, /*here*/) external {} }");
    assert!(
        matches!(context_at(&db, file, "/*here*/"), Some(CompletionContextKind::Type)),
        "a function type's parameter list is a type slot, not a modifier list"
    );
}

/// An empty target is a type slot, and a `using` directive has no name.
#[test]
fn a_using_for_target_is_a_type_position_when_empty() {
    let (db, file) = make_test_db("contract C { using L for /*here*/; }");
    assert!(matches!(context_at(&db, file, "/*here*/"), Some(CompletionContextKind::Type)));
    assert_offered(&labels_at(&db, file, "/*here*/"), &["bool", "uint256"]);
}

/// `using L for T` takes a library name, so a contract or primitive is not an offer.
#[test]
fn a_using_source_offers_only_a_library() {
    let (db, file) = make_test_db(
        "library L { function inc(uint x) internal pure returns (uint) { return x; } } \
         contract C0 {} \
         contract C { using /*here*/ for uint; }",
    );
    let labels = labels_at(&db, file, "/*here*/");
    assert_offered(&labels, &["L"]);
    assert_absent(&labels, &["C0", "bool"]);
}

/// The braced form attaches functions, so it offers those and nothing type-shaped.
#[test]
fn a_using_alias_list_offers_only_functions() {
    let (db, file) = make_test_db(
        "library L { function inc(uint x) internal pure returns (uint) { return x; } } \
         contract C0 {} \
         function freeFn(uint x) pure returns (uint) { return x; } \
         contract C { using {/*here*/ } for uint; }",
    );
    let labels = labels_at(&db, file, "/*here*/");
    assert_offered(&labels, &["freeFn"]);
    assert_absent(&labels, &["C0", "bool"]);
}

/// A qualified alias resolves through the dot, where only functions may follow.
#[test]
fn a_using_alias_member_offers_functions() {
    let labels = dot_labels_at_cursor(
        "library L { function inc(uint x) internal pure returns (uint) { return x; } uint v; } \
         contract C { using {L.|} for uint; }",
    );
    assert_offered(&labels, &["inc"]);
    assert_absent(&labels, &["v"]);
}

/// A `.` trigger never falls back to plain expression completion.
#[test]
fn a_dot_trigger_does_not_fall_back_to_expression() {
    let (db, file) = make_test_db("contract C { function f(uint256 x) public { /*here*/ } }");
    assert!(trigger_context_at(&db, file, "/*here*/", ".").is_none());
}

/// A `{` trigger in a body must stay silent; it is not a braced group.
#[test]
fn a_brace_trigger_does_not_open_expression_completion_in_a_body() {
    let (db, file) = make_test_db("contract C { /*here*/ }");
    assert!(trigger_context_at(&db, file, "/*here*/", "{").is_none());
}

/// A `{` trigger inside a call's braced argument list opens its keys.
#[test]
fn a_brace_trigger_opens_named_argument_keys() {
    let (db, file) = make_test_db(GROUP_FIXTURE);
    assert!(matches!(
        trigger_context_at(&db, file, "/*empty*/", "{"),
        Some(CompletionContextKind::BracedGroup { .. })
    ));
}

/// A `,` trigger inside a braced group opens its keys, but a plain call's
/// argument list stays silent.
#[test]
fn a_comma_trigger_only_opens_braced_keys() {
    let (db, file) = make_test_db(GROUP_FIXTURE);
    assert!(matches!(
        trigger_context_at(&db, file, "/*second*/", ","),
        Some(CompletionContextKind::BracedGroup { .. })
    ));

    let (db, file) = make_test_db("contract C { function g(uint a, uint b) internal {} function f() public { g(1, /*here*/); } }");
    assert!(trigger_context_at(&db, file, "/*here*/", ",").is_none());
}
