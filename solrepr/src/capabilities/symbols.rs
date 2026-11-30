use anyhow::Result;
use lsp_server::{Request, Response};
use lsp_types::{DocumentSymbol, DocumentSymbolParams, DocumentSymbolResponse, SymbolKind};

use crate::ast::kinds::FieldKind;
use crate::ast::{AstId, Enum, EnumId, FunctionKind, NodeRange, Struct, StructId};
use crate::hir::exprs::Name;
use crate::hir::types::VariableKind;
use crate::ir::def_map::DefId;
use crate::ir::item_tree::{Item, ItemId, ItemTree};
use crate::paths::NormalizedPath;
use crate::salsa::{Db, File, HirDb, RootDb};

use super::lsp_range;

/// `textDocument/documentSymbol` — the outline.
///
/// Read from the item tree, not the def map: the tree is per file, carries the
/// nesting and the source order, and needs no name resolution. The def map is
/// per *source root* and exists to answer what a spelling denotes, which an
/// outline never asks.
pub fn document_symbols(db: &Db, request: Request) -> Result<Response> {
    let params: DocumentSymbolParams = serde_json::from_value(request.params)?;
    let path = NormalizedPath::try_from(&params.text_document.uri)?;
    let result = match db.file(&path) {
        Some(file) if !db.is_ignored_path(&path) => Some(DocumentSymbolResponse::Nested(outline(db, file))),
        _ => None,
    };

    Ok(Response {
        id: request.id,
        result: Some(serde_json::to_value(result)?),
        error: None,
    })
}

fn outline(db: &Db, file: File) -> Vec<DocumentSymbol> {
    let tree = db.item_tree(file);

    tree.top_level.iter().filter_map(|&item| symbol(db, tree, file, item)).collect()
}

#[allow(deprecated)] // `DocumentSymbol::deprecated` is superseded by `tags` but still a required field.
fn symbol(db: &Db, tree: &ItemTree, file: File, id: ItemId) -> Option<DocumentSymbol> {
    let item = tree.item(id)?;
    let name = item_name(item).filter(|name| !name.is_empty())?;
    let kind = symbol_kind(item)?;
    let node = id.node(db, file)?;

    let range = lsp_range(db, file, NodeRange::from(&node.node()));
    // The written name, when the grammar exposes one as a field — `def_range`'s
    // rule. Imports and `using` are the items without one, and they are skipped.
    let selection_range = node
        .node()
        .child_by_field_id(FieldKind::NAME.into())
        .map(|name| lsp_range(db, file, NodeRange::from(&name)))
        .unwrap_or(range);

    Some(DocumentSymbol {
        name: name.to_string(),
        detail: None,
        kind,
        tags: None,
        deprecated: None,
        range,
        selection_range,
        children: children(db, tree, file, id),
    })
}

/// A container's members. Struct fields and enum variants are arenas on their
/// own data rather than items, so they come from the source map instead.
fn children(db: &Db, tree: &ItemTree, file: File, id: ItemId) -> Option<Vec<DocumentSymbol>> {
    let members = match id {
        ItemId::Contract(id) => &tree[id].members,
        ItemId::Interface(id) => &tree[id].members,
        ItemId::Library(id) => &tree[id].members,
        ItemId::Struct(id) => return Some(fields(db, file, id)),
        ItemId::Enum(id) => return Some(variants(db, file, id)),
        _ => return None,
    };

    Some(members.iter().filter_map(|&member| symbol(db, tree, file, member)).collect())
}

fn fields(db: &Db, file: File, id: AstId<Struct>) -> Vec<DocumentSymbol> {
    let id = StructId { file, id };
    let data = db.struct_data(id);
    let ranges = db.source_map(DefId::Struct(id));

    data.fields
        .iter()
        .filter_map(|(field, data)| {
            let range = *ranges.field_ranges.get(field)?;
            Some(leaf(db, file, &data.name, SymbolKind::FIELD, range))
        })
        .collect()
}

fn variants(db: &Db, file: File, id: AstId<Enum>) -> Vec<DocumentSymbol> {
    let id = EnumId { file, id };
    let data = db.enum_data(id);
    let ranges = db.source_map(DefId::Enum(id));

    data.variants
        .iter()
        .filter_map(|(variant, data)| {
            let range = *ranges.variant_ranges.get(variant)?;
            Some(leaf(db, file, &data.name, SymbolKind::ENUM_MEMBER, range))
        })
        .collect()
}

/// A member with no body of its own: the name range is all it has, so it is
/// both the symbol's range and its selection.
#[allow(deprecated)]
fn leaf(db: &Db, file: File, name: &Name, kind: SymbolKind, range: NodeRange) -> DocumentSymbol {
    let range = lsp_range(db, file, range);

    DocumentSymbol {
        name: name.to_string(),
        detail: None,
        kind,
        tags: None,
        deprecated: None,
        range,
        selection_range: range,
        children: None,
    }
}

fn item_name(item: &Item) -> Option<&Name> {
    Some(match item {
        Item::Contract(contract) => &contract.name,
        Item::Interface(interface) => &interface.name,
        Item::Library(library) => &library.name,
        Item::Function(function) => &function.name,
        Item::Var(var) => &var.name,
        Item::Struct(strukt) => &strukt.name,
        Item::Enum(enumeration) => &enumeration.name,
        Item::Event(event) => &event.name,
        Item::Error(error) => &error.name,
        Item::Modifier(modifier) => &modifier.name,
        Item::Udvt(udvt) => udvt.name.as_ref()?,
        // An import binds no name and a `using` declares none.
        Item::Import(_) | Item::Using(_) => return None,
    })
}

fn symbol_kind(item: &Item) -> Option<SymbolKind> {
    Some(match item {
        Item::Contract(_) => SymbolKind::CLASS,
        Item::Interface(_) => SymbolKind::INTERFACE,
        Item::Library(_) => SymbolKind::MODULE,
        Item::Function(function) => match function.kind {
            FunctionKind::Constructor => SymbolKind::CONSTRUCTOR,
            FunctionKind::Regular | FunctionKind::Fallback | FunctionKind::Receive => SymbolKind::FUNCTION,
        },
        // LSP has no modifier kind, and a modifier is a callable, so it reads as one.
        Item::Modifier(_) => SymbolKind::FUNCTION,
        Item::Var(var) if var.kind == VariableKind::Const => SymbolKind::CONSTANT,
        Item::Var(_) => SymbolKind::VARIABLE,
        // A user-defined value type is a named type over a primitive; `STRUCT` is
        // the closest kind every client renders as a type.
        Item::Struct(_) | Item::Udvt(_) => SymbolKind::STRUCT,
        Item::Enum(_) => SymbolKind::ENUM,
        // LSP has no error kind. An error is a declaration of a callable failure,
        // so it groups with events rather than with types.
        Item::Event(_) | Item::Error(_) => SymbolKind::EVENT,
        Item::Import(_) | Item::Using(_) => return None,
    })
}
