use crate::ast::kinds::{FieldKind, NodeKind};
use crate::ast::{AstNode, NodeRange, StructId};
use crate::hir::body_map::LocalId;
use crate::hir::builtins::{BuiltinField, EXTERNAL_CALL_OPTIONS};
use crate::hir::exprs::Name;
use crate::hir::resolution::{Callable, Resolution};
use crate::hir::syntax_store::callee_at;
use crate::hir::types::TyKind;
use crate::ir::def_map::{DefId, TypeDefId};
use crate::salsa::{Db, HirDb};
use lsp_types::{CompletionItem as LspCompletionItem, CompletionItemKind, CompletionItemLabelDetails, InsertTextFormat};
use rustc_hash::FxHashSet;

use super::{CompletionContextKind, GroupKind};

/// What a callee denotes, as far as a key position needs to know.
enum CalleeKind {
    /// A callable — or an overload set, whose keys are the union of every
    /// candidate's parameter names.
    Callables(Vec<Callable>),
    /// `S({ … })` — a struct construction, whose keys are its fields.
    Struct(StructId),
    ExternalFnPtr,
}

// MARK: Braced groups — named arguments and call options

/// The braced group (`f({ … })` or `f{ … }()`) the cursor sits in when at a
/// key position. `None` in value positions (after `:`) or outside braced groups.
pub(super) fn braced_group(node: &AstNode, offset: u32) -> Option<CompletionContextKind> {
    let (group, kind, callee, brace) = find_braced_group(node, offset)?;
    let (at_key, insert_separator, existing) = scan_group_entries(group, node.source(), brace, offset);
    at_key.then_some(CompletionContextKind::BracedGroup {
        kind,
        callee_node: callee,
        existing,
        insert_separator,
    })
}

/// Walk from the cursor node (or an immediately adjacent `call_argument` /
/// `call_options` descendant when tree-sitter places a zero-width missing `}`
/// at `offset`) up to the enclosing braced group.
fn find_braced_group(node: &AstNode, offset: u32) -> Option<(tree_sitter::Node<'_>, GroupKind, AstNode, u32)> {
    let start = child_group_at(node.node(), offset).unwrap_or_else(|| node.node());
    let mut current = Some(start);
    while let Some(cand) = current {
        match cand.kind_id().into() {
            NodeKind::CALL_OPTIONS => {
                let brace = open_brace_before(cand, offset)?;
                return Some((cand, GroupKind::CallOptions, node.upcast(cand), brace));
            }
            // The named list is its own node: `f({a: 1})` nests `call_struct_arguments` under the call.
            NodeKind::CALL_ARGUMENT | NodeKind::CALL_STRUCT_ARGUMENTS => {
                if let Some(brace) = open_brace_before(cand, offset) {
                    let call = named_arg_call_node(cand.parent()?)?;
                    return Some((cand, GroupKind::NamedArgs, node.upcast(call), brace));
                }
            }
            NodeKind::CALL_EXPRESSION
            | NodeKind::EMIT_STATEMENT
            | NodeKind::REVERT_ARGUMENTS
            | NodeKind::MODIFIER_INVOCATION
            | NodeKind::INHERITANCE_SPECIFIER
            | NodeKind::NEW_EXPRESSION => {
                if let Some(brace) = error_brace_in(cand, offset)
                    && let Some(call) = named_arg_call_node(cand)
                {
                    return Some((cand, GroupKind::NamedArgs, node.upcast(call), brace));
                }
            }
            _ if cand.is_error() => {
                if let Some((kind, callee, brace)) = error_braced_group(cand, offset) {
                    return Some((cand, kind, node.upcast(callee), brace));
                }
            }
            _ => {}
        }
        current = cand.parent();
    }
    None
}

fn child_group_at(node: tree_sitter::Node<'_>, offset: u32) -> Option<tree_sitter::Node<'_>> {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.start_byte() as u32 <= offset && offset <= child.end_byte() as u32 {
            if matches!(
                child.kind_id().into(),
                NodeKind::CALL_ARGUMENT | NodeKind::CALL_STRUCT_ARGUMENTS | NodeKind::CALL_OPTIONS
            ) {
                return Some(child);
            }
            if let Some(found) = child_group_at(child, offset) {
                return Some(found);
            }
        }
    }
    None
}

fn error_brace_in(node: tree_sitter::Node<'_>, offset: u32) -> Option<u32> {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .filter(|c| c.is_error())
        .find_map(|err| open_brace_before(err, offset))
}

fn open_brace_before(node: tree_sitter::Node<'_>, offset: u32) -> Option<u32> {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .find(|child| child.kind() == "{" && child.start_byte() as u32 <= offset)
        .map(|brace| brace.start_byte() as u32)
}

/// When an unclosed `{` folds into an `ERROR` node, locate the last unmatched
/// `"{"` child before `offset` and the callee node immediately preceding `"("`/`"{"`.
fn error_braced_group(error: tree_sitter::Node<'_>, offset: u32) -> Option<(GroupKind, tree_sitter::Node<'_>, u32)> {
    let mut cursor = error.walk();
    let mut prev = None;
    let mut prev2 = None;
    for child in error.children(&mut cursor) {
        if child.kind_id() == NodeKind::COMMENT || child.start_byte() as u32 > offset {
            continue;
        }
        if child.kind() == "{" {
            let brace = child.start_byte() as u32;
            let candidate = if prev.is_some_and(|n: tree_sitter::Node<'_>| n.kind() == "(") {
                prev2.map(|callee| (GroupKind::NamedArgs, callee))
            } else if prev2.is_some_and(|n: tree_sitter::Node<'_>| {
                matches!(
                    n.kind(),
                    "contract" | "interface" | "library" | "function" | "modifier" | "constructor" | "struct" | "enum" | "event" | "error"
                )
            }) {
                None
            } else {
                prev.map(|callee| (GroupKind::CallOptions, callee))
            };
            if let Some((kind, callee)) = candidate
                && callee.is_named()
            {
                return Some((kind, callee, brace));
            }
        }
        if child.is_error()
            && let Some(found) = error_braced_group(child, offset)
        {
            return Some(found);
        }
        prev2 = prev;
        prev = Some(child);
    }
    None
}

fn named_arg_call_node(parent: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
    match parent.kind_id().into() {
        NodeKind::CALL_EXPRESSION
        | NodeKind::EMIT_STATEMENT
        | NodeKind::MODIFIER_INVOCATION
        | NodeKind::INHERITANCE_SPECIFIER
        | NodeKind::NEW_EXPRESSION => Some(parent),
        NodeKind::REVERT_ARGUMENTS => parent.parent(),
        _ => None,
    }
}

/// Inspect direct children of the group between `{` and `offset` to determine:
/// 1. whether `offset` is in a key position (not after `:` inside an entry),
/// 2. whether completing here should append `: $0`,
/// 3. the set of keys already written in this group.
fn scan_group_entries(group: tree_sitter::Node<'_>, source: &str, brace: u32, offset: u32) -> (bool, bool, FxHashSet<Name>) {
    let mut existing = FxHashSet::default();
    let mut at_key = true;
    let mut insert_separator = true;
    let mut cursor = group.walk();

    for child in group.children(&mut cursor) {
        let start = child.start_byte() as u32;
        let end = child.end_byte() as u32;
        if start <= brace || child.kind_id() == NodeKind::COMMENT {
            continue;
        }
        if matches!(child.kind_id().into(), NodeKind::CALL_STRUCT_ARGUMENT | NodeKind::NAMED_ARGUMENT) {
            let colon_end = child
                .children(&mut child.walk())
                .find(|c| c.kind() == ":")
                .map(|c| c.end_byte() as u32);
            if start <= offset && offset <= end {
                if colon_end.is_some_and(|colon| offset >= colon) {
                    return (false, true, existing);
                }
                insert_separator = colon_end.is_none();
            } else if end <= offset
                && let Some(name) = child.child_by_field_id(FieldKind::NAME.into())
            {
                existing.insert(source[name.byte_range()].trim().into());
            }
        } else if start < offset {
            match child.kind() {
                ":" => at_key = false,
                "," => {
                    at_key = true;
                    insert_separator = true;
                }
                _ => {}
            }
        }
    }
    (at_key, insert_separator, existing)
}

// MARK: Named-argument and call-option keys

pub(crate) fn complete_braced_group(
    db: &Db,
    container: DefId,
    kind: GroupKind,
    callee_node: &AstNode,
    existing: &FxHashSet<Name>,
    insert_separator: bool,
) -> Vec<LspCompletionItem> {
    let Some(callee) = infer_callee(db, container, callee_node) else {
        return Vec::new();
    };
    let (keys, item_kind) = match (kind, callee) {
        (GroupKind::NamedArgs, CalleeKind::Callables(callables)) => (callable_keys(db, &callables, existing), CompletionItemKind::FIELD),
        (GroupKind::NamedArgs, CalleeKind::Struct(id)) => {
            let data = db.struct_data(id);
            let keys = data
                .fields
                .iter()
                .map(|(_, field)| Key {
                    name: field.name.clone(),
                    ty: data.syntax_store.types[field.ty_ref].to_string(&data.syntax_store.types),
                    optional: false,
                })
                .collect();
            (keys, CompletionItemKind::FIELD)
        }
        (GroupKind::CallOptions, CalleeKind::Callables(callables)) => {
            let Some(options) = callables.iter().find_map(Callable::options) else {
                return Vec::new();
            };
            (option_keys(db, options), CompletionItemKind::PROPERTY)
        }
        (GroupKind::CallOptions, CalleeKind::ExternalFnPtr) => (option_keys(db, EXTERNAL_CALL_OPTIONS), CompletionItemKind::PROPERTY),
        (GroupKind::NamedArgs, CalleeKind::ExternalFnPtr) | (GroupKind::CallOptions, CalleeKind::Struct(_)) => return Vec::new(),
    };
    key_items(keys, existing, item_kind, insert_separator)
}

struct Key {
    name: Name,
    ty: String,
    optional: bool,
}

fn option_keys(db: &Db, options: &[BuiltinField]) -> Vec<Key> {
    options
        .iter()
        .map(|field| Key {
            name: Name::from(field.name()),
            ty: field.ty(db).ty().display(db),
            optional: false,
        })
        .collect()
}

/// The union of an overload set's parameter names, keeping the first type seen
/// for each name. A name is optional when some surviving overload does not take it.
fn callable_keys(db: &Db, callables: &[Callable], existing: &FxHashSet<Name>) -> Vec<Key> {
    // A callable with an unnamed parameter contributes nothing: the group cannot
    // be written for it at all. Neither does a keyless overload — it cannot make
    // every key optional, and a group of keys can never reach it.
    let declared: Vec<Box<[(LocalId, Name, String)]>> = callables
        .iter()
        .filter_map(|c| c.named_parameters(db))
        .filter(|params| !params.is_empty())
        .collect();
    let remaining: Vec<&[(LocalId, Name, String)]> = declared
        .iter()
        .map(Box::as_ref)
        .filter(|params| existing.iter().all(|written| params.iter().any(|(_, name, _)| name == written)))
        .collect();
    let remaining = if remaining.is_empty() {
        declared.iter().map(Box::as_ref).collect::<Vec<_>>()
    } else {
        remaining
    };
    let mut keys: Vec<Key> = Vec::new();
    for params in &remaining {
        for (_, name, ty) in params.iter() {
            if !keys.iter().any(|key| key.name == *name) {
                let optional = remaining.iter().any(|other| !other.iter().any(|(_, n, _)| n == name));
                keys.push(Key {
                    name: name.clone(),
                    ty: ty.clone(),
                    optional,
                });
            }
        }
    }
    keys
}

/// One item per key, skipping the ones already written. Optional keys are
/// marked with a leading `?` in the label and sort after required keys, ordered
/// alphabetically by bare name within each group.
fn key_items(keys: Vec<Key>, existing: &FxHashSet<Name>, kind: CompletionItemKind, insert_separator: bool) -> Vec<LspCompletionItem> {
    keys.into_iter()
        .filter(|key| !existing.contains(&key.name))
        .map(|key| LspCompletionItem {
            label: if key.optional {
                format!("?{}", key.name)
            } else {
                key.name.to_string()
            },
            kind: Some(kind),
            label_details: Some(CompletionItemLabelDetails {
                detail: None,
                description: Some(key.ty),
            }),
            sort_text: Some(format!("{}{}", if key.optional { "1_" } else { "0_" }, key.name)),
            filter_text: Some(key.name.to_string()),
            insert_text: Some(if insert_separator {
                format!("{}: $0", key.name)
            } else {
                key.name.to_string()
            }),
            insert_text_format: Some(InsertTextFormat::SNIPPET),
            ..Default::default()
        })
        .collect()
}

/// What the callee denotes, read from the inference table.
///
/// The call itself has no resolution while its argument list is incomplete, so
/// this reads the *callee's* resolution — the call is only its remapped range.
/// `None` when the callee has no recorded resolution: an unresolved name, or a
/// value of function type, whose parameter names are not knowable.
fn infer_callee(db: &Db, container: DefId, callee_node: &AstNode) -> Option<CalleeKind> {
    let range = NodeRange::from(&callee_node.node());
    let id = callee_at(db, container, range)?;
    let inference = db.inference(container);
    if let Some(resolution) = inference.expr_resolution(id) {
        match resolution {
            Resolution::Callable(callable) => {
                return Some(CalleeKind::Callables(vec![*callable]));
            }
            Resolution::Callables(callables) => {
                return Some(CalleeKind::Callables(callables.to_vec()));
            }
            Resolution::Type(ty) => match ty.peel_loc(db).kind(db) {
                TyKind::TypeDef(TypeDefId::Struct(id)) => return Some(CalleeKind::Struct(id)),
                TyKind::TypeDef(TypeDefId::Contract(id))
                    if matches!(
                        callee_node.node().kind_id().into(),
                        NodeKind::MODIFIER_INVOCATION | NodeKind::INHERITANCE_SPECIFIER
                    ) =>
                {
                    return Some(CalleeKind::Callables(vec![Callable::new_constructor(id)]));
                }
                _ => {}
            },
            _ => {}
        }
    }
    // An external pointer is an option host — `Fn::options` answers exactly that.
    matches!(
        inference.expr_ty(id).kind(db),
        TyKind::FnPtr(sig) if sig.options().is_some()
    )
    .then_some(CalleeKind::ExternalFnPtr)
}
