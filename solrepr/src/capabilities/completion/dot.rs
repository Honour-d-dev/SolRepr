use crate::ast::kinds::{FieldKind, NodeKind};
use crate::ast::{AstNode, NodeRange};
use crate::hir::item_data::SemanticId;
use crate::hir::resolution::Resolution;
use crate::hir::resolver::Resolver;
use crate::hir::syntax_store::semantic_at;
use crate::hir::types::{Ty, TyKind};
use crate::ir::def_map::DefId;
use crate::salsa::{Db, HirDb};
use lsp_types::{CompletionItem as LspCompletionItem, CompletionItemKind, CompletionItemLabelDetails, InsertTextFormat};

use super::items::{callable_label_and_insert, documentation_for_def, label_details_for_def};

// MARK: Dot completions
pub(crate) fn complete_dot(db: &Db, resolver: &Resolver, container: DefId, receiver_node: &AstNode) -> Vec<LspCompletionItem> {
    let Some(receiver) = infer_receiver(db, container, receiver_node) else {
        return Vec::new();
    };
    resolver
        .members_of(receiver)
        .into_values()
        .flat_map(|result| result.completion_resolutions())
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

/// Extract the receiver node from a complete or incomplete member expression.
pub(super) fn extract_receiver(node: &AstNode) -> Option<AstNode> {
    let current = node.node();

    let member = find_missing_member_property(current)
        .and_then(|property| property.parent())
        .filter(valid_member_expr)
        .or_else(|| valid_member_expr(&current).then_some(current))
        .or_else(|| current.parent().filter(valid_member_expr))?;

    member.child_by_field_id(FieldKind::OBJECT.into()).map(|n| node.upcast(n))
}

/// Resolve and infer the receiver expression for dot completion.
fn infer_receiver(db: &Db, container: DefId, receiver_node: &AstNode) -> Option<Ty> {
    let range = NodeRange::from(&receiver_node.node());
    let inference = db.inference(container);
    let id = semantic_at(db, container, range)?;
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
