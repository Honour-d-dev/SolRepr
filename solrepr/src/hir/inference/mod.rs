mod call_checker;
mod const_eval;
mod declarations;
mod lower;
mod operators;
mod tables;
mod try_checker;
mod usage;

use const_eval::{ConstCache, ConstError};
pub use const_eval::{ConstErrorKind, ConstValue, const_value};
use num_bigint::BigInt;
pub use tables::Inference;
use triomphe::Arc;
use usage::UsageContext;

use crate::hir::diagnostics::{DiagnosticAnchor, DiagnosticSink, SemanticDiagnostic};
use crate::hir::exprs::{BinaryOp, Expr, ExprId, NamedArg, UnaryOp};
use crate::hir::item_data::{SemanticId, VarData};
use crate::hir::resolution::{Field as ResolvedField, Resolution};
use crate::hir::resolver::Resolver;
use crate::hir::syntax_store::SemanticStore;
use crate::hir::types::Primitive::FixedBytes;
use crate::hir::types::{Location, Mutability, Primitive, RefKind, Ty, TyKind, Type, VariableKind};
use crate::ir::def_map::{DefId, TypeDefId};
use crate::salsa::HirDb;

/// Early short-circuit on an invalid type.
macro_rules! return_invalid {
    ($ty:expr, $db:expr) => {{
        let ty = $ty;
        if ty.is_invalid($db) {
            return ty;
        }
        ty
    }};
}
pub(crate) use return_invalid;

/// The single inference context: the def, its name-resolution context, and
/// the accumulated tables. It reads content only — never a source map — so a
/// reflow cannot invalidate inference. Implementation is split across the
/// sibling namespaces by responsibility, all `impl Inferer`.
pub struct Inferer<'db, 'store> {
    db: &'db dyn HirDb,
    def: DefId,
    input: SemanticStore<'store>,
    tables: Inference,
    const_cache: ConstCache,
    sink: DiagnosticSink,
    resolver: Resolver<'db>,

    /// The mutability the def declares. A modifier declares none but still
    /// accumulates an effect for the functions that inline it.
    mutability: Option<Mutability>,
    /// Accumulated state-mutability effect (`Pure < View < NonPayable`).
    effective_mutability: Mutability,
    /// Ambient usage permission; scoped by `Inferer::infer_in`.
    context: UsageContext,
}

impl<'db, 'store> Inferer<'db, 'store> {
    pub fn run(db: &'db dyn HirDb, def: DefId, input: SemanticStore<'store>) -> Inference {
        let mut inferer = Self::new(db, def, input);
        inferer.check_definition();
        inferer.infer_all();
        inferer.finish()
    }

    /// The declaration phase: the locals and types a signature needs, without
    /// the header's expressions. A callable's modifier invocations are body
    /// phase — resolving them here would make a signature depend on the member
    /// map that is asking for it.
    pub fn run_signature(db: &'db dyn HirDb, def: DefId, input: SemanticStore<'store>) -> Inference {
        let mut inferer = Self::new(db, def, input);
        inferer.infer_declarations();
        inferer.finish()
    }

    fn new(db: &'db dyn HirDb, def: DefId, input: SemanticStore<'store>) -> Self {
        // No source map means a declaration-context query: declaring scopes only.
        let resolver = if input.expr_scopes.is_some() {
            Resolver::build(db, def)
        } else {
            Resolver::for_declaration(db, def)
        };
        Self {
            db,
            def,
            input,
            tables: Inference::empty(),
            const_cache: ConstCache::new(),
            sink: DiagnosticSink::default(),
            resolver,
            mutability: match def {
                DefId::Function(id) => Some(db.function_data(id).mutability),
                _ => None,
            },
            effective_mutability: Mutability::Pure,
            context: UsageContext::Empty,
        }
    }

    fn finish(mut self) -> Inference {
        self.sink.extend(self.resolver.finish_diagnostics().iter());
        self.tables.effect = self.effective_mutability;
        self.tables.diagnostics = self.sink.finish();
        self.tables
    }

    fn infer_all(&mut self) {
        self.infer_declarations();

        // Reverse arena order: lowering allocates a child before its parent.
        for (expr_id, _) in self.input.store.exprs.iter().rev() {
            if self.tables.try_expr_ty(expr_id).is_none() {
                self.check_rvalue(expr_id);
            }
        }

        // Types lower last: their locations come from the attached expression.
        for (ty_ref_id, _) in self.input.store.types.iter().rev() {
            self.lower_type(ty_ref_id, false);
        }
    }

    fn infer_declarations(&mut self) {
        if let Some(locals) = self.input.locals {
            for (local_id, _) in locals.iter() {
                let ty = self.infer_local(local_id);
                self.tables.set_local(local_id, ty);
                if let Some(init) = locals[local_id].init() {
                    self.expect_assignable(init, ty);
                }
            }
        }

        if let Some(fields) = self.input.fields {
            for (field_id, _) in fields.iter() {
                let ty = self.infer_field(field_id);
                self.tables.set_field(field_id, ty);
            }
        }

        if let Some(variants) = self.input.variants {
            for (variant_id, _) in variants.iter() {
                let ty = self.infer_variant();
                self.tables.set_variant(variant_id, ty);
            }
        }
    }

    #[inline]
    fn is_current(&self, def: DefId) -> bool {
        def == self.def
    }

    /// Can cycle — callers must check [`Self::is_current`] first.
    fn inference(&self, def: DefId) -> Arc<Inference> {
        self.db.inference(def)
    }

    fn report<R>(&mut self, diagnostic: SemanticDiagnostic, recovery: R) -> R {
        self.sink.push(diagnostic);
        recovery
    }

    fn fail<R>(&mut self, id: SemanticId, message: impl Into<String>, recovery: R) -> R {
        self.fail_at(DiagnosticAnchor::token(self.def, id), message, recovery)
    }

    fn fail_at<R>(&mut self, anchor: DiagnosticAnchor, message: impl Into<String>, recovery: R) -> R {
        self.report(
            SemanticDiagnostic::InferenceFailure {
                anchor,
                message: message.into(),
            },
            recovery,
        )
    }

    fn is_literal(db: &dyn HirDb, ty: Ty) -> bool {
        matches!(ty.kind(db), TyKind::Literal(_))
    }

    /// Infers `expr` as a value and asserts it converts to `expected`, poisoning
    /// on failure. Skipped when either side is invalid — it already owns a diagnostic.
    pub(super) fn expect_assignable(&mut self, expr: ExprId, expected: impl Into<Ty>) -> Ty {
        let expected = expected.into();
        let actual = self.check_rvalue(expr);
        if expected.is_invalid(self.db) || actual.is_invalid(self.db) {
            return actual;
        }
        if actual.implicitly_converts_to(expected, self.db).is_none() {
            return self.report(
                SemanticDiagnostic::TypeMismatch {
                    def: self.def,
                    expr,
                    expected,
                    actual,
                },
                Ty::invalid(self.db),
            );
        }
        actual
    }

    // ── Expression resolution ────────────────────────────────────────────

    fn infer_resolution(&mut self, expr: ExprId, resolution: Resolution) -> Ty {
        self.tables.set_expr_resolution(expr, resolution.clone());
        let ty = self.resolution_ty(expr, &resolution);
        self.check_resolution_mutability(expr, &resolution, ty);
        ty
    }

    /// The type a resolution denotes, split from [`Self::infer_resolution`] because the mutability
    /// charge needs it to tell a storage pointer from a bound storage reference.
    fn resolution_ty(&mut self, expr: ExprId, resolution: &Resolution) -> Ty {
        match resolution {
            Resolution::Local(local) => self
                .tables
                .locals
                .get(local.id)
                .copied()
                .unwrap_or_else(|| Type::invalid(self.db))
                .ty(),
            Resolution::Var(var_def) => {
                let var_def = *var_def;
                let data = if let DefId::Var(id) = var_def {
                    self.db.var_data(id)
                } else {
                    return self.fail(
                        SemanticId::Expr(expr),
                        "variable resolution points to a non-variable",
                        Ty::invalid(self.db),
                    );
                };
                let ty = if self.is_current(var_def) {
                    // The declaration-site occurrence is the only entry point for a
                    // variable's declaration checks; any other self-resolution
                    // (`uint a = a`) is an illegal self-read.
                    if self.input.store.name == Some(expr) {
                        self.check_var_declaration(var_def, &data)
                    } else {
                        return self.fail(
                            SemanticId::Expr(expr),
                            "a variable's declaration cannot reference the variable itself",
                            Ty::invalid(self.db),
                        );
                    }
                } else {
                    self.inference(var_def).ty(data.ty_ref)
                };
                ty.ty().upcast_from_kind(self.db, data.kind)
            }
            Resolution::Callable(callable) => self.callable_type(callable),
            Resolution::Callables(_) => Ty::new(self.db, TyKind::Overload),
            // An invalid type name stays contagious.
            Resolution::Type(ty) if ty.is_invalid(self.db) => Ty::invalid(self.db),
            Resolution::Type(ty) => Ty::new(self.db, TyKind::Type(*ty)),
            Resolution::Module(file) => Ty::new(self.db, TyKind::Module(*file)),
            Resolution::MetaType(ty) => Ty::new(self.db, TyKind::Meta(*ty)),
            Resolution::Builtin(object) => Ty::new(self.db, TyKind::Builtin(*object)),
            Resolution::This(def) => match TypeDefId::try_from(*def) {
                Ok(id) if id.is_contract_like() => Ty::new(self.db, TyKind::TypeDef(id)),
                _ => self.fail(
                    SemanticId::Expr(expr),
                    "`this` does not name a contract, interface, or library",
                    Ty::invalid(self.db),
                ),
            },
            Resolution::Super(def) => match def {
                DefId::Contract(id) => Ty::new(self.db, TyKind::Super(*id)),
                _ => self.fail(SemanticId::Expr(expr), "super resolution is not a contract", Ty::invalid(self.db)),
            },
            Resolution::Literal(literal) => literal.ty(self.db),
            Resolution::Variant(variant) => Ty::new(self.db, TyKind::TypeDef(variant.enum_id.into())),
            Resolution::Field(field) => match field {
                ResolvedField::Builtin(builtin) => builtin.ty(self.db).ty(),
                ResolvedField::Struct(owner, field_id) => {
                    let (owner, field_id) = (*owner, *field_id);
                    let field_ty = if self.is_current(owner) {
                        let fields = self.input.fields.expect("a struct owner has a field arena");
                        self.lower_type(fields[field_id].ty_ref, false)
                    } else {
                        self.inference(owner).field_ty(field_id)
                    };
                    field_ty.ty()
                }
            },
        }
    }

    /// A variable's declaration checks: the constant-type rule, initializer assignability,
    /// `constant` folding, and the uninitialized-`constant` error.
    fn check_var_declaration(&mut self, var_def: DefId, data: &VarData) -> Type {
        // The only entry point is a variable's declaration-site occurrence.
        let DefId::Var(var_id) = var_def else {
            return Type::invalid(self.db);
        };
        // The initializer is checked against the type the variable *binds* — a state variable's
        // slot, so an array initializer is a copy into storage.
        let declared = self.lower_type(data.ty_ref, false).upcast_from_kind(self.db, data.kind);
        // solc's constant-type rule (9259) is terminal: it replaces the initializer and
        // uninitialized checks.
        if data.kind == VariableKind::Const && !declared.is_invalid(self.db) && !declared.peel_loc(self.db).kind(self.db).is_constant_type()
        {
            return self.fail_at(
                DiagnosticAnchor::def(var_def),
                "Only constants of value type and byte array type are implemented.",
                declared,
            );
        }
        // An interface declares no variables, constants included. The def map
        // owns that rule (`ir::membership`) and drops the name, so the
        // declaration already carries its diagnostic; the initializer is not
        // worth checking on a declaration that cannot exist.
        if let Some(DefId::Interface(_)) = self.db.container(var_def) {
            return declared;
        }
        match data.init {
            Some(init) => {
                let init_ty = self.expect_assignable(init, declared);
                if data.kind == VariableKind::Const
                    && let Err(kind) = self.db.const_value(var_id)
                {
                    // The query drops the failing expression, so re-evaluate on the
                    // error path to anchor a nested failure where it happened.
                    let error = self.eval_const(init).err().unwrap_or(ConstError { expr: init, kind });
                    // An untypeable initializer already owns its diagnostic; report
                    // only what the type level cannot see (cycles, fold errors).
                    if !init_ty.is_invalid(self.db) || !matches!(error.kind, ConstErrorKind::NotConstant | ConstErrorKind::Foreign) {
                        self.report_const_error(error, "initial value must be a compile-time constant");
                    }
                }
            }
            None if data.kind == VariableKind::Const => {
                self.fail_at(DiagnosticAnchor::def(var_def), "Uninitialized \"constant\" variable.", ());
            }
            None => {}
        }
        declared
    }

    /// Types `expr` with no demand of its own, memoized in the tables.
    fn infer_expr(&mut self, expr: ExprId) -> Ty {
        if let Some(result) = self.tables.try_expr_ty(expr) {
            return result;
        }
        let result = self.infer_expr_uncached(expr);
        self.tables.set_expr_ty(expr, result);
        result
    }

    /// Name → resolution → type.
    fn infer_expr_uncached(&mut self, expr: ExprId) -> Ty {
        match self.input.store.exprs[expr].clone() {
            Expr::Ident(name) => {
                let scope = self.input.expr_scopes.and_then(|map| map.get(expr).copied());
                let order = self.input.expr_orders.and_then(|map| map.get(expr).copied()).unwrap_or_default();
                let is_self_name = self.input.store.name == Some(expr);
                let resolved = self.resolver.resolve_name_at(&name, scope, order, expr, is_self_name);
                let Some(resolution) = resolved else {
                    return Ty::invalid(self.db);
                };
                self.infer_resolution(expr, resolution)
            }
            Expr::Literal(literal) => self.infer_resolution(expr, Resolution::Literal(literal)),
            Expr::Binary { op, left, right } => {
                let left_type = return_invalid!(self.infer_expr(left), self.db);
                let right_type = return_invalid!(self.infer_expr(right), self.db);
                let Some(result) = self.binary_operator_ty(op, left_type, right_type) else {
                    return self.invalid_binary_operator(expr, op, left_type, right_type);
                };
                // A comparison's value is bool regardless of how the operands fold.
                if matches!(
                    op,
                    BinaryOp::And | BinaryOp::Or | BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Lt | BinaryOp::Gt | BinaryOp::Le | BinaryOp::Ge
                ) {
                    return result;
                }
                let right_literal = Self::is_literal(self.db, right_type);
                if Self::is_literal(self.db, left_type) && right_literal {
                    return match self.eval_const(expr) {
                        Ok(value) => value
                            .literal_kind()
                            .map_or(Ty::invalid(self.db), |kind| Ty::new(self.db, TyKind::Literal(kind))),
                        Err(error) => {
                            self.report_const_error(error, "operator is not defined on these literals");
                            Ty::invalid(self.db)
                        }
                    };
                }
                // A typed dividend with a literal divisor is the only division the
                // fold does not reach: `1 / 0` is const eval's own zero divisor.
                if right_literal && matches!(op, BinaryOp::Div | BinaryOp::Mod) {
                    match self.eval_const(right) {
                        Ok(value) if value.is_zero() => {
                            return self.fail(
                                SemanticId::Expr(expr),
                                if matches!(op, BinaryOp::Mod) {
                                    "Modulo by zero."
                                } else {
                                    "Division by zero."
                                },
                                Ty::invalid(self.db),
                            );
                        }
                        Ok(_) => {}
                        Err(error) => self.report_const_error(error, "the divisor must be a constant"),
                    }
                }
                result
            }
            Expr::Ternary { cond, then, els } => {
                let expected = Ty::primitive(self.db, Primitive::Boolean);
                return_invalid!(self.expect_assignable(cond, expected), self.db);

                let then_ty = return_invalid!(self.infer_expr(then), self.db);
                let else_ty = return_invalid!(self.infer_expr(els), self.db);

                if let Some(common) = Ty::common_ty(self.db, then_ty, else_ty) {
                    common
                } else {
                    self.report(
                        SemanticDiagnostic::TypeMismatch {
                            def: self.def,
                            expr: els,
                            expected: then_ty,
                            actual: else_ty,
                        },
                        Ty::invalid(self.db),
                    )
                }
            }
            Expr::Unary { op, arg } => match op {
                // `delete x` resets the lvalue, so it is a write and nothing more.
                UnaryOp::Delete => {
                    self.check_lvalue(arg, None);
                    Ty::void(self.db)
                }
                op => {
                    let arg_ty = self.check_rvalue(arg);
                    let Some(result) = self.unary_operator_ty(op, arg_ty) else {
                        return self.invalid_unary_operator(expr, op.as_str(), arg_ty);
                    };
                    if !Self::is_literal(self.db, arg_ty) {
                        return result;
                    }
                    match self.eval_const(expr) {
                        Ok(value) => value
                            .literal_kind()
                            .map_or(Ty::invalid(self.db), |kind| Ty::new(self.db, TyKind::Literal(kind))),
                        Err(error) => {
                            self.report_const_error(error, "operator is not defined on this literal");
                            Ty::invalid(self.db)
                        }
                    }
                }
            },
            Expr::Update { op, arg } => {
                let ty = self.check_lvalue(arg, None);
                // The lvalue rule already spoke; do not add an operator error on top.
                if ty.is_invalid(self.db) || self.lvalue_verdict(arg).is_err() || self.is_storage_pointer(ty) {
                    return ty;
                }
                if self.update_operator_ty(ty).is_none() {
                    return self.invalid_unary_operator(expr, op.as_str(), ty);
                }
                ty
            }
            Expr::Assign { lhs, rhs, op } => {
                // The replacement is inferred first: its type is what the lhs
                // is checked against, and a storage-pointer rebind needs it.
                let rhs_ty = self.check_rvalue(rhs);
                let lhs_ty = self.check_lvalue(lhs, op.is_none().then_some(rhs_ty));
                let Some(op) = op else {
                    return_invalid!(self.expect_assignable(rhs, lhs_ty), self.db);
                    return lhs_ty;
                };
                if lhs_ty.is_invalid(self.db) || rhs_ty.is_invalid(self.db) {
                    return Ty::invalid(self.db);
                }
                if self.binary_operator_ty(op, lhs_ty, rhs_ty).is_none() {
                    return self.invalid_binary_operator(expr, op, lhs_ty, rhs_ty);
                }
                // A shift keeps the target's type: `uint8 x; x <<= uint256(3)`
                // needs no narrowing of the amount.
                if matches!(op, BinaryOp::Shl | BinaryOp::Shr) {
                    return lhs_ty;
                }
                return_invalid!(self.expect_assignable(rhs, lhs_ty), self.db);
                lhs_ty
            }
            Expr::ArrayAccess { base, index } => {
                let base_type = return_invalid!(self.infer_in(base, self.base_context()), self.db);
                match base_type.peel_loc(self.db).kind(self.db) {
                    // Array-type syntax in expression position, e.g. `uint256[]`, in `abi.decode(x, (uint256[]))`
                    TyKind::Type(elem) => {
                        let size = match index {
                            Some(size) => match self.const_size(size) {
                                Some(size) => Some(size),
                                None => return Ty::invalid(self.db),
                            },
                            None => None,
                        };
                        let ty = Type::array(self.db, elem, size);
                        self.infer_resolution(expr, Resolution::Type(ty)) //@TODO infer the type directly
                    }
                    kind => {
                        let Some(index) = index else {
                            return self.fail(SemanticId::Expr(expr), "array access requires an index", Ty::invalid(self.db));
                        };
                        // The index is rvalue even when the access is in lvalue,
                        // so a state read there still counts.
                        let index_ty = return_invalid!(self.infer_in(index, UsageContext::Empty), self.db);
                        let expected = match kind {
                            TyKind::Array { .. } | TyKind::Primitive(Primitive::Bytes) | TyKind::Primitive(FixedBytes(_)) => {
                                Some(Ty::primitive(self.db, Primitive::Uint(256)))
                            }
                            TyKind::Mapping { key, .. } => Some(key.upcast(self.db).ty()),
                            _ => None,
                        };
                        if let Some(expected) = expected
                            && index_ty.implicitly_converts_to(expected, self.db).is_none()
                        {
                            return self.report(
                                SemanticDiagnostic::TypeMismatch {
                                    def: self.def,
                                    expr: index,
                                    expected,
                                    actual: index_ty,
                                },
                                Ty::invalid(self.db),
                            );
                        }

                        match kind {
                            TyKind::Array { elem, .. } => match base_type.loc(self.db) {
                                Some(loc) => elem.upcast_from(self.db, loc).ty(),
                                None => self.fail(SemanticId::Expr(expr), "array has no data location", Ty::invalid(self.db)),
                            },
                            TyKind::Mapping { value, .. } => value.upcast_from(self.db, Location::Storage(RefKind::Reference)).ty(),
                            TyKind::Primitive(Primitive::Bytes) | TyKind::Primitive(FixedBytes(_)) => Ty::primitive(self.db, FixedBytes(1)),
                            ty => self.fail(
                                SemanticId::Expr(expr),
                                format!("type `{}` cannot be indexed", ty.display(self.db)),
                                Ty::invalid(self.db),
                            ),
                        }
                    }
                }
            }
            Expr::Slice { base, from, to } => {
                let base_ty = return_invalid!(self.infer_expr(base), self.db);
                // The bounds are checked as `uint256` values —
                // `expect_assignable` already re-establishes rvalue context.
                let uint256 = Ty::primitive(self.db, Primitive::Uint(256));
                for bound in [from, to].into_iter().flatten() {
                    self.expect_assignable(bound, uint256);
                }
                // solc's TypeType check — a type name can't be sliced.
                if matches!(base_ty.kind(self.db), TyKind::Type(_)) {
                    return self.fail(SemanticId::Expr(expr), "Types cannot be sliced.", Ty::invalid(self.db));
                }
                // A nested slice unwraps to the array it slices.
                let array_ty = match base_ty.kind(self.db) {
                    TyKind::Slice(inner) => inner.ty(),
                    _ => base_ty,
                };
                let kind = array_ty.peel_loc(self.db).kind(self.db);
                match kind {
                    TyKind::Array { .. } | TyKind::Primitive(Primitive::Bytes | Primitive::String) => {}
                    _ => {
                        return self.fail(
                            SemanticId::Expr(expr),
                            "Index range access is only possible for arrays and array slices.",
                            Ty::invalid(self.db),
                        );
                    }
                }
                if array_ty.loc(self.db) != Some(Location::Calldata) || !kind.is_dynamically_sized() {
                    self.fail(
                        SemanticId::Expr(expr),
                        "Index range access is only supported for dynamic calldata arrays.",
                        (),
                    );
                } else if let TyKind::Array { elem, .. } = kind
                    && elem.is_dynamically_encoded(self.db)
                {
                    self.fail(
                        SemanticId::Expr(expr),
                        "Index range access is not supported for arrays with dynamically encoded base types.",
                        (),
                    );
                }
                // solc keeps the slice type even when checks failed;
                // the "… slice is not implicitly convertible" cascade is intentional.
                let base = array_ty.narrow(self.db).expect("an array type is nameable");
                Ty::new(self.db, TyKind::Slice(base))
            }
            Expr::InlineArray(elems) => {
                // solc's rule: the first element's *mobile type* seeds the
                // deduction, then each later element merges through `common_ty`.
                let mut common: Option<Ty> = None;
                for elem in elems.iter().copied() {
                    let elem_ty = return_invalid!(self.infer_expr(elem), self.db);
                    common = match common {
                        None => Some(elem_ty.mobile_ty(self.db)),
                        Some(acc) => match Ty::common_ty(self.db, acc, elem_ty) {
                            Some(common) => Some(common),
                            None => {
                                return self.fail(
                                    SemanticId::Expr(expr),
                                    "Unable to deduce common type for array elements.",
                                    Ty::invalid(self.db),
                                );
                            }
                        },
                    };
                }
                let Some(common) = common else {
                    return self.fail(
                        SemanticId::Expr(expr),
                        "Unable to deduce common type for array elements.",
                        Ty::invalid(self.db),
                    );
                };
                let Some(elem) = common.narrow(self.db) else {
                    return self.fail(
                        SemanticId::Expr(expr),
                        "Unable to deduce nameable type for array elements. Try adding explicit type conversion for the first element.",
                        Ty::invalid(self.db),
                    );
                };
                let array = Type::array(self.db, elem, Some(BigInt::from(elems.len())));
                array.at_loc(self.db, Location::Memory).ty()
            }
            Expr::Member { obj, prop } => {
                let obj_ty = self.infer_in(obj, self.base_context());
                let obj_ty = return_invalid!(obj_ty, self.db);
                let resolution = self.resolver.lookup_member_at(obj_ty, &prop, expr);
                let Some(resolution) = resolution else {
                    return Ty::invalid(self.db);
                };
                let ty = self.infer_resolution(expr, resolution);
                match self.tables.expr_resolution(expr) {
                    Some(Resolution::Field(ResolvedField::Struct(..))) => {
                        let Some(loc) = obj_ty.loc(self.db) else {
                            return self.fail(SemanticId::Expr(expr), "struct has no data location", Ty::invalid(self.db));
                        };
                        ty.upcast_from(self.db, loc)
                    }
                    _ => ty,
                }
            }
            Expr::MetaType(inner) => {
                // `type(T)` — the inner expression must infer a type prop.
                let inner_ty = self.infer_expr(inner);
                match inner_ty.kind(self.db) {
                    TyKind::Type(name) => self.infer_resolution(expr, Resolution::MetaType(name)),
                    _ => self.fail(
                        SemanticId::Expr(expr),
                        "metatype expression requires a type name",
                        Ty::invalid(self.db),
                    ),
                }
            }
            Expr::New { ty } => {
                let ty_expr_ty = self.infer_expr(ty);
                self.check_new(expr, ty_expr_ty)
            }
            Expr::Call { callee, args } => match self.named_group(&args) {
                Some(named_args) => self.infer_named_call_expr(expr, callee, &named_args),
                None => self.infer_call_expr(expr, callee, &args),
            },
            Expr::ModifierInv(call) => self.check_modifier(call),
            Expr::Emit(call) => self.check_emit(call),
            Expr::Revert(call) => self.check_revert(call),
            Expr::Return(value) => {
                if let Some(value) = value {
                    self.check_return(value);
                } else if self.def_returns().is_some_and(|returns| !returns.is_empty()) {
                    self.fail(SemanticId::Expr(expr), "return arguments required", ());
                }
                Ty::void(self.db)
            }
            // The attempt is a child expression — the arena order has already typed it.
            Expr::Try { attempt, returns, clauses } => {
                let attempt_ty = self.infer_expr(attempt);
                self.check_try(attempt, attempt_ty, returns.as_deref(), &clauses);
                Ty::void(self.db)
            }
            // A clause checks its own shape; the try checks what needs all clauses.
            Expr::CatchClause { name, params } => {
                self.check_catch_clause(expr, name.as_deref(), &params);
                Ty::void(self.db)
            }
            Expr::CallOptions { callee, options } => {
                let callee_ty = self.infer_expr(callee);
                self.check_call_options(expr, callee, callee_ty, &options)
            }
            // A paren is its inner expression in place: the type flows up and it names
            // nothing of its own. What an invalid type means is the consumer's to decide.
            Expr::Paren { inner } => self.infer_expr(inner),
            Expr::Tuple(elems) => {
                let mut components: Vec<Option<Ty>> = Vec::with_capacity(elems.len());
                for (index, elem) in elems.iter().copied().enumerate() {
                    if let Some(elem) = elem {
                        // Each component of a destructuring target is its own lvalue.
                        let context = match self.context {
                            UsageContext::Lvalue(value) => UsageContext::Lvalue(self.tuple_component(value, index)),
                            other => other,
                        };
                        let elem_ty = self.infer_in(elem, context);
                        match elem_ty.kind(self.db) {
                            TyKind::Invalid => return Ty::invalid(self.db),
                            TyKind::Void => {
                                return self.fail(SemanticId::Expr(elem), "tuple component cannot be empty", Ty::invalid(self.db));
                            }
                            _ => components.push(Some(elem_ty)),
                        }
                    } else {
                        // A hole is not a component, but it is a legal skip in a
                        // destructuring target — the only place a tuple is written with one.
                        if !matches!(self.context, UsageContext::Lvalue(_)) {
                            self.fail(SemanticId::Expr(expr), "tuple component cannot be empty", ());
                        }
                        components.push(None);
                    };
                }
                match components.as_slice() {
                    // `()` — no components at all.
                    [] => Ty::void(self.db),
                    _ => Ty::tuple_from(self.db, components.into_boxed_slice()),
                }
            }
            Expr::NamedArgs(named) => {
                for arg in named.iter() {
                    self.check_rvalue(arg.value);
                }
                Ty::void(self.db)
            }
            // A named-argument label is never a value: it is reachable only
            // through the call it labels, where the checker binds it.
            Expr::Key(_) => Ty::invalid(self.db),
            Expr::Path(path) => {
                let Some(file) = self.db.resolve_to_file(self.def.file(), &path) else {
                    return self.fail(
                        SemanticId::Expr(expr),
                        format!("unable to resolve path `{path}`"),
                        Ty::invalid(self.db),
                    );
                };
                self.infer_resolution(expr, Resolution::Module(file))
            }
        }
    }

    // ── Call orchestration ───────────────────────────────────────────────

    fn infer_call_expr(&mut self, call: ExprId, callee: ExprId, args: &[ExprId]) -> Ty {
        let callee_ty = self.infer_in(callee, UsageContext::Callee);
        if let Some(intrinsic) = self.intrinsic_callee(callee, callee_ty) {
            return self.infer_intrinsic_call_expr(call, intrinsic, args);
        }
        let Some(arg_types) = self.infer_args(args.iter().copied()) else {
            return Ty::invalid(self.db);
        };
        self.check_positional_call(call, callee, callee_ty, args, &arg_types)
    }

    fn infer_named_call_expr(&mut self, call: ExprId, callee: ExprId, args: &[NamedArg]) -> Ty {
        let callee_ty = self.infer_in(callee, UsageContext::Callee);
        if let Some(invalid) = self.check_duplicate_named(call, args) {
            return invalid;
        }
        let Some(arg_types) = self.infer_args(args.iter().map(|arg| arg.value)) else {
            return Ty::invalid(self.db);
        };
        self.check_named_call(call, callee, callee_ty, args, &arg_types)
    }

    fn infer_args(&mut self, args: impl IntoIterator<Item = ExprId>) -> Option<Vec<Ty>> {
        let iter = args.into_iter();
        let mut arg_types = Vec::with_capacity(iter.size_hint().0);
        for arg in iter {
            let ty = self.check_rvalue(arg);
            if ty.is_invalid(self.db) {
                return None;
            }
            arg_types.push(ty);
        }
        Some(arg_types)
    }
}
