use crate::hir::body_map::{BodyOwnerId, Local};
use crate::hir::builtins::Builtin;
use crate::hir::exprs::Name;
use crate::hir::resolution::Resolution;
use crate::hir::resolver::Resolver;
use crate::hir::syntax_store::SyntaxStore;
use crate::hir::types::Primitive;
use crate::ir::def_map::{DefId, DefNamespace};
use crate::salsa::{Db, File, HirDb, RootDb};
use lsp_types::{CompletionItem as LspCompletionItem, CompletionItemKind, CompletionItemLabelDetails, InsertTextFormat};

use super::CompletionFilter;
use super::items::{callable_label_and_insert, completion_kind_for_def, documentation_for_def, label_details_for_def};

// MARK: Expr completions
pub(crate) fn complete_expr(
    db: &Db,
    resolver: &Resolver,
    container: DefId,
    offset: u32,
    filter: CompletionFilter,
) -> Vec<LspCompletionItem> {
    let mut acc = Vec::new();

    // 1. Locals (if inside a function/modifier body)
    if filter.has(CompletionFilter::VALUES)
        && let Some(body) = resolver.body()
    {
        let local_ranges = match container {
            DefId::Function(id) => Some(db.body_source_map(BodyOwnerId::Function(id))),
            DefId::Modifier(id) => Some(db.body_source_map(BodyOwnerId::Modifier(id))),
            _ => None,
        };
        for (local_id, local) in body.locals.iter() {
            // An unnamed local denotes nothing, so there is nothing to offer.
            let Some(name) = local.name() else {
                continue;
            };
            let visible = local_ranges
                .as_ref()
                .is_some_and(|map| map.local_ranges.get(local_id).is_some_and(|range| range.start <= offset));
            if visible {
                acc.push(completion_item_for_local(local, name, &body.syntax_store));
            }
        }
    }

    // 2. Def-map scope walk (contracts, functions, types, events, errors, vars)
    acc.extend(iterate_scope(db, resolver, container, |name, def_id, namespace, tier, bound| {
        if !filter.accepts(&def_id, namespace) {
            return None;
        }
        // A contract cannot be its own base.
        if filter.has(CompletionFilter::CONTRACTS)
            && matches!(def_id, DefId::Contract(_) | DefId::Interface(_))
            && declared_at(db, container.file(), def_id, offset)
        {
            return None;
        }
        let kind = completion_kind_for_def(&def_id);
        let (label, insert_text, filter_text) = callable_completion_text(db, &def_id, name, bound);
        let insert_text_format = insert_text.as_ref().map(|_| InsertTextFormat::SNIPPET);
        Some(LspCompletionItem {
            sort_text: Some(format!("{tier}_{label}")),
            label,
            kind: Some(kind),
            label_details: label_details_for_def(db, &def_id, bound),
            documentation: documentation_for_def(db, &def_id),
            filter_text,
            insert_text,
            insert_text_format,
            ..Default::default()
        })
    }));

    // 3. Builtins (msg, block, tx, abi, this, super, primitives)
    acc.extend(completion_builtins(db, resolver, filter));

    acc
}

/// Whether `def`'s declaration node contains `offset` — in a contract header,
/// that is the contract being declared, which cannot be its own base.
fn declared_at(db: &Db, current_file: File, def: DefId, offset: u32) -> bool {
    let (file, Some(ast_id)) = def.file_and_id() else {
        return false;
    };
    if file != current_file {
        return false;
    }
    let root = db.root(file);
    let Some(node) = db.ast_id_map(file).get_node(&root, ast_id) else {
        return false;
    };
    let range = node.node().byte_range();
    range.start as u32 <= offset && offset <= range.end as u32
}

pub(super) fn complete_item_list(container: DefId) -> Vec<LspCompletionItem> {
    let keywords = [
        ("contract", "contract $1 {\n\t$0\n}"),
        ("interface", "interface $1 {\n\t$0\n}"),
        ("library", "library $1 {\n\t$0\n}"),
        ("function", "function $1($2) $3 {\n\t$0\n}"),
        ("modifier", "modifier $1($2) {\n\t$0\n}"),
        ("constructor", "constructor($1) {\n\t$0\n}"),
        ("fallback", "fallback() external $1 {\n\t$0\n}"),
        ("receive", "receive() external payable {\n\t$0\n}"),
        ("event", "event $1($2);"),
        ("error", "error $1($2);"),
        ("struct", "struct $1 {\n\t$0\n}"),
        ("enum", "enum $1 {\n\t$0\n}"),
        ("mapping", "mapping($1 => $2) $3;"),
        ("using", "using $1 for $2;"),
        ("type", "type $1 is $2;"),
    ];

    let excluded: &[&str] = match container {
        DefId::File(_) => &["constructor", "fallback", "receive", "modifier", "mapping"],
        DefId::Contract(_) => &["contract", "interface", "library"],
        DefId::Interface(_) => &[
            "contract",
            "interface",
            "library",
            "constructor",
            "fallback",
            "receive",
            "modifier",
            "mapping",
        ],
        DefId::Library(_) => &["contract", "interface", "library", "constructor", "fallback", "receive", "mapping"],
        _ => return Vec::new(),
    };

    keywords
        .iter()
        .filter(|(keyword, _)| !excluded.contains(keyword))
        .map(|(keyword, snippet)| LspCompletionItem {
            sort_text: Some(format!("4_{keyword}")),
            label: keyword.to_string(),
            kind: Some(CompletionItemKind::SNIPPET),
            insert_text: Some(snippet.to_string()),
            insert_text_format: Some(InsertTextFormat::SNIPPET),
            ..Default::default()
        })
        .collect()
}

/// Walk the def-map scope chain from the current container upward,
/// calling `f` for each visible name. `bound` is the callable's number of
/// implicitly-bound receiver parameters (nonzero for `using` attachments).
fn iterate_scope(
    db: &Db,
    resolver: &Resolver,
    container: DefId,
    mut f: impl FnMut(&Name, DefId, &DefNamespace, u8, usize) -> Option<LspCompletionItem>,
) -> Vec<LspCompletionItem> {
    let mut acc = Vec::new();
    let mut seen: rustc_hash::FxHashSet<Name> = rustc_hash::FxHashSet::default();

    // Walk def-map scopes from container upward
    let defmap = resolver.def_map(&container);
    if let Some(data) = defmap.defs.get(&container) {
        let start = data.child_scope.unwrap_or(data.scope);
        let mut scope_id = start;

        loop {
            let scope = &defmap.scopes[scope_id];
            match scope.owner {
                member_container @ (DefId::Contract(_) | DefId::Interface(_) | DefId::Library(_)) => {
                    for (name, result) in resolver.direct_members_of(member_container) {
                        if seen.contains(&name) {
                            continue;
                        }
                        let mut found = false;
                        for resolution in result.completion_resolutions() {
                            let (def, bound) = match resolution {
                                Resolution::Var(def) => (Some(def), 0),
                                Resolution::Callable(callable) => (callable.def(), callable.bound() as usize),
                                Resolution::Type(ty) => (ty.def_id(db), 0),
                                Resolution::Module(file) => (Some(DefId::File(file)), 0),
                                _ => (None, 0),
                            };
                            let Some(def) = def else {
                                continue;
                            };
                            if let Some(item) = f(&name, def, &DefNamespace::from(&def), 1, bound) {
                                found = true;
                                acc.push(item);
                            }
                        }
                        if found {
                            seen.insert(name);
                        }
                    }
                }
                _ => {
                    for (name, scope_data) in &scope.by_name {
                        if seen.contains(name) {
                            continue;
                        }
                        for def_id in &scope_data.defs {
                            if let Some(item) = f(name, *def_id, &scope_data.namespace, 2, 0) {
                                seen.insert(name.clone());
                                acc.push(item);
                                break;
                            }
                        }
                    }
                }
            }
            scope_id = match scope.parent {
                Some(p) => p,
                None => break,
            };
        }
    }

    acc
}

/// Build a completion item for a local variable.
fn completion_item_for_local(local: &Local, name: &Name, store: &SyntaxStore) -> LspCompletionItem {
    let ty = local.written_type(&store.types);
    LspCompletionItem {
        sort_text: Some(format!("0_{name}")),
        label: name.to_string(),
        kind: Some(CompletionItemKind::VARIABLE),
        label_details: Some(CompletionItemLabelDetails {
            // `detail` is appended straight after the label, so it carries its
            // own separator — otherwise `amount` + `uint256` reads `amountuint256`.
            detail: Some(format!(" {ty}")),
            description: Some(local.kind().to_string()),
        }),
        ..Default::default()
    }
}

/// Build `(label, insert_text, filter_text)` for a def in the scope walk.
///
/// For callables (functions, modifiers, events, errors): label gets parens,
/// insert_text is a snippet, filter_text is the bare name.
/// For everything else: label is the bare name, no insert_text, no filter_text.
fn callable_completion_text(db: &Db, def_id: &DefId, name: &Name, bound: usize) -> (String, Option<String>, Option<String>) {
    match def_id {
        DefId::Function(_) | DefId::Modifier(_) | DefId::Event(_) | DefId::Error(_) => {
            let name_str = name.to_string();
            let (label, insert_text) = callable_label_and_insert(db, def_id, &name_str, bound);
            (label, Some(insert_text), Some(name_str))
        }
        _ => (name.to_string(), None, None),
    }
}

/// Builtin globals and primitives for completion.
fn completion_builtins(db: &Db, resolver: &Resolver, filter: CompletionFilter) -> Vec<LspCompletionItem> {
    let mut acc = Vec::new();
    if filter.has(CompletionFilter::VALUES) {
        for global in resolver.builtins().globals() {
            match global {
                Builtin::Obj(object) => acc.push(LspCompletionItem {
                    sort_text: Some(format!("3_{}", object.name())),
                    label: object.name().to_string(),
                    kind: Some(CompletionItemKind::KEYWORD),
                    label_details: Some(CompletionItemLabelDetails {
                        detail: None,
                        description: Some(object.doc().to_string()),
                    }),
                    ..Default::default()
                }),
                Builtin::Fn(function) => acc.push(LspCompletionItem {
                    sort_text: Some(format!("3_{}()", function.name())),
                    label: format!("{}()", function.name()),
                    kind: Some(CompletionItemKind::FUNCTION),
                    label_details: Some(CompletionItemLabelDetails {
                        detail: Some(format!(
                            " ({})",
                            function
                                .call_sig(db)
                                .params
                                .iter()
                                .map(|ty| ty.display(db))
                                .collect::<Vec<_>>()
                                .join(", "),
                        )),
                        description: Some(function.doc(db).to_string()),
                    }),
                    ..Default::default()
                }),
                Builtin::Field(_) => {}
            }
        }
    }

    if filter.has(CompletionFilter::TYPES) {
        for prim in Primitive::all_primitives() {
            acc.push(LspCompletionItem {
                sort_text: Some(format!("3_{prim}")),
                label: prim.to_string(),
                kind: Some(CompletionItemKind::KEYWORD),
                ..Default::default()
            });
        }
    }

    if filter.has(CompletionFilter::VALUES) {
        // this / super
        acc.push(LspCompletionItem {
            sort_text: Some("3_this".to_string()),
            label: "this".to_string(),
            kind: Some(CompletionItemKind::KEYWORD),
            label_details: Some(CompletionItemLabelDetails {
                detail: None,
                description: Some("Current contract instance".to_string()),
            }),
            ..Default::default()
        });
        acc.push(LspCompletionItem {
            sort_text: Some("3_super".to_string()),
            label: "super".to_string(),
            kind: Some(CompletionItemKind::KEYWORD),
            label_details: Some(CompletionItemLabelDetails {
                detail: None,
                description: Some("Inherited contract".to_string()),
            }),
            ..Default::default()
        });
    }

    acc
}
