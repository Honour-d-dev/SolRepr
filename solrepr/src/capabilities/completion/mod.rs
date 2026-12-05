use std::collections::HashSet;

use crate::ast::AstNode;
use crate::ast::NodeRange;
use crate::capabilities::cursor::Cursor;
use crate::hir::exprs::Name;
use crate::hir::resolution::Resolution;
use crate::hir::resolver::Resolver;
use crate::ir::def_map::{DefId, DefNamespace};
use crate::paths::NormalizedPath;
use crate::salsa::Db;
use crate::utilities::{log_info, print_tree};
use anyhow::{Context as _, Result};
use lsp_server::{Request, Response};
use lsp_types::{CompletionItem as LspCompletionItem, CompletionList, CompletionParams, CompletionResponse, CompletionTriggerKind};
use rustc_hash::FxHashSet;

mod braced;
mod context;
mod dot;
mod expr;
mod imports;
mod items;
mod overrides;

pub(crate) use self::braced::complete_braced_group;
pub(crate) use self::context::detect_ctx;
pub(crate) use self::dot::complete_dot;
pub(crate) use self::expr::complete_expr;
use self::expr::complete_item_list;
use self::imports::{complete_import_names, complete_import_path};
use self::overrides::complete_override_bases;

/// What kind of completion position we're at.
#[derive(Debug)]
pub(crate) enum CompletionContextKind {
    /// a position that explicitly can't have completion e.g enum MyEnum { $0 }
    None,
    /// Plain identifier in expression position: `foo$0`
    Expr,
    /// A type position: parameters, return parameters, `using … for`.
    Type,
    /// A function/modifier header after the parameter list: `function f() public $0`.
    Modifier,
    /// A constructor header after the parameter list: base constructors and modifiers.
    Constructor,
    /// A contract header's base list: `contract C is $0`.
    Inheritance,
    /// An `emit` event name: `emit $0`.
    Emit,
    /// A `revert` error name: `revert $0`.
    Revert,
    /// A declaration slot: a file or contract body.
    ItemList,
    /// After a dot: `obj.$0`, in whatever slot the member expression itself
    /// occupies — `Lib.|` is a type slot in `Lib.S x`, a value slot in `y = Lib.|`.
    DotAccess { receiver: NodeRange, filter: CompletionFilter },
    BracedGroup {
        kind: GroupKind,
        callee_node: AstNode,
        existing: FxHashSet<Name>,
        insert_separator: bool,
    },
    /// A named-import list: `import { $0 } from "./Dep.sol"`.
    ImportNames { path: Box<str>, existing: FxHashSet<Name> },
    /// An import path string: `import "./$0"`.
    ImportPath { source_node: AstNode },
    /// An `override(…)` list: `function f() public override($0)`.
    OverrideBases { existing: FxHashSet<Name> },
    /// A `using` directive's source: `using $0 for T` — a library, nothing else.
    UsingLibrary,
    /// A `using { … }` alias list: a function, bare or `L.f`.
    UsingFunction,
}

impl CompletionContextKind {
    /// The namespace filter this slot accepts, for a position that resolves
    /// members of its own (`Lib.|`).
    fn filter(&self) -> CompletionFilter {
        match self {
            Self::Type | Self::ItemList => CompletionFilter::TYPES,
            Self::Modifier => CompletionFilter::MODIFIERS,
            Self::Constructor => CompletionFilter::CONSTRUCTOR,
            Self::Inheritance => CompletionFilter::CONTRACTS,
            Self::Emit => CompletionFilter::EVENTS,
            Self::Revert => CompletionFilter::ERRORS,
            Self::UsingLibrary => CompletionFilter::LIBRARIES,
            Self::UsingFunction => CompletionFilter::FUNCTIONS,
            Self::None => CompletionFilter::NONE,
            _ => CompletionFilter::EXPR,
        }
    }
}

/// The two braced forms a call can take.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum GroupKind {
    /// `f({ … })` — the braced `call_argument`, which is the whole argument
    /// list. Introduced by the call's `(`.
    NamedArgs,
    /// `f{ … }(…)` — the `call_options` prefix of a callee.
    CallOptions,
}

/// Which declaration namespaces and builtin groups a context accepts.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CompletionFilter(u8);

impl CompletionFilter {
    /// A slot that admits no declaration at all — a name slot.
    const NONE: Self = Self(0);
    pub(crate) const VALUES: Self = Self(1 << 0);
    pub(crate) const TYPES: Self = Self(1 << 1);
    pub(crate) const ERRORS: Self = Self(1 << 2);
    pub(crate) const EVENTS: Self = Self(1 << 3);
    pub(crate) const MODIFIERS: Self = Self(1 << 4);
    /// Only inheritable contracts and interfaces.
    const CONTRACTS: Self = Self(1 << 5);
    /// A `using` directive's source: the library itself.
    const LIBRARIES: Self = Self(1 << 6);
    /// A `using { … }` alias list: a function, bare or `L.f`.
    const FUNCTIONS: Self = Self(1 << 7);
    /// An expression accepts values and type names (casts).
    pub(crate) const EXPR: Self = Self(Self::VALUES.0 | Self::TYPES.0);
    /// A constructor header accepts base constructors and modifiers.
    const CONSTRUCTOR: Self = Self(Self::CONTRACTS.0 | Self::MODIFIERS.0);

    fn has(self, flag: Self) -> bool {
        self.0 & flag.0 != 0
    }

    fn accepts(self, def: &DefId, namespace: &DefNamespace) -> bool {
        match namespace {
            DefNamespace::Variables => self.has(Self::VALUES),
            DefNamespace::Functions => self.has(Self::VALUES) || self.has(Self::FUNCTIONS),
            DefNamespace::Types => {
                self.has(Self::TYPES) || self.accepts_base(def) || (self.has(Self::LIBRARIES) && matches!(def, DefId::Library(_)))
            }
            DefNamespace::Errors => self.has(Self::ERRORS),
            DefNamespace::Events => self.has(Self::EVENTS),
            DefNamespace::Modifiers => self.has(Self::MODIFIERS),
        }
    }

    /// A member used as a type in a type slot; every other resolution is a value.
    /// A type slot takes any type, an inheritance list only contracts and
    /// interfaces — the same rule `accepts` applies to the type namespace.
    fn accepts_member(self, db: &Db, resolution: &Resolution) -> bool {
        match resolution {
            Resolution::Type(ty) => self.has(Self::TYPES) || ty.def_id(db).is_some_and(|def| self.accepts_base(&def)),
            // A callable carries its namespace: a modifier is not a value.
            Resolution::Callable(callable) => match callable.def() {
                Some(DefId::Modifier(_)) => self.has(Self::MODIFIERS),
                Some(DefId::Event(_)) => self.has(Self::EVENTS),
                Some(DefId::Error(_)) => self.has(Self::ERRORS),
                Some(DefId::Function(_)) => self.has(Self::VALUES) || self.has(Self::FUNCTIONS),
                Some(def @ (DefId::Contract(_) | DefId::Interface(_) | DefId::Library(_))) => {
                    self.has(Self::TYPES) || self.accepts_base(&def)
                }
                _ => self.has(Self::VALUES),
            },
            _ => self.has(Self::VALUES),
        }
    }

    /// A base, or a prefix that leads to one: a module is not inheritable, but `is ns.D` is.
    fn accepts_base(self, def: &DefId) -> bool {
        self.has(Self::CONTRACTS) && matches!(def, DefId::Contract(_) | DefId::Interface(_) | DefId::File(_) | DefId::Import(_))
    }
}

pub fn completion(db: &Db, request: Request) -> Result<Response> {
    log_info("Completion triggered");
    let params: CompletionParams = serde_json::from_value(request.params)?;
    let path = NormalizedPath::try_from(&params.text_document_position.text_document.uri)?;
    if db.is_ignored_path(&path) {
        return Ok(Response {
            id: request.id,
            result: Some(serde_json::to_value(CompletionResponse::Array(Vec::new()))?),
            error: None,
        });
    }
    let position = params.text_document_position.position;

    let trigger_kind = params
        .context
        .as_ref()
        .map(|c| c.trigger_kind)
        .unwrap_or(CompletionTriggerKind::INVOKED);

    let trigger_character = params.context.as_ref().and_then(|c| c.trigger_character.as_deref());

    let (file, offset) = db.convert(&path, position).context("document is not loaded")?;
    let cursor = Cursor::at(db, file, offset).context("No cursor at position")?;
    let resolver = Resolver::build(db, cursor.container);
    log_info(format!(
        "completion request for {} : {}",
        cursor.node.node().kind(),
        print_tree(&mut cursor.node.node().walk(), cursor.source(), 2)
    ));

    let items = detect_ctx(&cursor, trigger_kind, trigger_character)
        .map(|kind| complete_at(db, &resolver, cursor.container, offset, kind))
        .unwrap_or_default();

    let result = CompletionResponse::List(CompletionList {
        is_incomplete: false,
        items: dedupe_items(items),
    });

    Ok(Response {
        id: request.id,
        result: Some(serde_json::to_value(result)?),
        error: None,
    })
}

pub(crate) fn complete_at(
    db: &Db,
    resolver: &Resolver,
    container: DefId,
    offset: u32,
    kind: CompletionContextKind,
) -> Vec<LspCompletionItem> {
    match kind {
        CompletionContextKind::None => Vec::new(),
        kind @ (CompletionContextKind::Expr
        | CompletionContextKind::Type
        | CompletionContextKind::Modifier
        | CompletionContextKind::Constructor
        | CompletionContextKind::Inheritance
        | CompletionContextKind::Emit
        | CompletionContextKind::Revert
        | CompletionContextKind::UsingLibrary
        | CompletionContextKind::UsingFunction) => complete_expr(db, resolver, container, offset, kind.filter()),
        CompletionContextKind::ItemList => {
            let mut items = complete_expr(db, resolver, container, offset, CompletionFilter::TYPES);
            items.extend(complete_item_list(container));
            items
        }
        CompletionContextKind::DotAccess { receiver, filter } => complete_dot(db, resolver, container, receiver, filter),
        CompletionContextKind::BracedGroup {
            kind,
            callee_node,
            existing,
            insert_separator,
        } => complete_braced_group(db, container, kind, &callee_node, &existing, insert_separator),
        CompletionContextKind::ImportNames { path, existing } => complete_import_names(db, container.file(), &path, &existing),
        CompletionContextKind::ImportPath { source_node } => complete_import_path(db, container.file(), &source_node, offset),
        CompletionContextKind::OverrideBases { existing } => complete_override_bases(db, container, &existing),
    }
}

fn dedupe_items(items: Vec<LspCompletionItem>) -> Vec<LspCompletionItem> {
    // Callable labels carry their parameter list, so overloads already
    // differ; the description distinguishes same-label entries whose
    // declarations differ elsewhere (mutability, returns, kind).
    let mut seen = HashSet::new();
    items
        .into_iter()
        .filter(|item| {
            seen.insert((
                item.label.clone(),
                item.label_details.as_ref().and_then(|details| details.description.clone()),
            ))
        })
        .collect()
}
