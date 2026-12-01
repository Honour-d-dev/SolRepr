use crate::capabilities::hover::*;
use crate::hir::body_map::BodyOwnerId;
use crate::hir::tests::helper::make_test_db;
use crate::ir::def_map::DefId;
use crate::salsa::HirDb;
use crate::salsa::root_db::RootDb;

#[test]
fn struct_hover_formats_one_field_per_line() {
    let (db, file) = make_test_db("struct Position { uint256 amount; address owner; } contract C {}");
    let id = db
        .file_def_map(file)
        .defs
        .keys()
        .find_map(|def| match def {
            DefId::Struct(id) if db.struct_data(*id).name == "Position" => Some(*id),
            _ => None,
        })
        .expect("fixture declares Position");

    let hover = Hover { db: &db }.hover_struct(&id).unwrap();
    assert!(
        hover.contains("struct Position {\n    uint256 amount;\n    address owner;\n}"),
        "{hover}"
    );
}

#[test]
fn local_hover_drops_stack_and_notes_pointer_kinds() {
    let (db, file) = make_test_db(
        "struct S { uint256 a; } contract C { function f(S storage sp, function(uint256) internal fp) internal { uint256 x; } }",
    );
    let fn_id = db
        .file_def_map(file)
        .defs
        .keys()
        .find_map(|def| match def {
            DefId::Function(id) if db.function_data(*id).name == "f" => Some(*id),
            _ => None,
        })
        .expect("fixture declares f");
    let hover = Hover { db: &db };
    let fn_data = db.function_data(fn_id);
    let params = fn_data
        .parameters
        .iter()
        .map(|(_, local)| hover.format_local(local, &fn_data.syntax_store))
        .collect::<Vec<_>>();
    assert!(
        params[0].contains("### Parameter") && params[0].contains("S storage sp") && params[0].contains("*storage pointer*"),
        "{}",
        params[0]
    );
    assert!(
        params[1].contains("### Parameter")
            && params[1].contains("function(uint256) internal fp")
            && params[1].contains("*function pointer*"),
        "{}",
        params[1]
    );

    let body = db.body_map(BodyOwnerId::Function(fn_id));
    let local = body
        .locals
        .iter()
        .find(|(_, local)| local.name().is_some_and(|name| name.as_str() == "x"))
        .map(|(_, local)| local)
        .expect("fixture declares x");
    let hover_x = hover.format_local(local, &body.syntax_store);
    assert!(
        hover_x.contains("### Local Variable") && hover_x.contains("uint256 x") && !hover_x.contains("stack") && !hover_x.contains('*'),
        "{hover_x}"
    );
}

#[test]
fn constant_hover_shows_the_folded_value() {
    let (db, file) = make_test_db(
        r#"
            type Price is uint128;
            contract C {
                uint256 constant A = 1 + 2;
                uint256 constant D = A + 1;
                Price constant P = Price.wrap(5);
                bytes4 constant B = hex"01ff";
                bool constant F = true;
                bytes32 constant SLOT = keccak256("x");
            }
        "#,
    );
    let defs = db.file_def_map(file);
    let var = |name: &str| {
        defs.defs
            .keys()
            .find_map(|def| match def {
                DefId::Var(id) if db.var_data(*id).name == name => Some(*id),
                _ => None,
            })
            .unwrap_or_else(|| panic!("fixture declares {name}"))
    };
    let hover = Hover { db: &db };
    for (name, expected) in [
        ("A", "uint256 constant A = 3"),
        ("D", "uint256 constant D = 4"),
        ("P", "Price constant P = 5"),
        ("B", "bytes4 constant B = hex\"01ff\""),
        ("F", "bool constant F = true"),
        // An opaque constant has no folded value, so the initializer's
        // source text stands in.
        ("SLOT", "bytes32 constant SLOT = keccak256(\"x\")"),
    ] {
        let text = hover.hover_var(&var(name)).unwrap();
        assert!(text.contains(expected), "{name}: {text}");
    }
}

#[test]
fn enum_hover_formats_one_variant_per_line() {
    let (db, file) = make_test_db("enum Status { Pending, Active, Closed } contract C {}");
    let id = db
        .file_def_map(file)
        .defs
        .keys()
        .find_map(|def| match def {
            DefId::Enum(id) if db.enum_data(*id).name == "Status" => Some(*id),
            _ => None,
        })
        .expect("fixture declares Status");

    let hover = Hover { db: &db }.hover_enum(&id).unwrap();
    assert!(hover.contains("enum Status {\n    Pending,\n    Active,\n    Closed\n}"), "{hover}");
}

#[test]
fn contract_hover_formats_bare_and_argumented_bases() {
    let (db, file) = make_test_db("contract A {} contract B { constructor(uint256) {} } contract C is A, B(1) {}");
    let id = db
        .file_def_map(file)
        .defs
        .keys()
        .find_map(|def| match def {
            DefId::Contract(id) if db.contract_data(*id).name == "C" => Some(*id),
            _ => None,
        })
        .expect("fixture declares C");

    let hover = Hover { db: &db }.hover_contract(&id).unwrap();
    assert!(hover.contains("contract C is A, B"), "{hover}");
}

/// The same invariant for a struct-typed parameter, whose `Ty` is only ever
/// interned inside queries — the case where a memoized signature would hold a
/// low-durability handle.
#[test]
fn struct_typed_signature_after_an_unrelated_edit_reads_no_stale_type() {
    let source = "struct S { uint256 a; }\ncontract C {\n    function f(S memory s) public {}\n}\n";
    let (mut db, file) = make_test_db(source);
    let fn_id = db
        .file_def_map(file)
        .defs
        .keys()
        .find_map(|def| match def {
            DefId::Function(id) if db.function_data(*id).name == "f" => Some(*id),
            _ => None,
        })
        .expect("fixture declares f");

    let warm = db.function_signature(fn_id).expect("signature").params[0].display(&db);

    db.apply_changes(
        file.path(&db).to_path_buf(),
        vec![lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: format!("\n{source}"),
        }],
    );

    let after = db.function_signature(fn_id).expect("signature").params[0].display(&db);
    assert_eq!(after, warm, "the memoized struct type must stay readable");
}

/// The public hover path after an unrelated edit: a blank line at the top
/// shifts every offset but leaves body *content* identical, so `body` compares
/// equal and `inference`/`function_signature` answer from memos built in the
/// previous revision. Salsa asserts an interned value was interned in the
/// revision it is read in, so this pins that hover only reads valid types.
#[test]
fn hover_after_an_unrelated_edit_reads_no_stale_type() {
    use lsp_server::{Request, RequestId};
    use serde_json::json;

    let source = "contract C {\n    function f(uint256 amount) public returns (uint256) {\n        return amount;\n    }\n}\n";
    let (mut db, file) = make_test_db(source);
    let path = file.path(&db).clone();

    let hover_at = |db: &crate::salsa::Db, line: u32| {
        let response = hover(
            db,
            Request {
                id: RequestId::from(1),
                method: "textDocument/hover".to_string(),
                params: json!({
                    "textDocument": { "uri": path.to_url() },
                    "position": { "line": line, "character": 16 },
                }),
            },
        )
        .expect("hover request");
        serde_json::to_string(&response.result).expect("hover json")
    };

    // `amount` in `return amount;` sits on line 2.
    let warm_hover = hover_at(&db, 2);
    assert!(warm_hover.contains("uint256"), "{warm_hover}");

    db.apply_changes(
        path.clone(),
        vec![lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: format!("\n{source}"),
        }],
    );

    // The same symbol, one line down.
    let hovered = hover_at(&db, 3);
    assert!(hovered.contains("uint256"), "hover after the edit: {hovered}");
    assert_eq!(hovered, warm_hover, "hover must answer identically");
}

/// A variant's signature is the qualified member — `Status.Active`, the way it
/// is written in Solidity. The title already says it is a variant, so the
/// signature does not repeat it.
#[test]
fn enum_variant_hover_names_the_qualified_member() {
    let (db, file) = make_test_db("enum Status { Pending, Active } contract C {}");
    let enum_id = db
        .file_def_map(file)
        .defs
        .keys()
        .find_map(|def| match def {
            DefId::Enum(id) if db.enum_data(*id).name == "Status" => Some(*id),
            _ => None,
        })
        .expect("fixture declares Status");
    let enum_data = db.enum_data(enum_id);
    let (variant_id, _) = enum_data
        .variants
        .iter()
        .find(|(_, variant)| variant.name == "Active")
        .expect("Status has Active");

    let hover = Hover { db: &db }.format_variant(&enum_data, variant_id, file, crate::ast::NodeRange { start: 0, end: 0 });
    assert!(hover.contains("### Enum_variant"), "{hover}");
    assert!(hover.contains("Status.Active"), "{hover}");
    assert!(!hover.contains("enum variant"), "{hover}");
}

fn function_hover(source: &str, name: &str) -> String {
    let (db, file) = make_test_db(source);
    let fn_id = db
        .file_def_map(file)
        .defs
        .keys()
        .find_map(|def| match def {
            DefId::Function(id) if db.function_data(*id).name == name => Some(*id),
            _ => None,
        })
        .expect("fixture declares the function");
    Hover { db: &db }.hover_function(&fn_id).expect("hover")
}

/// The header renders in source order: visibility, mutability, `virtual`,
/// `override(…)`, then modifier invocations.
#[test]
fn function_hover_renders_header_specifiers_in_source_order() {
    let hover = function_hover(
        "interface I { function f() external; } \
         contract C { modifier onlyOwner() { _; } \
         function probe() public payable virtual override(I) onlyOwner returns (uint256) { return 1; } }",
        "probe",
    );
    assert!(
        hover.contains("function probe() public payable virtual override(I) onlyOwner returns (uint256)"),
        "{hover}"
    );
}

/// A base constructor call is a modifier invocation, so it shows up in the
/// constructor's header.
#[test]
fn constructor_hover_renders_base_constructor_calls() {
    let (db, file) = make_test_db("contract Base { constructor(uint256 seed) {} } contract C is Base { constructor() Base(1) {} }");
    let contract = db
        .file_def_map(file)
        .defs
        .keys()
        .find_map(|def| match def {
            DefId::Contract(id) if db.contract_data(*id).name == "C" => Some(*id),
            _ => None,
        })
        .expect("fixture declares C");
    let constructor = db.contract_data(contract).constructor.expect("C has a constructor");
    let hover = Hover { db: &db }.hover_function(&constructor).expect("hover");
    assert!(hover.contains("constructor()"), "{hover}");
    assert!(hover.contains("Base(1)"), "{hover}");
}

/// Modifiers carry the same `virtual`/`override` specifiers as functions.
#[test]
fn modifier_hover_renders_virtual_and_override() {
    let (db, file) = make_test_db("contract C { modifier probe() virtual { _; } }");
    let modifier = db
        .file_def_map(file)
        .defs
        .keys()
        .find_map(|def| match def {
            DefId::Modifier(id) if db.modifier_data(*id).name == "probe" => Some(*id),
            _ => None,
        })
        .expect("fixture declares probe");
    let hover = Hover { db: &db }.hover_modifier(&modifier).expect("hover");
    assert!(hover.contains("modifier probe() virtual"), "{hover}");

    let (db, file) = make_test_db("contract A { modifier probe() virtual { _; } } contract C is A { modifier probe() override { _; } }");
    let modifier = db
        .file_def_map(file)
        .defs
        .keys()
        .find_map(|def| match def {
            DefId::Modifier(id) if db.modifier_data(*id).override_specifier.is_some() => Some(*id),
            _ => None,
        })
        .expect("fixture overrides probe");
    let hover = Hover { db: &db }.hover_modifier(&modifier).expect("hover");
    assert!(hover.contains("modifier probe() override"), "{hover}");
}
