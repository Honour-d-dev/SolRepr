//! `override(…)` completion: the bases that define the overridden member.

use rustc_hash::FxHashSet;

use crate::ast::kinds::NodeKind;
use crate::hir::exprs::Name;
use crate::ir::def_map::{DefId, DefMap};
use crate::salsa::hir_db::def_name;
use crate::salsa::{Db, HirDb, RootDb};
use lsp_types::CompletionItem as LspCompletionItem;

use super::CompletionContextKind;
use super::items::{completion_kind_for_def, documentation_for_def, label_details_for_def};

/// The bases already listed in an `override(…)`, so they are not offered again.
/// A qualified `A.B` is compared by its last segment.
pub(super) fn listed_bases(node: tree_sitter::Node<'_>, source: &str) -> FxHashSet<Name> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|child| child.kind_id() == u16::from(NodeKind::USER_DEFINED_TYPE))
        .map(|child| {
            let text = source[child.byte_range()].trim();
            text.rsplit('.').next().unwrap_or(text).into()
        })
        .collect()
}

/// The contracts and interfaces that define the member being overridden — the
/// ones `override(…)` has to list. `OverrideFacts` already computed the set: the
/// declarations occupying this signature across the bases, each naming its
/// declarer.
pub(super) fn complete_override_bases(db: &Db, container: DefId, existing: &FxHashSet<Name>) -> Vec<LspCompletionItem> {
    let def_map = db.file_def_map(container.file());
    let Some(contract) = enclosing_contract(&def_map, container) else {
        return Vec::new();
    };
    let facts = db.override_facts(contract);
    let Some(entry) = facts.data.known.get(&container) else {
        return Vec::new();
    };

    let mut seen: FxHashSet<DefId> = FxHashSet::default();
    entry
        .overrides
        .iter()
        .filter_map(|overridden| facts.data.known.get(overridden))
        .map(|entry| entry.declarer)
        .filter(|declarer| seen.insert(*declarer))
        .filter(|declarer| {
            let name: Name = def_name(db, *declarer).into();
            !existing.contains(&name)
        })
        .map(|declarer| {
            let name = def_name(db, declarer);
            LspCompletionItem {
                sort_text: Some(format!("1_{name}")),
                label: name,
                kind: Some(completion_kind_for_def(&declarer)),
                label_details: label_details_for_def(db, &declarer, 0),
                documentation: documentation_for_def(db, &declarer),
                ..Default::default()
            }
        })
        .collect()
}

/// The contract or interface a declaration is declared in. `DefData::scope` is
/// the scope it was declared in, so this is usually one hop.
fn enclosing_contract(def_map: &DefMap, def: DefId) -> Option<DefId> {
    let mut scope = def_map.defs.get(&def)?.scope;
    loop {
        match def_map.scopes[scope].owner {
            owner @ (DefId::Contract(_) | DefId::Interface(_) | DefId::Library(_)) => return Some(owner),
            _ => scope = def_map.scopes[scope].parent?,
        }
    }
}

/// The context at an `override(…)` position, from the directive's own node.
pub(super) fn override_context(node: tree_sitter::Node<'_>, source: &str) -> CompletionContextKind {
    CompletionContextKind::OverrideBases {
        existing: listed_bases(node, source),
    }
}
