use crate::ast::kinds::{FieldKind, NodeKind};
use crate::ast::{AstNode, FunctionId, ModifierId, NodeRange};
use crate::hir::exprs::{Expr, ExprBuilder, ExprId, Name};
use crate::hir::item_data::SemanticId;
use crate::hir::syntax_store::{SourceMap, SyntaxStore};
use crate::hir::types::{Location, RefKind, TyName, TyNameId, TypeBuilder, VariableKind};
use la_arena::{Arena, ArenaMap, Idx};
use rustc_hash::FxHashMap;
use tree_sitter::Node;

pub type ByteOffset = u32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BodyOwnerId {
    Function(FunctionId),
    Modifier(ModifierId),
}

pub type ScopeId = Idx<Scope>;

#[derive(PartialEq, Eq)]
pub struct Scope {
    parent: Option<ScopeId>,
    pub(crate) by_name: FxHashMap<Name, LocalId>,
}

impl Scope {
    pub fn get(&self, name: &Name) -> Option<&LocalId> {
        self.by_name.get(name)
    }

    pub fn parent(&self) -> Option<ScopeId> {
        self.parent
    }
}

pub type LocalId = Idx<Local>;

#[derive(Clone, PartialEq, Eq)]
pub struct Local {
    name: Option<Name>,
    kind: VariableKind,
    ty_ref: TyNameId,
    /// Allocation order in the body — replaces byte offsets for the
    /// declaration-order visibility check.
    order: u32,
    init: Option<ExprId>,
}

#[derive(PartialEq, Eq)]
pub struct BodyMap {
    pub root_scope: ScopeId,
    pub scopes: Arena<Scope>,
    pub locals: Arena<Local>,
    pub syntax_store: SyntaxStore,
    /// The scope each expression belongs to — content, not a source map.
    pub expr_scopes: ArenaMap<ExprId, ScopeId>,
    /// Allocation order of each expression, for declaration-order visibility.
    pub expr_orders: ArenaMap<ExprId, u32>,
}

/// The positional sibling of `BodyMap`.
pub type BodySourceMap = SourceMap;

impl BodyMap {
    pub fn local(&self, decl: LocalId) -> &Local {
        &self.locals[decl]
    }

    pub fn root_scope(&self) -> ScopeId {
        self.root_scope
    }

    pub fn scope(&self, scope: ScopeId) -> &Scope {
        &self.scopes[scope]
    }
}

impl Local {
    pub fn new(name: Option<Name>, kind: VariableKind, ty_ref: TyNameId, order: u32, init: Option<ExprId>) -> Self {
        Self {
            name,
            kind,
            ty_ref,
            order,
            init,
        }
    }

    pub fn name(&self) -> Option<&Name> {
        self.name.as_ref()
    }

    /// The type as written — the declaration without its name.
    pub fn written_type(&self, types: &Arena<TyName>) -> String {
        types[self.ty_ref].to_string(types)
    }

    /// The declaration as a signature spells it — `uint256 x`, or the bare type
    /// when nothing names it.
    pub fn signature(&self, types: &Arena<TyName>) -> String {
        match &self.name {
            Some(name) => format!("{} {name}", self.written_type(types)),
            None => self.written_type(types),
        }
    }
    pub fn kind(&self) -> VariableKind {
        self.kind
    }

    pub fn ty_ref(&self) -> &TyNameId {
        &self.ty_ref
    }

    /// The data location written on this declaration's type name — `None`
    /// when the `ty_ref` carries no `Located` annotation.
    pub fn location(&self, types: &Arena<TyName>) -> Option<Location> {
        match &types[self.ty_ref] {
            TyName::Located { loc, .. } => Some(*loc),
            _ => None,
        }
    }

    pub fn order(&self) -> u32 {
        self.order
    }

    pub fn init(&self) -> Option<ExprId> {
        self.init
    }
}

/// A callable's header, as `ItemBuilder` lowered it. The body extends this
/// rather than lowering it again, so both stores share one arena numbering and
/// every header id is valid in either.
pub struct Header<'a> {
    pub syntax_store: &'a SyntaxStore,
    pub source_map: &'a SourceMap,
    pub parameters: &'a Arena<Local>,
}

pub struct BodyBuilder {
    current_scope: ScopeId,
    ast_root: AstNode,
    root_scope: ScopeId,
    scopes: Arena<Scope>,
    locals: Arena<Local>,
    syntax_store: SyntaxStore,
    source_map: SourceMap,
    expr_scopes: ArenaMap<ExprId, ScopeId>,
    expr_orders: ArenaMap<ExprId, u32>,
    order: u32,
}

impl BodyBuilder {
    pub fn build(ast_root: AstNode, owner: AstNode, header: Header<'_>) -> Option<(BodyMap, BodySourceMap)> {
        let mut scopes = Arena::new();
        let root_scope = scopes.alloc(Scope {
            parent: None,
            by_name: FxHashMap::default(),
        });
        for (local_id, local) in header.parameters.iter() {
            if let Some(name) = &local.name {
                scopes[root_scope].by_name.insert(name.clone(), local_id);
            }
        }

        let mut builder = BodyBuilder {
            current_scope: root_scope,
            ast_root,
            root_scope,
            scopes,
            locals: header.parameters.clone(),
            syntax_store: header.syntax_store.clone(),
            source_map: header.source_map.clone(),
            expr_scopes: ArenaMap::new(),
            expr_orders: ArenaMap::new(),
            order: header.parameters.len() as u32 + 1,
        };
        builder.adopt_header_exprs();

        if let Some(body) = owner.node().child_by_field_id(FieldKind::BODY.into()) {
            //Interface fns dont have bodies
            builder.walk_block(body);
        }

        Some(builder.finish())
    }

    /// The header's expressions — a callable's modifier invocations — are
    /// evaluated in the root scope, after the parameters. The def's own name is
    /// not: scoping it would let `function f(uint f)` bind the name to the
    /// parameter.
    fn adopt_header_exprs(&mut self) {
        let name = self.syntax_store.name;
        let header_exprs = self.syntax_store.exprs.iter().map(|(expr_id, _)| expr_id).collect::<Vec<_>>();
        for expr_id in header_exprs {
            if Some(expr_id) == name {
                continue;
            }
            let order = self.next_order();
            self.expr_orders.insert(expr_id, order);
            self.expr_scopes.insert(expr_id, self.root_scope);
        }
    }

    /// Monotonic source order shared by locals and expressions.
    fn next_order(&mut self) -> u32 {
        let order = self.order;
        self.order += 1;
        order
    }

    fn push_scope(&mut self) {
        self.current_scope = self.alloc_scope();
    }

    fn pop_scope(&mut self) {
        self.current_scope = self.scopes[self.current_scope].parent.unwrap();
    }

    fn walk_block(&mut self, block: Node<'_>) {
        for child in block.named_children(&mut block.walk()) {
            match child.kind_id().into() {
                NodeKind::VAR_DECLARATION_STATEMENT => self.collect_declaration(child),
                NodeKind::STATEMENT | NodeKind::IF_STATEMENT | NodeKind::WHILE_STATEMENT | NodeKind::DO_WHILE_STATEMENT => {
                    self.walk_block(child)
                }
                NodeKind::BLOCK_STATEMENT | NodeKind::FOR_STATEMENT => {
                    self.push_scope();
                    self.walk_block(child);
                    self.pop_scope();
                }
                NodeKind::TRY_STATEMENT => self.walk_try(child),
                NodeKind::EXPRESSION | NodeKind::EXPRESSION_STATEMENT => {
                    self.lower_expr(child);
                }
                NodeKind::EMIT_STATEMENT | NodeKind::REVERT_STATEMENT | NodeKind::RETURN_STATEMENT => {
                    self.lower_expr(child);
                }
                _ => {
                    // Recover expressions nested in error nodes.
                    self.walk_block(child);
                }
            }
        }
    }

    /// `returns` bindings belong to the success clause and each catch clause's parameters
    /// to that clause, so no clause reads another's. The grammar hides both lists and only
    /// this builder has locals, so the split is made here.
    fn walk_try(&mut self, node: Node<'_>) {
        let mut attempt = node
            .child_by_field_id(FieldKind::ATTEMPT.into())
            .and_then(|attempt| self.lower_expr(attempt));

        // `returns ()` and no returns clause at all have the same named children —
        // only the keyword says the clause was written.
        let has_returns = node.children(&mut node.walk()).any(|child| self.text(&child) == "returns");

        let returns: Box<[_]> = node
            .named_children(&mut node.walk())
            .filter(|child| child.kind_id() == NodeKind::PARAMETER)
            .collect();

        self.push_scope();
        let mut bindings = Vec::new();
        let mut clauses = Vec::new();
        for child in node.named_children(&mut node.walk()) {
            match child.kind_id().into() {
                // Bound in the success clause below, where they are readable.
                NodeKind::PARAMETER => {}
                // The attempt, lowered from its field above — recovered here when the
                // field is absent.
                NodeKind::EXPRESSION => {
                    if attempt.is_none() {
                        attempt = self.lower_expr(child);
                    }
                }
                NodeKind::BLOCK_STATEMENT => {
                    self.push_scope();
                    for param in &returns {
                        bindings.extend(self.add_parameter(*param));
                    }
                    self.walk_block(child);
                    self.pop_scope();
                }
                NodeKind::CATCH_CLAUSE => clauses.push(self.walk_catch_clause(child)),
                _ => self.walk_block(child),
            }
        }
        self.pop_scope();

        let Some(attempt) = attempt else { return };
        self.alloc_expr(
            Expr::Try {
                attempt,
                returns: has_returns.then(|| bindings.into_boxed_slice()),
                clauses: clauses.into_boxed_slice(),
            },
            NodeRange::from(&node),
        );
    }

    /// One `catch <name>(…) { … }` — its own scope, so its parameters cannot be read
    /// from a sibling clause or from the success block.
    fn walk_catch_clause(&mut self, node: Node<'_>) -> ExprId {
        self.push_scope();
        let mut name = None;
        let mut params = Vec::new();
        for child in node.named_children(&mut node.walk()) {
            match child.kind_id().into() {
                NodeKind::IDENTIFIER => name = Some(self.text(&child).into()),
                NodeKind::PARAMETER => params.extend(self.add_parameter(child)),
                NodeKind::BLOCK_STATEMENT => self.walk_block(child),
                _ => {}
            }
        }
        // Allocated before the pop, so `expr_scopes[clause]` is the clause's own scope.
        let clause = self.alloc_expr(
            Expr::CatchClause {
                name,
                params: params.into_boxed_slice(),
            },
            NodeRange::from(&node),
        );
        self.pop_scope();
        clause
    }

    fn collect_declaration(&mut self, node: Node<'_>) {
        // The initializer is a sibling of the declaration, not a child of it.
        let init = node
            .child_by_field_id(FieldKind::VALUE.into())
            .and_then(|value| self.lower_expr(value));
        for child in node.named_children(&mut node.walk()) {
            match child.kind_id().into() {
                NodeKind::VAR_DECLARATION => {
                    self.add_local(child, VariableKind::LocalVariable, init);
                }
                NodeKind::VAR_DECLARATION_TUPLE => {
                    // A tuple initializer destructures; without that support the
                    // components must not each be checked against the whole value.
                    for child in child.named_children(&mut child.walk()) {
                        self.add_local(child, VariableKind::LocalVariable, None);
                    }
                }
                _ => {}
            }
        }
    }

    fn add_local(&mut self, node: Node, kind: VariableKind, init: Option<ExprId>) -> Option<LocalId> {
        self.add_binding(node, kind, init, true)
    }

    /// A `try` binding — a `returns` variable or a catch parameter. Unlike a local, an
    /// unnamed one still declares a type — `catch Error(string memory)` is legal — so it
    /// gets a `Local` with no name, no scope entry and no range.
    fn add_parameter(&mut self, node: Node) -> Option<LocalId> {
        self.add_binding(node, VariableKind::Parameter, None, false)
    }

    fn add_binding(&mut self, node: Node, kind: VariableKind, init: Option<ExprId>, named: bool) -> Option<LocalId> {
        let mut name: Option<Name> = None;
        let mut ty = None;
        let mut location = None;
        let mut range = None;
        for child in node.children(&mut node.walk()) {
            match child.kind_id().into() {
                NodeKind::IDENTIFIER => {
                    name = Some(self.ast_root.text_by_range(child.byte_range()).trim().into());
                    range = Some(NodeRange::from(&child));
                }
                NodeKind::TYPE_NAME => ty = self.lower_type(child).map(|ty_ref| (ty_ref, child)),
                NodeKind::MEMORY => location = Some(Location::Memory),
                NodeKind::STORAGE => location = Some(Location::Storage(RefKind::Pointer)),
                NodeKind::CALLDATA => location = Some(Location::Calldata),
                _ => {}
            }
        }

        // An unnamed declaration — a tuple component, say — denotes nothing.
        if named && name.is_none() {
            return None;
        }
        let (ty_ref, ty_node) = ty?;
        let ty_ref = match location {
            Some(loc) => self.alloc_type(TyName::Located { ty: ty_ref, loc }, ty_node),
            None => ty_ref,
        };

        let decl_order = self.next_order();
        let local_id = self.locals.alloc(Local::new(name.clone(), kind, ty_ref, decl_order, init));

        if let Some(name) = name {
            self.scopes[self.current_scope].by_name.insert(name, local_id);
        }
        if let Some(range) = range {
            self.source_map.local_ranges.insert(local_id, range);
            self.source_map.range_to_semantic.insert(range, SemanticId::Local(local_id));
        }
        Some(local_id)
    }

    fn alloc_scope(&mut self) -> ScopeId {
        self.scopes.alloc(Scope {
            parent: Some(self.current_scope),
            by_name: FxHashMap::default(),
        })
    }

    fn finish(self) -> (BodyMap, BodySourceMap) {
        let BodyBuilder {
            root_scope,
            mut scopes,
            locals: mut decls,
            mut syntax_store,
            mut source_map,
            mut expr_scopes,
            mut expr_orders,
            ..
        } = self;
        scopes.shrink_to_fit();
        decls.shrink_to_fit();
        syntax_store.exprs.shrink_to_fit();
        syntax_store.types.shrink_to_fit();
        source_map.range_to_semantic.shrink_to_fit();
        expr_scopes.shrink_to_fit();
        expr_orders.shrink_to_fit();
        (
            BodyMap {
                root_scope,
                scopes,
                locals: decls,
                syntax_store,
                expr_scopes,
                expr_orders,
            },
            source_map,
        )
    }
}

impl ExprBuilder for BodyBuilder {
    fn root(&self) -> &AstNode {
        &self.ast_root
    }

    fn record_expr(&mut self, expr: Expr, range: NodeRange) -> ExprId {
        let expr_id = self.syntax_store.exprs.alloc(expr);
        let order = self.next_order();
        self.expr_orders.insert(expr_id, order);
        self.source_map.expr_ranges.insert(expr_id, range);
        self.expr_scopes.insert(expr_id, self.current_scope);
        expr_id
    }

    fn claim_range(&mut self, range: NodeRange, id: ExprId) {
        self.source_map.range_to_semantic.insert(range, SemanticId::Expr(id));
    }
}

impl TypeBuilder for BodyBuilder {
    fn alloc_type(&mut self, ty: TyName, node: Node) -> TyNameId {
        let ty_ref_id = self.syntax_store.types.alloc(ty);
        let range = NodeRange::from(&node);
        self.source_map.ty_ref_ranges.insert(ty_ref_id, range);
        self.source_map.range_to_semantic.insert(range, SemanticId::Type(ty_ref_id));
        ty_ref_id
    }
}
