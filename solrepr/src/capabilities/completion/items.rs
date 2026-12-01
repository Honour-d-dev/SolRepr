use crate::hir::body_map::{Local, LocalId};
use crate::hir::syntax_store::SyntaxStore;
use crate::ir::def_map::DefId;
use crate::salsa::{Db, HirDb};
use lsp_types::{CompletionItemKind, CompletionItemLabelDetails};

/// Map a DefId to an LSP CompletionItemKind.
pub(super) fn completion_kind_for_def(def_id: &DefId) -> CompletionItemKind {
    match def_id {
        DefId::Function(_) => CompletionItemKind::FUNCTION,
        DefId::Modifier(_) => CompletionItemKind::FUNCTION,
        DefId::Contract(_) => CompletionItemKind::CLASS,
        DefId::Interface(_) => CompletionItemKind::INTERFACE,
        DefId::Library(_) => CompletionItemKind::CLASS,
        DefId::Struct(_) => CompletionItemKind::STRUCT,
        DefId::Enum(_) => CompletionItemKind::ENUM,
        DefId::Event(_) => CompletionItemKind::FUNCTION,
        DefId::Error(_) => CompletionItemKind::FUNCTION,
        DefId::Var(_) => CompletionItemKind::VARIABLE,
        DefId::Udvt(_) => CompletionItemKind::TYPE_PARAMETER,
        DefId::Import(_) => CompletionItemKind::MODULE,
        DefId::Using(_) => CompletionItemKind::KEYWORD,
        DefId::File(_) => CompletionItemKind::FILE,
    }
}

/// Collect NatSpec documentation for a DefId, formatted as markdown for the
/// completion popup sidebar.
pub(super) fn documentation_for_def(db: &Db, def_id: &DefId) -> Option<lsp_types::Documentation> {
    db.docs(*def_id).map(|d| {
        lsp_types::Documentation::MarkupContent(lsp_types::MarkupContent {
            kind: lsp_types::MarkupKind::Markdown,
            value: d,
        })
    })
}

/// A callable def's parameter types as `ty, ty`, skipping the `bound`
/// leading receiver parameters a `using`-attached function carries (only
/// functions are attachable, so `bound` is zero elsewhere).
fn callable_params(db: &Db, def_id: &DefId, bound: usize) -> Option<String> {
    Some(match def_id {
        DefId::Function(id) => {
            let data = db.function_data(*id);
            let ids: Vec<LocalId> = data.args.iter().copied().skip(bound).collect();
            format_param_types(&data.parameters, &ids, &data.syntax_store)
        }
        DefId::Modifier(id) => {
            let data = db.modifier_data(*id);
            let ids: Vec<LocalId> = data.parameters.iter().map(|(id, _)| id).skip(bound).collect();
            format_param_types(&data.parameters, &ids, &data.syntax_store)
        }
        DefId::Event(id) => {
            let data = db.event_data(*id);
            let ids: Vec<LocalId> = data.parameters.iter().map(|(id, _)| id).skip(bound).collect();
            format_param_types(&data.parameters, &ids, &data.syntax_store)
        }
        DefId::Error(id) => {
            let data = db.error_data(*id);
            let ids: Vec<LocalId> = data.parameters.iter().map(|(id, _)| id).skip(bound).collect();
            format_param_types(&data.parameters, &ids, &data.syntax_store)
        }
        _ => return None,
    })
}

/// Generate label details for a DefId.
/// `detail` is rendered right after the label (e.g. `(address, uint256)` for functions).
/// `description` is rendered faded at the end (e.g. the containing contract name).
/// `bound` drops the receiver parameter an attached (`using`) function carries.
pub(super) fn label_details_for_def(db: &Db, def_id: &DefId, bound: usize) -> Option<CompletionItemLabelDetails> {
    match def_id {
        DefId::Function(id) => {
            let data = db.function_data(*id);
            let params = callable_params(db, def_id, bound).unwrap_or_default();
            let ret = format_param_types(&data.parameters, &data.rets, &data.syntax_store);
            let mut_str = data.mutability.as_str();
            let ret_str = if ret.is_empty() { String::new() } else { format!(" returns {ret}") };
            Some(CompletionItemLabelDetails {
                detail: Some(" (function)".to_string()),
                description: Some(format!("function ({params}) {mut_str}{ret_str}")),
            })
        }
        DefId::Modifier(_) => {
            let params = callable_params(db, def_id, bound).unwrap_or_default();
            Some(CompletionItemLabelDetails {
                detail: Some(" (modifier)".to_string()),
                description: Some(format!("modifier ({params})")),
            })
        }
        DefId::Event(_) => {
            let params = callable_params(db, def_id, bound).unwrap_or_default();
            Some(CompletionItemLabelDetails {
                detail: Some(" (event)".to_string()),
                description: Some(format!("event ({params})")),
            })
        }
        DefId::Error(_) => {
            let params = callable_params(db, def_id, bound).unwrap_or_default();
            Some(CompletionItemLabelDetails {
                detail: Some(" (error)".to_string()),
                description: Some(format!("error ({params})")),
            })
        }
        DefId::Var(id) => {
            let data = db.var_data(*id);
            let ty = data.syntax_store.types[data.ty_ref].to_string(&data.syntax_store.types);
            Some(CompletionItemLabelDetails {
                detail: Some(format!(" ({})", data.kind)),
                description: Some(ty),
            })
        }
        DefId::Struct(id) => {
            let data = db.struct_data(*id);
            Some(CompletionItemLabelDetails {
                detail: None,
                description: Some(format!("struct {}", data.name)),
            })
        }
        DefId::Enum(id) => {
            let data = db.enum_data(*id);
            Some(CompletionItemLabelDetails {
                detail: None,
                description: Some(format!("enum {}", data.name)),
            })
        }
        DefId::Udvt(id) => {
            let data = db.udvt_data(*id);
            Some(CompletionItemLabelDetails {
                detail: None,
                description: Some(format!("is {}", data.underlying)),
            })
        }
        DefId::Contract(_) => Some(CompletionItemLabelDetails {
            detail: None,
            description: Some("contract".to_string()),
        }),
        DefId::Interface(_) => Some(CompletionItemLabelDetails {
            detail: None,
            description: Some("interface".to_string()),
        }),
        DefId::Library(_) => Some(CompletionItemLabelDetails {
            detail: None,
            description: Some("library".to_string()),
        }),
        _ => None,
    }
}

/// Format parameter types only as `type, type` (for label details).
fn format_param_types(arena: &la_arena::Arena<Local>, ids: &[LocalId], store: &SyntaxStore) -> String {
    ids.iter()
        .map(|id| store.types[*arena[*id].ty_ref()].to_string(&store.types))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Build `(label, insert_text)` for a callable def (function/modifier/event/error).
///
/// The label shows the unbound parameter list — `name(ty, ty)` — so
/// overloads stay distinct; `bound` drops the receiver parameters a
/// `using`-attached function already carries. A parameterless modifier inserts
/// its bare name because modifier use sites can omit the list; functions,
/// events and errors still insert `name()`. A callable with parameters inserts
/// `name($0)` so the cursor lands inside the list.
pub(super) fn callable_label_and_insert(db: &Db, def_id: &DefId, name: &str, bound: usize) -> (String, String) {
    let params = callable_params(db, def_id, bound).unwrap_or_default();
    let insert_text = if params.is_empty() {
        match def_id {
            DefId::Modifier(_) => name.to_string(),
            _ => format!("{name}()"),
        }
    } else {
        format!("{name}($0)")
    };
    (format!("{name}({params})"), insert_text)
}
