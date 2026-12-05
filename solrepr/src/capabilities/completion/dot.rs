use crate::ast::NodeRange;
use crate::hir::exprs::Name;
use crate::hir::inference::Inference;
use crate::hir::item_data::SemanticId;
use crate::hir::resolution::Resolution;
use crate::hir::resolver::Resolver;
use crate::hir::syntax_store::semantic_at;
use crate::hir::types::{Ty, TyKind};
use crate::ir::def_map::DefId;
use crate::salsa::hir_db::{container_at, def_name};
use crate::salsa::{Db, HirDb, RootDb};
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
    let Some(receiver) = infer_receiver(db, resolver, container, receiver) else {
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

/// Resolve and infer the receiver for dot completion.
fn infer_receiver(db: &Db, resolver: &Resolver, container: DefId, range: NodeRange) -> Option<Ty> {
    // The receiver's last byte names the container that lowered it, which can differ at a boundary.
    let owner = container_at(db, container.file(), range.end.saturating_sub(1)).unwrap_or(container);
    let inference = db.inference(owner);
    if let Some(id) = semantic_at(db, owner, range) {
        return Some(match id {
            SemanticId::Type(ty_ref_id) => Ty::new(db, TyKind::Type(inference.ty(ty_ref_id))),
            _ => inference.sem_ty(id),
        });
    }
    let text = db.text(container.file());
    let receiver = text.get(range.start as usize..range.end as usize)?;
    // A slot no builder visits: the text still names the path, so walk it through the resolver.
    if receiver
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b == b'.')
        && let Some(ty) = infer_path(db, resolver, &inference, receiver)
    {
        return Some(ty);
    }
    // Recovery leaves the identifier unlowered; the text still names a local, which carries its type.
    let name = Name::from(receiver.to_string());
    let body = resolver.body()?;
    body.locals
        .iter()
        .find(|(_, local)| local.name() == Some(&name))
        .map(|(_, local)| inference.ty(*local.ty_ref()).ty())
}

/// A receiver no builder lowered, walked segment by segment through the resolver.
fn infer_path(db: &Db, resolver: &Resolver, inference: &Inference, path: &str) -> Option<Ty> {
    let mut segments = path.split('.');
    // A dangling path has no allocation order, so the lookup is permissive.
    let head = resolver.resolve_name_in(&segments.next()?.into(), None, u32::MAX, false)?;
    let mut ty = resolution_ty(db, inference, head)?;
    for segment in segments {
        // `effective_resolution` already rejects an overload set or a callable.
        let resolution = resolver.member_named(ty, &segment.into()).effective_resolution()?;
        ty = match resolution {
            Resolution::Callable(_) | Resolution::Callables(_) => return None,
            resolution => resolution_ty(db, inference, resolution)?,
        };
    }
    Some(ty)
}

/// The type a resolved name has, for the shapes a dangling receiver can be.
fn resolution_ty(db: &Db, inference: &Inference, resolution: Resolution) -> Option<Ty> {
    Some(match resolution {
        Resolution::Module(file) => Ty::new(db, TyKind::Module(file)),
        Resolution::Type(ty) => Ty::new(db, TyKind::Type(ty)),
        Resolution::Field(field) => {
            let (_, id) = field.struct_field()?;
            inference.fields.get(id)?.ty()
        }
        Resolution::Variant(variant) => inference.variants.get(variant.id)?.ty(),
        // A callable, a builtin, a literal, `this`/`super`: no projection outside the inferer.
        _ => return None,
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
