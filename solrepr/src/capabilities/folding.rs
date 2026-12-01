use anyhow::Result;
use lsp_server::{Request, Response};
use lsp_types::{FoldingRange, FoldingRangeKind, FoldingRangeParams};
use ropey::Rope;
use tree_sitter::Node;

use crate::ast::NodeRange;
use crate::ast::kinds::NodeKind;
use crate::paths::NormalizedPath;
use crate::salsa::{Db, File, RootDb};

/// `textDocument/foldingRange`.
///
/// Syntax only: the AST walk needs no names, so a file that does not parse still
/// folds — which is exactly when a fold is wanted.
pub fn folding_ranges(db: &Db, request: Request) -> Result<Response> {
    let params: FoldingRangeParams = serde_json::from_value(request.params)?;
    let path = NormalizedPath::try_from(&params.text_document.uri)?;
    let result = match db.file(&path) {
        Some(file) if !db.is_ignored_path(&path) => Some(ranges(db, file)),
        _ => None,
    };

    Ok(Response {
        id: request.id,
        result: Some(serde_json::to_value(result)?),
        error: None,
    })
}

fn ranges(db: &Db, file: File) -> Vec<FoldingRange> {
    let ast = db.ast(file);
    let rope = db.rope(file);
    let mut ranges = Vec::new();

    let root = ast.tree().root_node();
    let mut cursor = root.walk();
    for declaration in root.named_children(&mut cursor) {
        walk(declaration, &rope, &mut ranges);
    }
    ranges
}

/// One node: it either folds as a whole or is only a container to walk through.
/// Declarations fold too — a client keeps the first line visible, so the header
/// stays on screen and everything under it collapses.
fn walk(node: Node<'_>, rope: &Rope, ranges: &mut Vec<FoldingRange>) {
    match node.kind_id().into() {
        NodeKind::COMMENT => return push(node, rope, Some(FoldingRangeKind::Comment), ranges),
        NodeKind::IMPORT_DIRECTIVE => return push(node, rope, Some(FoldingRangeKind::Imports), ranges),
        NodeKind::CONTRACT_DEFINITION
        | NodeKind::INTERFACE_DEFINITION
        | NodeKind::LIBRARY_DEFINITION
        | NodeKind::STRUCT_DEFINITION
        | NodeKind::ENUM_DEFINITION
        | NodeKind::FUNCTION_DEFINITION
        | NodeKind::MODIFIER_DEFINITION
        | NodeKind::CONSTRUCTOR_DEFINITION
        | NodeKind::FALLBACK_RECEIVE_DEFINITION => push(node, rope, None, ranges),
        // A callable's own braces are the range its declaration already covers;
        // folding both would put two chevrons on one construct.
        NodeKind::BLOCK_STATEMENT if !is_callable_body(node) => push(node, rope, None, ranges),
        _ => {}
    }

    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        walk(child, rope, ranges);
    }
}

/// The braces a `function_body` wraps, i.e. `function_body > statement > block_statement`.
fn is_callable_body(block: Node<'_>) -> bool {
    block
        .parent()
        .and_then(|statement| statement.parent())
        .is_some_and(|body| body.kind_id() == NodeKind::FUNCTION_BODY)
}

fn push(node: Node<'_>, rope: &Rope, kind: Option<FoldingRangeKind>, ranges: &mut Vec<FoldingRange>) {
    let range = NodeRange::from(&node);
    // A line number is the same in every encoding, so folding never converts a
    // character offset.
    let start_line = rope.byte_to_line((range.start as usize).min(rope.len_bytes())) as u32;
    let end_line = rope.byte_to_line((range.end as usize).min(rope.len_bytes())) as u32;

    // A construct that fits on one line has nothing to hide.
    if end_line <= start_line {
        return;
    }

    ranges.push(FoldingRange {
        start_line,
        start_character: None,
        end_line,
        end_character: None,
        kind,
        collapsed_text: None,
    });
}
