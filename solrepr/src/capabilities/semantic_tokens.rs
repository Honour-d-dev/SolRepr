//! Semantic tokens: a tree walk that colours every node, with identifiers upgraded by the semantic map.

use anyhow::Result;
use lsp_server::{Request, Response};
use lsp_types::{
    SemanticToken, SemanticTokenModifier, SemanticTokenType, SemanticTokens, SemanticTokensFullOptions, SemanticTokensLegend,
    SemanticTokensOptions, SemanticTokensParams, SemanticTokensResult, SemanticTokensServerCapabilities, WorkDoneProgressOptions,
};
use rustc_hash::FxHashMap;
use tree_sitter::Node;
use triomphe::Arc;

use crate::ast::NodeRange;
use crate::ast::kinds::NodeKind;
use crate::capabilities::references::KEYWORDS;
use crate::hir::body_map::{BodyOwnerId, LocalId};
use crate::hir::item_data::SemanticId;
use crate::hir::resolution::{Callable, Resolution};
use crate::hir::syntax_store::{SyntaxStore, with_stores};
use crate::hir::types::{CallKind, TyKind, Type, VariableKind};
use crate::ir::def_map::{DefId, TypeDefId};
use crate::paths::NormalizedPath;
use crate::salsa::{Db, File, HirDb};

/// The token kinds we emit; the discriminant is the index into the legend.
#[repr(u32)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TokenKind {
    Type = 0,
    Contract,
    Library,
    Interface,
    Struct,
    Enum,
    EnumMember,
    Namespace,
    Parameter,
    Variable,
    Property,
    Function,
    Method,
    Event,
    Modifier,
    Keyword,
    Comment,
    String,
    Number,
    Operator,
    /// Outside the LSP vocabulary; the extension maps it to `entity.name.type.error`.
    Error,
    /// Outside the LSP vocabulary; the extension maps it to `entity.name.function`.
    Builtin,
    /// Outside the LSP vocabulary, and never `type`: the palette groups primitives with keywords.
    Udvt,
}

impl TokenKind {
    fn legend() -> SemanticTokensLegend {
        SemanticTokensLegend {
            token_types: legend_entries().into_iter().map(|(_, token_type)| token_type).collect(),
            token_modifiers: vec![SemanticTokenModifier::READONLY],
        }
    }
}

/// The legend in discriminant order: entry `n` has to be `TokenKind` `n`.
fn legend_entries() -> [(TokenKind, SemanticTokenType); 23] {
    [
        (TokenKind::Type, SemanticTokenType::TYPE),
        (TokenKind::Contract, SemanticTokenType::CLASS),
        (TokenKind::Library, SemanticTokenType::from("library")),
        (TokenKind::Interface, SemanticTokenType::INTERFACE),
        (TokenKind::Struct, SemanticTokenType::STRUCT),
        (TokenKind::Enum, SemanticTokenType::ENUM),
        (TokenKind::EnumMember, SemanticTokenType::ENUM_MEMBER),
        (TokenKind::Namespace, SemanticTokenType::NAMESPACE),
        (TokenKind::Parameter, SemanticTokenType::PARAMETER),
        (TokenKind::Variable, SemanticTokenType::VARIABLE),
        (TokenKind::Property, SemanticTokenType::PROPERTY),
        (TokenKind::Function, SemanticTokenType::FUNCTION),
        (TokenKind::Method, SemanticTokenType::METHOD),
        (TokenKind::Event, SemanticTokenType::EVENT),
        (TokenKind::Modifier, SemanticTokenType::MODIFIER),
        (TokenKind::Keyword, SemanticTokenType::KEYWORD),
        (TokenKind::Comment, SemanticTokenType::COMMENT),
        (TokenKind::String, SemanticTokenType::STRING),
        (TokenKind::Number, SemanticTokenType::NUMBER),
        (TokenKind::Operator, SemanticTokenType::OPERATOR),
        (TokenKind::Error, SemanticTokenType::from("error")),
        (TokenKind::Builtin, SemanticTokenType::from("builtin")),
        (TokenKind::Udvt, SemanticTokenType::from("udvt")),
    ]
}

/// The one modifier we emit. `declaration` is absent, so a name and its uses match.
const READONLY: u32 = 1 << 0;

/// Operator spellings worth a token; punctuation is left to the client's theme.
const OPERATORS: &[&str] = &[
    "+", "-", "*", "/", "%", "**", "==", "!=", "<", ">", "<=", ">=", "&&", "||", "!", "~", "&", "|", "^", "<<", ">>", "=", "+=", "-=",
    "*=", "/=", "%=", "**=", "&=", "|=", "^=", "<<=", ">>=", "++", "--", "?",
];

/// One token before delta encoding: an absolute byte range and its meaning.
#[derive(Clone, Copy, PartialEq, Eq)]
struct RawToken {
    range: NodeRange,
    kind: TokenKind,
    modifiers: u32,
}

/// `textDocument/semanticTokens/full`.
pub fn semantic_tokens(db: &Db, request: Request) -> Result<Response> {
    let params: SemanticTokensParams = serde_json::from_value(request.params)?;
    let path = NormalizedPath::try_from(&params.text_document.uri)?;
    let result = match db.file(&path) {
        Some(file) if !db.is_ignored_path(&path) => Some(SemanticTokensResult::Tokens(SemanticTokens {
            result_id: None,
            data: encoded(db, file).to_vec(),
        })),
        _ => None,
    };

    Ok(Response {
        id: request.id,
        result: Some(serde_json::to_value(result)?),
        error: None,
    })
}

pub(crate) fn capabilities() -> SemanticTokensServerCapabilities {
    SemanticTokensServerCapabilities::SemanticTokensOptions(SemanticTokensOptions {
        legend: TokenKind::legend(),
        full: Some(SemanticTokensFullOptions::Bool(true)),
        range: None,
        work_done_progress_options: WorkDoneProgressOptions::default(),
    })
}

/// The file's tokens, in document order; a pure function of the file, so a re-request costs nothing.
#[salsa::tracked]
fn tokens(db: &dyn HirDb, file: File) -> Arc<[RawToken]> {
    let index = semantic_index(db, file);
    let ast = db.ast(file);
    let mut out = Vec::new();
    walk(ast.tree().root_node(), ast.source(), &index, &mut out);
    Arc::from(out)
}

/// Every identifier the analysis classified, keyed by its range.
fn semantic_index(db: &dyn HirDb, file: File) -> FxHashMap<NodeRange, (TokenKind, u32)> {
    let mut index = FxHashMap::default();
    let analysis = db.root_def_map_analysis(file.root(db));
    let mut defs = analysis.data.file_defs(file);
    // `file_defs` omits import directives, so their names need this extra pass.
    defs.extend(
        db.file_def_map(file)
            .defs
            .keys()
            .copied()
            .filter(|def| matches!(def, DefId::Import(_)) && def.file() == file),
    );
    for def in defs {
        // @NOTE safe: only called inside a tracked fn; see capabilities/diagnostics
        db.unwind_if_revision_cancelled();
        with_stores(db, def, |store, map| {
            let inference = db.inference(def);
            for (&range, &id) in &map.range_to_semantic {
                if let Some(entry) = classify(db, def, store, &inference, id) {
                    index.insert(range, entry);
                }
            }
        });
    }
    index
}

fn classify(
    db: &dyn HirDb,
    def: DefId,
    store: &SyntaxStore,
    inference: &crate::hir::inference::Inference,
    id: SemanticId,
) -> Option<(TokenKind, u32)> {
    match id {
        // The declaration's own name is lowered as an expression, so the store names it.
        SemanticId::Expr(expr) if store.name == Some(expr) => Some((def_token(def), var_modifiers(db, def))),
        SemanticId::Expr(expr) => expr_token(db, inference, expr),
        SemanticId::Local(local) => Some((local_token(local_kind(db, def, local)), 0)),
        SemanticId::Field(_) => Some((TokenKind::Property, 0)),
        SemanticId::Variant(_) => Some((TokenKind::EnumMember, 0)),
        SemanticId::Type(ty_ref) => Some((type_token(db, inference.ty(ty_ref)), 0)),
    }
}

/// `constant` and `immutable` are written once, so they carry `readonly`.
fn var_modifiers(db: &dyn HirDb, def: DefId) -> u32 {
    match def {
        DefId::Var(id) if matches!(db.var_data(id).kind, VariableKind::Const | VariableKind::Immutable) => READONLY,
        _ => 0,
    }
}

fn local_kind(db: &dyn HirDb, def: DefId, local: LocalId) -> Option<VariableKind> {
    match def {
        DefId::Function(id) => Some(db.body_map(BodyOwnerId::Function(id)).locals[local].kind()),
        DefId::Modifier(id) => Some(db.body_map(BodyOwnerId::Modifier(id)).locals[local].kind()),
        _ => None,
    }
}

fn local_token(kind: Option<VariableKind>) -> TokenKind {
    match kind {
        Some(VariableKind::Parameter) => TokenKind::Parameter,
        _ => TokenKind::Variable,
    }
}

fn expr_token(db: &dyn HirDb, inference: &crate::hir::inference::Inference, expr: crate::hir::exprs::ExprId) -> Option<(TokenKind, u32)> {
    let kind = match inference.expr_resolution(expr)? {
        Resolution::Callable(callable) => callable_token(callable),
        Resolution::Callables(_) => TokenKind::Function,
        Resolution::Local(local) => local_token(local_kind(db, local.owner, local.id)),
        Resolution::Var(def) => return Some((TokenKind::Property, var_modifiers(db, *def))),
        Resolution::Field(_) => TokenKind::Property,
        Resolution::Variant(_) => TokenKind::EnumMember,
        Resolution::Type(ty) | Resolution::MetaType(ty) => type_token(db, *ty),
        Resolution::Module(_) => TokenKind::Namespace,
        // `msg`, `block`, `tx`, `abi` — the magic globals.
        Resolution::Builtin(_) => TokenKind::Builtin,
        Resolution::This(_) | Resolution::Super(_) => TokenKind::Keyword,
        Resolution::Literal(_) => TokenKind::Number,
    };
    Some((kind, 0))
}

fn callable_token(callable: &Callable) -> TokenKind {
    match callable.def() {
        Some(DefId::Modifier(_)) => TokenKind::Modifier,
        Some(DefId::Event(_)) => TokenKind::Event,
        Some(DefId::Var(_)) => TokenKind::Property,
        Some(DefId::Error(_)) => TokenKind::Error,
        // Reached through a receiver — `token.transfer(…)` — so a theme colours it apart.
        _ if !matches!(callable.kind(), CallKind::Direct) => TokenKind::Method,
        _ => TokenKind::Function,
    }
}

fn type_token(db: &dyn HirDb, ty: Type) -> TokenKind {
    match ty.peel_loc(db).kind(db) {
        TyKind::TypeDef(TypeDefId::Contract(_)) => TokenKind::Contract,
        TyKind::TypeDef(TypeDefId::Library(_)) => TokenKind::Library,
        TyKind::TypeDef(TypeDefId::Interface(_)) => TokenKind::Interface,
        TyKind::TypeDef(TypeDefId::Struct(_)) => TokenKind::Struct,
        TyKind::TypeDef(TypeDefId::Enum(_)) => TokenKind::Enum,
        TyKind::TypeDef(TypeDefId::Udvt(_)) => TokenKind::Udvt,
        TyKind::Module(_) => TokenKind::Namespace,
        TyKind::Builtin(_) => TokenKind::Builtin,
        _ => TokenKind::Type,
    }
}

/// A declaration's own name, coloured by what it declares.
fn def_token(def: DefId) -> TokenKind {
    match def {
        DefId::Contract(_) => TokenKind::Contract,
        DefId::Library(_) => TokenKind::Library,
        DefId::Interface(_) => TokenKind::Interface,
        DefId::Struct(_) => TokenKind::Struct,
        DefId::Enum(_) => TokenKind::Enum,
        DefId::Function(_) => TokenKind::Function,
        DefId::Modifier(_) => TokenKind::Modifier,
        DefId::Event(_) => TokenKind::Event,
        // An error and a UDVT have no standard type; sharing `type` would colour them like `uint256`.
        DefId::Error(_) => TokenKind::Error,
        DefId::Udvt(_) => TokenKind::Udvt,
        DefId::Var(_) => TokenKind::Property,
        DefId::File(_) | DefId::Import(_) => TokenKind::Namespace,
        DefId::Using(_) => TokenKind::Keyword,
    }
}

/// A token owns its bytes, so the walk stops at one.
fn walk(node: Node<'_>, source: &str, index: &FxHashMap<NodeRange, (TokenKind, u32)>, out: &mut Vec<RawToken>) {
    if let Some((kind, modifiers)) = node_token(node, source, index) {
        out.push(RawToken {
            range: NodeRange::from(&node),
            kind,
            modifiers,
        });
        return;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        walk(child, source, index, out);
    }
}

fn node_token(node: Node<'_>, source: &str, index: &FxHashMap<NodeRange, (TokenKind, u32)>) -> Option<(TokenKind, u32)> {
    match node.kind_id().into() {
        NodeKind::COMMENT => return Some((TokenKind::Comment, 0)),
        NodeKind::STRING_LITERAL | NodeKind::STRING | NodeKind::UNICODE_STRING_LITERAL | NodeKind::HEX_STRING_LITERAL => {
            return Some((TokenKind::String, 0));
        }
        NodeKind::PRIMITIVE_TYPE => return Some((TokenKind::Type, 0)),
        NodeKind::NUMBER_LITERAL => return Some((TokenKind::Number, 0)),
        // `enum_value` is a name the grammar aliases rather than an `identifier`.
        NodeKind::IDENTIFIER | NodeKind::ENUM_VALUE => {
            return Some(index.get(&NodeRange::from(&node)).copied().unwrap_or_else(|| {
                // An unresolved name keeps its group: a type position must not repaint as `variable`.
                match node.parent().map(|parent| NodeKind::from(parent.kind_id())) {
                    // `udvt` is "a user-defined type, by name", so it lands in the type group.
                    Some(NodeKind::USER_DEFINED_TYPE | NodeKind::IMPORT_DIRECTIVE) => (TokenKind::Udvt, 0),
                    _ => (TokenKind::Variable, 0),
                }
            }));
        }
        _ => {}
    }
    // The Yul kinds have no `NodeKind` constant.
    match node.kind() {
        "yul_string_literal" => return Some((TokenKind::String, 0)),
        "yul_decimal_number" | "yul_hex_number" => return Some((TokenKind::Number, 0)),
        "yul_identifier" => {
            return Some(index.get(&NodeRange::from(&node)).copied().unwrap_or((TokenKind::Variable, 0)));
        }
        _ => {}
    }
    if node.is_named() {
        return None;
    }
    let text = &source[node.byte_range()];
    if KEYWORDS.contains(&text) || text == "true" || text == "false" {
        return Some((TokenKind::Keyword, 0));
    }
    OPERATORS.contains(&text).then_some((TokenKind::Operator, 0))
}

/// Delta-encodes the tokens in the negotiated encoding, which is fixed at `initialize`.
#[salsa::tracked]
fn encoded(db: &dyn HirDb, file: File) -> Arc<[SemanticToken]> {
    let rope = file.text(db);
    let encoding = db.encoding();
    let mut out = Vec::new();
    let (mut prev_line, mut prev_start) = (0, 0);
    for token in tokens(db, file).iter() {
        let start = encoding.position_of(&rope, token.range.start as usize);
        let end = encoding.position_of(&rope, token.range.end as usize);
        // A semantic token cannot span lines, and a name never does.
        if start.line != end.line {
            continue;
        }
        let delta_line = start.line - prev_line;
        let delta_start = if delta_line == 0 {
            start.character.saturating_sub(prev_start)
        } else {
            start.character
        };
        out.push(SemanticToken {
            delta_line,
            delta_start,
            length: end.character.saturating_sub(start.character),
            token_type: token.kind as u32,
            token_modifiers_bitset: token.modifiers,
        });
        prev_line = start.line;
        prev_start = start.character;
    }
    Arc::from(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hir::tests::helper::make_test_db;
    use crate::salsa::RootDb;

    /// Every token, as `(spelled text, kind, modifier bits)`.
    fn labelled(db: &Db, file: File) -> Vec<(String, TokenKind, u32)> {
        let ast = db.ast(file);
        let source = ast.source();
        tokens(db, file)
            .iter()
            .map(|token| {
                (
                    source[token.range.start as usize..token.range.end as usize].to_string(),
                    token.kind,
                    token.modifiers,
                )
            })
            .collect()
    }

    fn kinds_of(tokens: &[(String, TokenKind, u32)], text: &str) -> Vec<TokenKind> {
        tokens
            .iter()
            .filter(|(spelling, _, _)| spelling == text)
            .map(|(_, kind, _)| *kind)
            .collect()
    }

    /// The legend's order is a session-wide contract, so every discriminant must be its position.
    #[test]
    fn the_legend_matches_the_token_kinds() {
        let legend = TokenKind::legend();
        let entries = legend_entries();
        assert_eq!(legend.token_types.len(), entries.len());
        for (index, (kind, token_type)) in entries.iter().enumerate() {
            assert_eq!(*kind as usize, index, "{kind:?} is legend entry {index}");
            assert_eq!(legend.token_types[index], *token_type);
        }
        assert_eq!(legend.token_modifiers, vec![SemanticTokenModifier::READONLY]);
    }

    /// The case no grammar can colour: three `balance` spellings, two meanings.
    #[test]
    fn a_shadowed_parameter_and_its_uses_are_parameters() {
        let (db, file) = make_test_db(
            r#"
            contract Vault {
                uint256 balance;
                function withdraw(uint256 balance) external {
                    uint256 fee = balance / 100;
                }
            }
            "#,
        );
        let tokens = labelled(&db, file);
        assert_eq!(
            kinds_of(&tokens, "balance"),
            vec![TokenKind::Property, TokenKind::Parameter, TokenKind::Parameter],
            "the state variable, the parameter, and the parameter's use site"
        );
        assert_eq!(kinds_of(&tokens, "fee"), vec![TokenKind::Variable]);
        assert_eq!(kinds_of(&tokens, "withdraw"), vec![TokenKind::Function]);
        assert_eq!(kinds_of(&tokens, "Vault"), vec![TokenKind::Contract]);
    }

    #[test]
    fn a_nested_type_is_a_struct_not_a_class() {
        let (db, file) = make_test_db(
            r#"
            library Lib { struct S { uint256 a; } }
            contract C { function g(Lib.S memory s) external {} }
            "#,
        );
        let tokens = labelled(&db, file);
        assert_eq!(kinds_of(&tokens, "Lib"), vec![TokenKind::Library, TokenKind::Library]);
        // The declaration and the `Lib.S` reference are both the same struct.
        assert_eq!(kinds_of(&tokens, "S"), vec![TokenKind::Struct, TokenKind::Struct]);
        assert_eq!(kinds_of(&tokens, "a"), vec![TokenKind::Property]);
    }

    /// Completeness: a file is coloured without a grammar, so the lexical kinds are tokens too.
    #[test]
    fn lexical_kinds_are_tokens() {
        let (db, file) = make_test_db(
            r#"
            /// doc
            contract C {
                uint256 public x = 1 + 2;
                function f() external { /* note */ x++; }
            }
            "#,
        );
        let tokens = labelled(&db, file);
        assert_eq!(kinds_of(&tokens, "contract"), vec![TokenKind::Keyword]);
        assert_eq!(kinds_of(&tokens, "public"), vec![TokenKind::Keyword]);
        assert_eq!(kinds_of(&tokens, "uint256"), vec![TokenKind::Type]);
        assert_eq!(kinds_of(&tokens, "+"), vec![TokenKind::Operator]);
        assert_eq!(kinds_of(&tokens, "++"), vec![TokenKind::Operator]);
        assert_eq!(kinds_of(&tokens, "1"), vec![TokenKind::Number]);
        assert!(kinds_of(&tokens, "/// doc").contains(&TokenKind::Comment));
        assert!(kinds_of(&tokens, "/* note */").contains(&TokenKind::Comment));
    }

    /// An unresolved name still gets a token, so a file is never half-plain.
    #[test]
    fn an_unresolved_name_falls_back_to_a_variable() {
        let (db, file) = make_test_db("contract C { function f() external { unknown; } }");
        let tokens = labelled(&db, file);
        assert_eq!(kinds_of(&tokens, "unknown"), vec![TokenKind::Variable]);
    }

    /// The encoding is delta-based, so decoding must land on the raw ranges.
    #[test]
    fn the_encoding_round_trips_to_the_same_ranges() {
        let (db, file) = make_test_db("contract C { uint256 x; function f() external { x; } }");
        let data = encoded(&db, file);
        let raw = tokens(&db, file);
        assert!(!raw.is_empty());
        assert_eq!(data.len(), raw.len(), "no token is dropped");

        let rope = file.text(&db);
        let encoding = db.encoding();
        let (mut line, mut start) = (0, 0);
        for (token, raw) in data.iter().zip(raw.iter()) {
            if token.delta_line == 0 {
                start += token.delta_start;
            } else {
                line += token.delta_line;
                start = token.delta_start;
            }
            let expected = encoding.position_of(&rope, raw.range.start as usize);
            assert_eq!((line, start), (expected.line, expected.character));
            assert_eq!(token.token_type, raw.kind as u32);
        }
    }

    /// `constant` and `immutable` carry `readonly`, so a theme can colour them apart.
    #[test]
    fn constant_and_immutable_variables_are_readonly() {
        let (db, file) = make_test_db(
            r#"
            contract C {
                uint256 mutable_;
                uint256 constant LIMIT = 1;
                uint256 immutable owner_;
                function f() external { uint256 local = LIMIT; mutable_ = local; }
            }
            "#,
        );
        let tokens = labelled(&db, file);
        let modifiers_of = |text: &str| -> Vec<u32> {
            tokens
                .iter()
                .filter(|(spelling, _, _)| spelling == text)
                .map(|(_, _, bits)| *bits)
                .collect()
        };

        // A state variable is a property; only its declaration carries `readonly`.
        assert!(modifiers_of("mutable_").iter().all(|bits| bits & READONLY == 0));
        assert!(modifiers_of("LIMIT").iter().all(|bits| bits & READONLY != 0));
        assert!(modifiers_of("owner_").iter().all(|bits| bits & READONLY != 0));
        // A local is a variable and is never readonly.
        assert!(modifiers_of("local").iter().all(|bits| bits & READONLY == 0));
        assert_eq!(
            kinds_of(&tokens, "local"),
            vec![TokenKind::Variable; 2],
            "the declaration and its use"
        );
    }

    /// The magic globals are neither a namespace nor a type; sharing either reads as a declaration.
    #[test]
    fn the_magic_globals_are_builtins() {
        let (db, file) = make_test_db("contract C { function f() external { uint256 v = msg.value + block.number; } }");
        let tokens = labelled(&db, file);
        assert_eq!(kinds_of(&tokens, "msg"), vec![TokenKind::Builtin]);
        assert_eq!(kinds_of(&tokens, "block"), vec![TokenKind::Builtin]);
        assert_eq!(kinds_of(&tokens, "value"), vec![TokenKind::Property]);
        assert_eq!(kinds_of(&tokens, "number"), vec![TokenKind::Property]);
    }

    /// A UDVT must not share `type`: the palette groups primitives with keywords.
    #[test]
    fn a_user_defined_value_type_is_not_a_primitive() {
        let (db, file) = make_test_db("type Price is uint128; contract C { Price p; }");
        let tokens = labelled(&db, file);
        assert_eq!(kinds_of(&tokens, "Price"), vec![TokenKind::Udvt; 2], "the declaration and its use");
        assert_eq!(kinds_of(&tokens, "uint128"), vec![TokenKind::Type]);
    }

    /// An import directive is not a declaration, so `file_defs` omits it; its names need this pass.
    #[test]
    fn imported_names_are_coloured_where_they_are_imported() {
        let root = camino::Utf8PathBuf::from_path_buf(std::env::temp_dir().join("token_import_tests")).expect("utf8");
        let files = [
            ("src/Base.sol", "contract Base {} struct Other { uint256 a; }"),
            (
                "src/Main.sol",
                "import {Base, Other} from \"./Base.sol\";
import * as M from \"./Base.sol\";
contract D is Base { Other o; M.Base b; }",
            ),
        ];
        let db = Db::new(crate::workspace::WorkspaceWithFiles {
            ignored_roots: Vec::new(),
            packages: vec![crate::workspace::Package {
                root: crate::paths::NormalizedPath::new(root.clone()),
                remappings: Vec::new(),
            }],
            roots: vec![crate::workspace::RootWithFiles {
                path: crate::paths::NormalizedPath::new(root.clone()),
                package_id: crate::workspace::PackageId(crate::paths::NormalizedPath::new(root.clone())),
                is_dependency: false,
                files: files
                    .iter()
                    .map(|(path, text)| crate::workspace::LoadedFile {
                        path: crate::paths::NormalizedPath::new(root.join(path)),
                        text: Some(ropey::Rope::from_str(text)),
                    })
                    .collect(),
            }],
        });
        let main = db
            .file(crate::paths::NormalizedPath::new(root.join("src/Main.sol")))
            .expect("Main.sol");
        let tokens = labelled(&db, main);

        // The named import, the `is` clause and `M.Base` all name the contract.
        assert_eq!(kinds_of(&tokens, "Base"), vec![TokenKind::Contract; 3]);
        assert_eq!(kinds_of(&tokens, "Other"), vec![TokenKind::Struct, TokenKind::Struct]);
        assert_eq!(kinds_of(&tokens, "M"), vec![TokenKind::Namespace, TokenKind::Namespace]);
        assert_eq!(kinds_of(&tokens, "D"), vec![TokenKind::Contract]);
    }

    /// The grammar names an enum value `enum_value`, so that kind must reach the map.
    #[test]
    fn an_enum_variant_is_an_enum_member() {
        let (db, file) = make_test_db("enum E { A, B } contract C { E e = E.A; }");
        let tokens = labelled(&db, file);
        assert_eq!(
            kinds_of(&tokens, "A"),
            vec![TokenKind::EnumMember, TokenKind::EnumMember],
            "the declaration and the `E.A` use"
        );
        assert_eq!(kinds_of(&tokens, "B"), vec![TokenKind::EnumMember]);
        assert_eq!(kinds_of(&tokens, "E"), vec![TokenKind::Enum; 3]);
    }
}
