//! Import completion: the symbols an `import { … } from` may pull in, and the
//! paths a `from "./…"` may name.

use camino::Utf8Path;
use rustc_hash::FxHashSet;

use crate::ast::AstNode;
use crate::ast::NodeRange;
use crate::ast::kinds::{FieldKind, NodeKind};
use crate::capabilities::lsp_range;
use crate::hir::exprs::Name;
use crate::ir::def_map::{DefId, ScopeEntry};
use crate::paths::NormalizedPath;
use crate::salsa::{Db, File, RootDb};
use crate::utilities::remapping_for;
use crate::workspace::Package;
use lsp_types::{CompletionItem as LspCompletionItem, CompletionItemKind, CompletionTextEdit, Range, TextEdit};

use super::items::{completion_kind_for_def, documentation_for_def, label_details_for_def};
use super::{CompletionContextKind, contains_word, text_before};

/// A named-import list, from a `{` or `,` trigger.
///
/// The cursor can sit on a comment or an `import_name` inside the directive
/// (between names), so the trigger path walks up to the directive itself.
pub(super) fn import_names_context(node: &AstNode, offset: u32) -> Option<CompletionContextKind> {
    let ast = node.ast();
    let source = ast.source();
    let mut current = Some(node.node());
    while let Some(directive) = current {
        if directive.kind_id() == u16::from(NodeKind::IMPORT_DIRECTIVE) {
            return import_list_context(directive, source, offset);
        }
        current = directive.parent();
    }
    None
}

/// A named-import list position: `import { | } from "./Dep.sol"`.
///
/// The directive is a single node with no node for the braces, so the list
/// position is read from the text: after `{`, before `}`, and not past an `as`
/// (which starts a fresh alias).
pub(super) fn import_list_context(node: tree_sitter::Node<'_>, source: &str, offset: u32) -> Option<CompletionContextKind> {
    let text = text_before(node, source, offset);
    let open = text.rfind('{')?;
    if text[open..].contains('}') || contains_word(&text[open + 1..], "as") {
        return None;
    }
    let path_node = node.child_by_field_id(FieldKind::SOURCE.into())?;
    let path = source[path_node.byte_range()].trim_matches(['"', '\'']);
    Some(CompletionContextKind::ImportNames {
        path: path.into(),
        existing: listed_names(node, source),
    })
}

/// The symbols already in the list, so they are not offered again.
fn listed_names(node: tree_sitter::Node<'_>, source: &str) -> FxHashSet<Name> {
    let mut cursor = node.walk();
    node.children_by_field_id(FieldKind::IMPORT_NAME.into(), &mut cursor)
        .map(|child| source[child.byte_range()].trim().into())
        .collect()
}

/// The symbols `import { … } from path` may name: the dep's own file-level
/// declarations plus everything its global imports re-export.
pub(super) fn complete_import_names(db: &Db, file: File, path: &str, existing: &FxHashSet<Name>) -> Vec<LspCompletionItem> {
    let Some(dep) = db.resolve_to_file(file, path) else {
        return Vec::new();
    };
    importable_names(db, dep)
        .into_iter()
        .filter(|(name, _)| !existing.contains(name))
        .map(|(name, def)| LspCompletionItem {
            // A bare name is the only valid import symbol — no `f(...)` labels.
            sort_text: Some(format!("2_{name}")),
            label: name.to_string(),
            kind: Some(completion_kind_for_def(&def)),
            label_details: label_details_for_def(db, &def, 0),
            documentation: documentation_for_def(db, &def),
            ..Default::default()
        })
        .collect()
}

/// The dep file's global scope: its own declarations, the symbols it imports by
/// name, and the transitive closure of its global imports.
///
/// The def map already flattened `ImportKind::Full` into `imported_scopes`, so
/// re-exports need no recursion. The own scope comes first so it shadows what it
/// imports, the way name resolution does.
fn importable_names(db: &Db, dep: File) -> Vec<(Name, DefId)> {
    let def_map = db.file_def_map(dep);
    let Some(data) = def_map.files.get(&dep) else {
        return Vec::new();
    };
    let mut entries = vec![ScopeEntry {
        root: def_map.root,
        scope: data.scope,
    }];
    entries.extend(data.imported_scopes.iter().copied());

    let mut seen: FxHashSet<Name> = FxHashSet::default();
    let mut names = Vec::new();
    for entry in entries {
        let map = db.root_def_map(entry.root);
        for (name, data) in &map.scopes[entry.scope].by_name {
            if seen.contains(name) {
                continue;
            }
            let Some(def) = data.defs.iter().find(|def| importable(def)) else {
                continue;
            };
            seen.insert(name.clone());
            names.push((name.clone(), *def));
        }
    }
    names
}

fn importable(def: &DefId) -> bool {
    !matches!(def, DefId::File(_) | DefId::Import(_) | DefId::Using(_))
}

/// An import path string: `import "./$0"`.
pub(super) fn import_path_context(node: &AstNode) -> Option<CompletionContextKind> {
    let cursor = node.node();
    is_import_source(cursor).then(|| CompletionContextKind::ImportPath {
        source_node: node.upcast(cursor),
    })
}

/// Whether `node` is the `source` string of an `import_directive`.
///
/// The grammar's `string` kind has no `NodeKind` constant, so the field is the
/// identity: the directive's `source` child is the only string it owns.
pub(super) fn is_import_source(node: tree_sitter::Node<'_>) -> bool {
    node.parent().is_some_and(|parent| {
        parent.kind_id() == u16::from(NodeKind::IMPORT_DIRECTIVE)
            && parent
                .child_by_field_id(FieldKind::SOURCE.into())
                .is_some_and(|source| source.id() == node.id())
    })
}

/// The paths a `from "./…"` may name, one directory level at a time.
///
/// The typed text is split at its last `/`: everything before is the directory
/// (resolved the way `resolve_to_file` resolves it), the rest is the prefix of
/// the entry being typed. Each candidate is the first path component below that
/// directory — a nested file shows up as its directory, so `/` descends one
/// level and the list stays short.
pub(super) fn complete_import_path(db: &Db, file: File, source_node: &AstNode, offset: u32) -> Vec<LspCompletionItem> {
    let node = source_node.node();
    let ast = source_node.ast();
    let source = ast.source();
    let content_start = node.start_byte() + 1;
    let Some(typed) = source.get(content_start..offset as usize) else {
        return Vec::new();
    };
    let (dir_part, file_prefix) = typed.rsplit_once('/').map_or(("", typed), |(dir, prefix)| (dir, prefix));

    let path = file.path(db);
    let package = db.package_config(file.root(db));
    let Some(base) = resolve_dir(path.as_path(), package, dir_part) else {
        return Vec::new();
    };
    let range = inside_quotes(db, file, node);

    let mut seen: FxHashSet<String> = FxHashSet::default();
    let mut items = prefix_items(package, path.as_path(), typed, &range, &mut seen);
    for root in db.source_roots() {
        for &candidate in root.files(db).iter() {
            let path = candidate.path(db);
            if db.is_ignored_path(path) {
                continue;
            }
            let Ok(suffix) = path.as_path().strip_prefix(base.as_path()) else {
                continue;
            };
            let mut components = suffix.components();
            let Some(first) = components.next() else {
                continue;
            };
            if !first.as_str().starts_with(file_prefix) {
                continue;
            }
            // A nested file is its directory's entry; no trailing `/` is
            // inserted, so typing it fires the trigger for the next level.
            let is_dir = components.next().is_some();
            let rest = first.as_str().to_owned();
            let rendered = render(dir_part, &rest);
            if !seen.insert(rendered.clone()) {
                continue;
            }
            items.push(LspCompletionItem {
                sort_text: Some(format!("{}_{rest}", u8::from(is_dir))),
                label: rest,
                filter_text: Some(rendered.clone()),
                kind: Some(if is_dir {
                    CompletionItemKind::FOLDER
                } else {
                    CompletionItemKind::FILE
                }),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit { range, new_text: rendered })),
                ..Default::default()
            });
        }
    }
    items
}

/// Remapping prefixes the typed text is a prefix of: `@li` → `@lib`, `@li/` →
/// `@lib/`. The trailing `/` is left to the user, matching directory entries, so
/// typing it fires the trigger for the next level.
fn prefix_items(package: &Package, path: &Utf8Path, typed: &str, range: &Range, seen: &mut FxHashSet<String>) -> Vec<LspCompletionItem> {
    let slot = typed.trim_end_matches('/');
    package
        .remappings
        .iter()
        .filter(|remapping| remapping.context.as_ref().is_none_or(|context| path.starts_with(context)))
        .filter(|remapping| remapping.prefix.starts_with(slot))
        .filter_map(|remapping| {
            let candidate = if typed.ends_with('/') {
                remapping.prefix.clone()
            } else {
                remapping.prefix.trim_end_matches('/').to_owned()
            };
            (candidate != typed && seen.insert(candidate.clone())).then(|| LspCompletionItem {
                sort_text: Some(format!("0_{candidate}")),
                label: candidate.clone(),
                filter_text: Some(candidate.clone()),
                kind: Some(CompletionItemKind::FOLDER),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                    range: *range,
                    new_text: candidate,
                })),
                ..Default::default()
            })
        })
        .collect()
}

/// The directory the typed path points into, resolved the way
/// `resolve_to_file` resolves a full path: relative for `.`-prefixed, remapped
/// or package-root otherwise.
fn resolve_dir(path: &Utf8Path, package: &Package, dir_part: &str) -> Option<NormalizedPath> {
    if dir_part.is_empty() {
        return Some(package.root.clone());
    }
    if dir_part.starts_with('.') {
        return Some(NormalizedPath::new(path.parent()?.join(dir_part)));
    }
    // A directory prefix carries no trailing slash yet, but remapping prefixes do.
    let as_prefix = format!("{dir_part}/");
    if let Some(remapping) = remapping_for(&as_prefix, path, &package.remappings) {
        let suffix = &as_prefix[remapping.prefix.len()..];
        return Some(NormalizedPath::new(remapping.target.join(suffix)));
    }
    Some(NormalizedPath::new(package.root.join(dir_part)))
}

/// Extend what the user typed rather than re-deriving the path: the typed
/// directory already encodes relative/remapped/package-root style.
fn render(dir_part: &str, rest: &str) -> String {
    if dir_part.is_empty() {
        rest.to_owned()
    } else {
        format!("{dir_part}/{rest}")
    }
}

/// The range of the string's contents, so the edit replaces the whole path.
fn inside_quotes(db: &Db, file: File, node: tree_sitter::Node<'_>) -> Range {
    lsp_range(
        db,
        file,
        NodeRange {
            start: (node.start_byte() + 1) as u32,
            end: (node.end_byte() - 1) as u32,
        },
    )
}
