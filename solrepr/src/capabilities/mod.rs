pub mod completion;
mod cursor;
pub mod definition;
pub mod diagnostics;
pub mod folding;
pub mod hover;
pub mod references;
pub mod rename;
pub mod semantic_tokens;
pub mod symbols;
pub mod view_ast;
pub mod view_hir;

use lsp_types::Range;

use crate::ast::{EnumId, NodeRange};
use crate::hir::body_map::LocalId;
use crate::hir::item_data::{FieldId, SemanticId, VariantId};
use crate::hir::resolution::{Field, Resolution};
use crate::ir::def_map::DefId;
use crate::salsa::{File, HirDb};

/// A byte range in `file`, as an LSP range. The one conversion the capabilities
/// share, and the reason the encoding is reachable from the database.
pub(crate) fn lsp_range(db: &dyn HirDb, file: File, range: NodeRange) -> Range {
    let rope = file.text(db);
    let encoding = db.encoding();
    Range {
        start: encoding.position_of(&rope, range.start as usize),
        end: encoding.position_of(&rope, range.end as usize),
    }
}

/// The declaration a spelling denotes — the handle the lowering allocated, never
/// a source position.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Identity {
    Def(DefId),
    Local { owner: DefId, local: LocalId },
    Field { owner: DefId, field: FieldId },
    Variant { enum_: EnumId, variant: VariantId },
}

impl Identity {
    pub fn file(&self) -> File {
        match self {
            Identity::Def(def) => def.file(),
            Identity::Local { owner, .. } | Identity::Field { owner, .. } => owner.file(),
            Identity::Variant { enum_, .. } => enum_.file,
        }
    }

    pub fn def(&self) -> DefId {
        match self {
            Identity::Def(def) => *def,
            Identity::Local { owner, .. } | Identity::Field { owner, .. } => *owner,
            Identity::Variant { enum_, .. } => DefId::Enum(*enum_),
        }
    }

    /// A body local or a return parameter.
    /// An arg *parameter* is not local in this sense: its keys can be written at call
    /// sites via named args syntax e.g f({x: 5})
    pub fn is_local(&self, db: &dyn HirDb) -> bool {
        match self {
            Identity::Local { owner, local } => !is_parameter(db, *owner, *local),
            _ => false,
        }
    }
}

/// Whether `local` is one of `owner`'s parameters.
fn is_parameter(db: &dyn HirDb, owner: DefId, local: LocalId) -> bool {
    match owner {
        DefId::Function(id) => db.function_data(id).args.contains(&local),
        DefId::Event(id) => db.event_data(id).parameters.iter().any(|(id, _)| id == local),
        DefId::Error(id) => db.error_data(id).parameters.iter().any(|(id, _)| id == local),
        DefId::Modifier(id) => db.modifier_data(id).parameters.iter().any(|(id, _)| id == local),
        _ => false,
    }
}

/// The single Identity `resolution` denotes; `None` when it denotes nothing
/// or several.
fn identity_of_resolution(db: &dyn HirDb, resolution: &Resolution) -> Option<Identity> {
    match resolution {
        Resolution::Var(def) | Resolution::This(def) | Resolution::Super(def) => Some(Identity::Def(*def)),
        Resolution::Callable(callable) => callable.def().map(Identity::Def),
        Resolution::Type(ty) => ty.ty().def_id(db).map(Identity::Def),
        Resolution::Module(file) => Some(Identity::Def(DefId::File(*file))),
        Resolution::Local(local) => Some(Identity::Local {
            owner: local.owner,
            local: local.id,
        }),
        Resolution::Field(Field::Struct(owner, field)) => Some(Identity::Field {
            owner: *owner,
            field: *field,
        }),
        Resolution::Variant(variant) => Some(Identity::Variant {
            enum_: variant.enum_id,
            variant: variant.id,
        }),
        Resolution::Field(Field::Builtin(_))
        | Resolution::Callables(_)
        | Resolution::Builtin(_)
        | Resolution::Literal(_)
        | Resolution::MetaType(_) => None,
    }
}

/// The single Identity a semantic `id` denotes, read from the def's own store.
pub fn identity_of_semantic(db: &dyn HirDb, def: DefId, id: SemanticId) -> Option<Identity> {
    match id {
        SemanticId::Local(local) => Some(Identity::Local { owner: def, local }),
        SemanticId::Field(field) => match def {
            DefId::Struct(_) => Some(Identity::Field { owner: def, field }),
            _ => None,
        },
        SemanticId::Variant(variant) => match def {
            DefId::Enum(enum_) => Some(Identity::Variant { enum_, variant }),
            _ => None,
        },
        SemanticId::Expr(expr) => db
            .inference(def)
            .expr_resolution(expr)
            .and_then(|resolution| identity_of_resolution(db, resolution)),
        SemanticId::Type(ty) => db.inference(def).ty(ty).ty().def_id(db).map(Identity::Def),
    }
}

#[cfg(test)]
mod tests;
