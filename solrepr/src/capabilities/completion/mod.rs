use std::collections::HashSet;

use crate::ast::AstNode;
use crate::ast::NodeRange;
use crate::ast::kinds::{FieldKind, NodeKind};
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
mod dot;
mod expr;
mod imports;
mod items;
mod overrides;

use self::braced::braced_group;
pub(crate) use self::braced::complete_braced_group;
pub(crate) use self::dot::complete_dot;
use self::dot::extract_receiver;
pub(crate) use self::expr::complete_expr;
use self::expr::complete_item_list;
use self::imports::{
    complete_import_names, complete_import_path, import_list_context, import_names_context, import_path_context, is_import_source,
};
use self::overrides::{complete_override_bases, override_context};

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
    /// An expression accepts values and type names (casts).
    pub(crate) const EXPR: Self = Self(Self::VALUES.0 | Self::TYPES.0);
    /// A constructor header accepts base constructors and modifiers.
    const CONSTRUCTOR: Self = Self(Self::CONTRACTS.0 | Self::MODIFIERS.0);

    fn has(self, flag: Self) -> bool {
        self.0 & flag.0 != 0
    }

    fn accepts(self, def: &DefId, namespace: &DefNamespace) -> bool {
        match namespace {
            DefNamespace::Variables | DefNamespace::Functions => self.has(Self::VALUES),
            DefNamespace::Types => self.has(Self::TYPES) || self.accepts_contract(def),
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
            Resolution::Type(ty) => self.has(Self::TYPES) || ty.def_id(db).is_some_and(|def| self.accepts_contract(&def)),
            _ => self.has(Self::VALUES),
        }
    }

    fn accepts_contract(self, def: &DefId) -> bool {
        self.has(Self::CONTRACTS) && matches!(def, DefId::Contract(_) | DefId::Interface(_))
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
    let node = db.named_node_at(file, offset).context("No node at cursor")?;
    let container = db.enclosing_container(node.node(), file).context("no container at cursor")?;
    let resolver = Resolver::build(db, container);
    log_info(format!(
        "completion request for {} : {}",
        node.node().kind(),
        print_tree(&mut node.node().walk(), node.ast().source(), 2)
    ));

    let items = detect_ctx(&node, offset, trigger_kind, trigger_character)
        .map(|kind| complete_at(db, &resolver, container, offset, kind))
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

pub(crate) fn detect_ctx(
    node: &AstNode,
    offset: u32,
    trigger_kind: CompletionTriggerKind,
    trigger_character: Option<&str>,
) -> Option<CompletionContextKind> {
    match trigger_kind {
        CompletionTriggerKind::TRIGGER_CHARACTER => match trigger_character {
            // `.` is a member access first and a path separator second.
            Some(".") => dot_access(node, offset).or_else(|| import_path_context(node)),
            Some("/" | "\"") => import_path_context(node),
            Some("{" | ",") => braced_group(node, offset).or_else(|| import_names_context(node, offset)),
            _ => None,
        },
        // Invoked or typed: no trigger signal, so the syntax at the cursor decides.
        CompletionTriggerKind::INVOKED => braced_group(node, offset)
            .or_else(|| dot_access(node, offset))
            .or_else(|| import_path_context(node))
            .or_else(|| context_from_ancestors(node, offset)),
        _ => None,
    }
}

/// A member access at the cursor, carrying the filter of the slot the member
/// expression has to land in.
fn dot_access(node: &AstNode, offset: u32) -> Option<CompletionContextKind> {
    let receiver = extract_receiver(node, offset)?;
    let filter = context_from_ancestors(node, offset).unwrap_or(CompletionContextKind::Expr).filter();
    Some(CompletionContextKind::DotAccess { receiver, filter })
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
        | CompletionContextKind::Revert) => complete_expr(db, resolver, container, offset, kind.filter()),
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

/// Classify a position from the node under the cursor and its ancestors.
///
/// Complete syntax has a node for each context (`inheritance_specifier`,
/// `modifier_invocation`, …). Incomplete syntax collapses into an `ERROR`
/// node, so keyword-headed nodes and errors share one clause classifier.
fn context_from_ancestors(node: &AstNode, offset: u32) -> Option<CompletionContextKind> {
    let cursor = node;
    let ast = node.ast();
    let source = ast.source();
    let mut current = Some(node.node());
    while let Some(node) = current {
        let text = text_before(node, source, offset);
        match node.kind_id().into() {
            NodeKind::CALL_ARGUMENT | NodeKind::FUNCTION_BODY | NodeKind::BLOCK_STATEMENT => {
                return Some(CompletionContextKind::Expr);
            }
            _ if is_import_source(node) => {
                return Some(CompletionContextKind::ImportPath {
                    source_node: cursor.upcast(node),
                });
            }
            NodeKind::SOURCE_FILE | NodeKind::CONTRACT_BODY => {
                return Some(if in_name_slot(node, offset) {
                    CompletionContextKind::None
                } else {
                    CompletionContextKind::ItemList
                });
            }
            NodeKind::IMPORT_DIRECTIVE => {
                return Some(import_list_context(node, source, offset).unwrap_or(CompletionContextKind::None));
            }
            NodeKind::OVERRIDE_SPECIFIER => return Some(override_context(node, source)),
            NodeKind::ENUM_DEFINITION => return Some(CompletionContextKind::None),
            NodeKind::TYPE_NAME => return Some(CompletionContextKind::Type),
            NodeKind::PARAMETER | NodeKind::RETURN_PARAMETER | NodeKind::STRUCT_BODY | NodeKind::RETURN_DEFINITION => {
                return Some(if in_name_slot(node, offset) {
                    CompletionContextKind::None
                } else {
                    CompletionContextKind::Type
                });
            }
            NodeKind::STATE_VAR_DECLARATION | NodeKind::CONST_VAR_DECLARATION => {
                return Some(if has_assignment(text) {
                    CompletionContextKind::Expr
                } else if in_name_slot(node, offset) {
                    CompletionContextKind::None
                } else {
                    CompletionContextKind::Type
                });
            }
            NodeKind::INHERITANCE_SPECIFIER => {
                return Some(argument_context(text, CompletionContextKind::Inheritance));
            }
            NodeKind::MODIFIER_INVOCATION => {
                return Some(argument_context(text, CompletionContextKind::Modifier));
            }
            NodeKind::EMIT_STATEMENT
            | NodeKind::REVERT_STATEMENT
            | NodeKind::USING_DIRECTIVE
            | NodeKind::FUNCTION_DEFINITION
            | NodeKind::MODIFIER_DEFINITION
            | NodeKind::CONSTRUCTOR_DEFINITION
            | NodeKind::CONTRACT_DEFINITION
            | NodeKind::INTERFACE_DEFINITION
            | NodeKind::LIBRARY_DEFINITION => {
                if in_name_slot(node, offset) {
                    return Some(CompletionContextKind::None);
                }
                return context_from_text(text).or(Some(CompletionContextKind::Expr));
            }
            _ if node.is_error() => {
                if in_name_slot(node, offset) {
                    return Some(CompletionContextKind::None);
                }
                match context_from_text(text) {
                    Some(kind) => return Some(kind),
                    None => current = node.parent(),
                }
            }
            _ => current = node.parent(),
        }
    }
    Some(CompletionContextKind::Expr)
}

/// The context of a clause, read from its leading keyword.
///
/// The clause is the text after the last `{` or `;`, so an unclosed outer
/// block cannot shadow the construct the cursor is actually in.
fn context_from_text(text: &str) -> Option<CompletionContextKind> {
    if text.contains('{') {
        match leading_keyword(text) {
            Some("struct") => return Some(CompletionContextKind::Type),
            Some("enum") => return Some(CompletionContextKind::None),
            _ => {}
        }
    }
    let clause = text.rsplit_once(['{', ';']).map_or(text, |(_, tail)| tail).trim_start();
    match leading_keyword(clause) {
        Some("import") => Some(CompletionContextKind::None),
        Some("emit") => Some(argument_context(clause, CompletionContextKind::Emit)),
        Some("revert") => Some(argument_context(clause, CompletionContextKind::Revert)),
        Some("function" | "modifier") => Some(header_context(clause)),
        // A constructor's post-parameter list accepts base constructors and modifiers.
        Some("constructor") => Some(match header_context(clause) {
            CompletionContextKind::Modifier => CompletionContextKind::Constructor,
            other => other,
        }),
        Some("contract" | "interface" | "library") if contains_word(clause, "is") => {
            Some(argument_context(clause, CompletionContextKind::Inheritance))
        }
        // Before the base list exists there is nothing valid to insert: the next
        // token is `is`, `{`, or a name of the contract's own.
        Some("contract" | "interface" | "library") => Some(CompletionContextKind::None),
        Some("using") if contains_word(clause, "for") => Some(CompletionContextKind::Type),
        _ if has_assignment(clause) => Some(CompletionContextKind::Expr),
        _ => None,
    }
}

fn has_assignment(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.iter().enumerate().any(|(i, &b)| b == b'=' && bytes.get(i + 1) != Some(&b'>'))
}

/// The last non-comment child starting before `offset`.
fn last_child_before<'a>(node: tree_sitter::Node<'a>, offset: u32) -> Option<tree_sitter::Node<'a>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|child| child.kind_id() != NodeKind::COMMENT)
        .take_while(|child| (child.start_byte() as u32) < offset)
        .last()
}

/// Whether `node` is, or ends with, a type that is already complete while the
/// cursor is still in — or about to type — the declared name.
///
/// Only a complete type becomes a `type_name`; an unfinished `mapping(address
/// =>` keeps just its key `primitive_type`, so `type_name` is the discriminator
/// for "the type is done".
fn type_completed_before(node: tree_sitter::Node<'_>, offset: u32) -> bool {
    // A separator after the declaration ends its slot: `uint256, |` starts a
    // new parameter, it is not the first one's name.
    if node.next_sibling().is_some_and(|next| (next.start_byte() as u32) < offset) {
        return false;
    }
    match node.kind_id().into() {
        NodeKind::TYPE_NAME => (node.end_byte() as u32) < offset,
        NodeKind::STRUCT_MEMBER | NodeKind::STATE_VAR_DECLARATION | NodeKind::PARAMETER | NodeKind::RETURN_PARAMETER => {
            let Some(ty) = node.child_by_field_id(FieldKind::TYPE.into()) else {
                return false;
            };
            (ty.end_byte() as u32) < offset
                && node
                    .child_by_field_id(FieldKind::NAME.into())
                    .is_none_or(|name| (offset as usize) <= name.end_byte())
        }
        _ if node.is_error() => last_child_before(node, offset).is_some_and(|child| type_completed_before(child, offset)),
        _ => false,
    }
}

/// The cursor sits in a declaration's name slot: its type is complete, so only
/// a fresh identifier can follow and there is nothing to complete.
fn in_name_slot(node: tree_sitter::Node<'_>, offset: u32) -> bool {
    match node.kind_id().into() {
        NodeKind::STRUCT_MEMBER | NodeKind::STATE_VAR_DECLARATION | NodeKind::PARAMETER | NodeKind::RETURN_PARAMETER => {
            type_completed_before(node, offset)
        }
        _ => last_child_before(node, offset).is_some_and(|child| type_completed_before(child, offset)),
    }
}

/// An invocation's own name position, or its argument list.
fn argument_context(text: &str, name_context: CompletionContextKind) -> CompletionContextKind {
    if open_paren(text).is_some() {
        CompletionContextKind::Expr
    } else {
        name_context
    }
}

/// A function or modifier header: parameters and return types are types,
/// everything after them is a modifier list. A later `(` is an invocation's
/// argument list.
fn header_context(text: &str) -> CompletionContextKind {
    match open_paren(text) {
        // An unclosed `override(` parses as `override_specifier "override"` + an
        // `ERROR` paren, so the text is the only signal.
        Some(open) if last_word(&text[..open]) == "override" => CompletionContextKind::OverrideBases {
            existing: FxHashSet::default(),
        },
        Some(open) if Some(open) == text.find('(') || last_word(&text[..open]) == "returns" => CompletionContextKind::Type,
        Some(_) => CompletionContextKind::Expr,
        None => CompletionContextKind::Modifier,
    }
}

pub(super) fn text_before<'a>(node: tree_sitter::Node<'_>, source: &'a str, offset: u32) -> &'a str {
    &source[node.start_byte()..offset as usize]
}

/// The byte offset of the innermost `(` still open at the end of `text`.
fn open_paren(text: &str) -> Option<usize> {
    let mut depth = 0u32;
    for (index, ch) in text.char_indices().rev() {
        match ch {
            ')' => depth += 1,
            '(' if depth == 0 => return Some(index),
            '(' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// The first word of a clause, if any. `abstract` is skipped so
/// `abstract contract C` classifies as a contract.
fn leading_keyword(clause: &str) -> Option<&str> {
    let rest = clause
        .strip_prefix("abstract")
        .filter(|rest| rest.starts_with(char::is_whitespace))
        .map_or(clause, str::trim_start);
    let end = rest.find(|ch: char| !(ch.is_alphanumeric() || ch == '_'))?;
    (end > 0).then(|| &rest[..end])
}

fn last_word(text: &str) -> &str {
    text.rsplit(|ch: char| !(ch.is_alphanumeric() || ch == '_'))
        .find(|word| !word.is_empty())
        .unwrap_or("")
}

pub(super) fn contains_word(text: &str, word: &str) -> bool {
    text.split(|ch: char| !(ch.is_alphanumeric() || ch == '_'))
        .any(|token| token == word)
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
