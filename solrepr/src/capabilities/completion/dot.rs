use crate::ast::kinds::{FieldKind, NodeKind};
use crate::ast::{AstNode, NodeRange};
use crate::hir::item_data::SemanticId;
use crate::hir::resolution::Resolution;
use crate::hir::resolver::Resolver;
use crate::hir::syntax_store::semantic_at;
use crate::hir::types::{Ty, TyKind};
use crate::ir::def_map::DefId;
use crate::salsa::hir_db::{container_at, def_name};
use crate::salsa::{Db, HirDb};
use lsp_types::{CompletionItem as LspCompletionItem, CompletionItemKind, CompletionItemLabelDetails, InsertTextFormat};

use super::CompletionFilter;
use super::items::{callable_label_and_insert, completion_kind_for_def, documentation_for_def, label_details_for_def};

// MARK: Dot completions
pub(crate) fn complete_dot(
    db: &Db,
    resolver: &Resolver,
    container: DefId,
    receiver: NodeRange,
    filter: CompletionFilter,
) -> Vec<LspCompletionItem> {
    let Some(receiver) = infer_receiver(db, container, receiver) else {
        return Vec::new();
    };
    resolver
        .members_of(receiver)
        .into_values()
        .flat_map(|result| result.completion_resolutions())
        .filter(|member| filter.accepts_member(db, member))
        .filter_map(|member| completion_item_for_resolution(db, member))
        .map(|mut item| {
            item.sort_text = Some(format!("1_{}", item.label));
            item
        })
        .collect()
}

fn valid_member_expr(node: &tree_sitter::Node) -> bool {
    node.kind_id() == NodeKind::INCOMPLETE_MEMBER_EXPRESSION || node.kind_id() == NodeKind::MEMBER_EXPRESSION
}

fn find_missing_member_property<'a>(node: tree_sitter::Node<'a>) -> Option<tree_sitter::Node<'a>> {
    if node.kind_id() == NodeKind::MISSING_MEMBER_PROPERTY || (node.kind_id() == NodeKind::IDENTIFIER && node.is_missing()) {
        return Some(node);
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if let Some(property) = find_missing_member_property(child) {
            return Some(property);
        }
    }
    None
}

/// The receiver a dot completes on.
///
/// A member expression names its receiver in an `object` field. A type path still
/// being written does not: `Lib.` is an error beside the completed prefix when
/// nothing follows it, and a perfectly valid two-segment type when a name does —
/// so the shape differs per slot and per what the user has typed so far. The one
/// thing every shape shares is the dot immediately before the cursor, so the
/// fallback reads the segment from the text.
pub(super) fn extract_receiver(node: &AstNode, offset: u32) -> Option<NodeRange> {
    let current = node.node();
    // A string or comment holds no expression, so no dot inside one is a member
    // access — `import "./Dep.|"` is a path separator, not a receiver.
    if matches!(
        current.kind_id().into(),
        NodeKind::STRING_LITERAL | NodeKind::HEX_STRING_LITERAL | NodeKind::COMMENT
    ) || current.kind() == "string"
    {
        return None;
    }

    let member = find_missing_member_property(current)
        .and_then(|property| property.parent())
        .filter(valid_member_expr)
        .or_else(|| valid_member_expr(&current).then_some(current))
        .or_else(|| current.parent().filter(valid_member_expr));

    if let Some(receiver) = member.and_then(|member| member.child_by_field_id(FieldKind::OBJECT.into())) {
        return Some(NodeRange::from(&receiver));
    }
    written_segment(node.ast().source(), offset)
}

/// The identifier before the dot at the cursor — `Lib.S.|` addresses `S`, whose
/// own type reference carries the members wanted.
fn written_segment(source: &str, offset: u32) -> Option<NodeRange> {
    let bytes = source.as_bytes();
    let mut cursor = (offset as usize).min(bytes.len());
    while cursor > 0 && is_ident_byte(bytes[cursor - 1]) {
        cursor -= 1;
    }
    let dot = cursor.checked_sub(1)?;
    if bytes.get(dot) != Some(&b'.') {
        return None;
    }
    let mut start = dot;
    while start > 0 && is_ident_byte(bytes[start - 1]) {
        start -= 1;
    }
    (start < dot && !bytes[start].is_ascii_digit()).then_some(NodeRange {
        start: start as u32,
        end: dot as u32,
    })
}

fn is_ident_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$'
}

/// Resolve and infer the receiver for dot completion.
fn infer_receiver(db: &Db, container: DefId, range: NodeRange) -> Option<Ty> {
    // At a cursor boundary the cursor node can be the declaration itself, which
    // is outside its own container chain; the receiver's last byte names the
    // container that actually lowered it.
    let owner = container_at(db, container.file(), range.end.saturating_sub(1)).unwrap_or(container);
    let inference = db.inference(owner);
    let id = semantic_at(db, owner, range)?;
    Some(match id {
        SemanticId::Type(ty_ref_id) => Ty::new(db, TyKind::Type(inference.ty(ty_ref_id))),
        _ => inference.sem_ty(id),
    })
}

fn completion_item_for_resolution(db: &Db, resolution: Resolution) -> Option<LspCompletionItem> {
    match resolution {
        // A public state-variable getter — present it as a zero-argument
        // method call.
        Resolution::Callable(callable) if callable.is_getter() => {
            let DefId::Var(id) = callable.def()? else {
                return None;
            };
            let name = db.var_data(id).name.to_string();
            Some(LspCompletionItem {
                label: format!("{name}()"),
                kind: Some(CompletionItemKind::METHOD),
                label_details: Some(CompletionItemLabelDetails {
                    detail: None,
                    description: Some("getter".to_string()),
                }),
                filter_text: Some(name.clone()),
                insert_text: Some(format!("{name}()")),
                ..Default::default()
            })
        }
        Resolution::Callable(callable) => {
            if let Some(def) = callable.def() {
                let name = match def {
                    DefId::Function(id) => db.function_data(id).name.to_string(),
                    DefId::Modifier(id) => db.modifier_data(id).name.to_string(),
                    _ => return None,
                };
                let bound = callable.bound() as usize;
                let (label, insert_text) = callable_label_and_insert(db, &def, &name, bound);
                return Some(LspCompletionItem {
                    label,
                    kind: Some(CompletionItemKind::METHOD),
                    label_details: label_details_for_def(db, &def, bound),
                    documentation: documentation_for_def(db, &def),
                    filter_text: Some(name),
                    insert_text: Some(insert_text),
                    insert_text_format: Some(InsertTextFormat::SNIPPET),
                    ..Default::default()
                });
            }
            let builtin = callable.builtin()?;
            let sig = builtin.call_sig(db);
            let params = sig.params.iter().map(|ty| ty.display(db)).collect::<Vec<_>>().join(", ");
            let ret = match sig.returns.as_ref() {
                [] => String::new(),
                [single] => format!(" returns {}", single.display(db)),
                many => format!(" returns ({})", many.iter().map(|ty| ty.display(db)).collect::<Vec<_>>().join(", ")),
            };
            let label = if sig.params.is_empty() {
                format!("{}()", builtin.name())
            } else {
                format!("{}(\u{2026})", builtin.name())
            };
            Some(LspCompletionItem {
                label,
                kind: Some(CompletionItemKind::METHOD),
                label_details: Some(CompletionItemLabelDetails {
                    detail: Some(" (builtin)".to_string()),
                    description: Some(format!("function ({params}){ret}")),
                }),
                filter_text: Some(builtin.name().to_string()),
                insert_text: Some(format!("{}($0)", builtin.name())),
                insert_text_format: Some(InsertTextFormat::SNIPPET),
                documentation: Some(lsp_types::Documentation::String(builtin.doc(db).to_string())),
                ..Default::default()
            })
        }
        Resolution::Callables(callables) => callables
            .into_iter()
            .find_map(|callable| completion_item_for_resolution(db, Resolution::Callable(callable))),
        // A nested type is a member like any other — `Lib.S x;` is written
        // through the same dot — so it belongs in the list beside `Lib.f()`.
        Resolution::Type(ty) => {
            let def = ty.def_id(db)?;
            Some(LspCompletionItem {
                label: def_name(db, def),
                kind: Some(completion_kind_for_def(&def)),
                label_details: label_details_for_def(db, &def, 0),
                documentation: documentation_for_def(db, &def),
                ..Default::default()
            })
        }
        Resolution::Field(field) => {
            if let Some((DefId::Struct(struct_id), field_id)) = field.struct_field() {
                let data = db.struct_data(struct_id);
                let field_data = &data.fields[field_id];
                let ty = data.syntax_store.types[field_data.ty_ref].to_string(&data.syntax_store.types);
                return Some(LspCompletionItem {
                    label: field_data.name.to_string(),
                    kind: Some(CompletionItemKind::FIELD),
                    label_details: Some(CompletionItemLabelDetails {
                        detail: None,
                        description: Some(ty),
                    }),
                    ..Default::default()
                });
            }
            let builtin = field.builtin_field()?;
            Some(LspCompletionItem {
                label: builtin.name().to_string(),
                kind: Some(CompletionItemKind::FIELD),
                label_details: Some(CompletionItemLabelDetails {
                    detail: Some(" (builtin)".to_string()),
                    description: Some(builtin.ty(db).display(db)),
                }),
                documentation: Some(lsp_types::Documentation::String(builtin.doc(db).to_string())),
                ..Default::default()
            })
        }
        Resolution::Variant(variant) => {
            let data = db.enum_data(variant.enum_id);
            Some(LspCompletionItem {
                label: data.variants[variant.id].name.to_string(),
                kind: Some(CompletionItemKind::ENUM_MEMBER),
                label_details: Some(CompletionItemLabelDetails {
                    detail: None,
                    description: Some(format!("{}.{}", data.name, data.variants[variant.id].name)),
                }),
                ..Default::default()
            })
        }
        _ => None,
    }
}
