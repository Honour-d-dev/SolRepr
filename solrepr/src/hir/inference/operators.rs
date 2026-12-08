//! Built-in operand legality: which operand types each operator admits, and the
//! result type when it does. These are the type system's rules — a non-value type
//! is rejected because no rule admits it.

use crate::hir::exprs::{BinaryOp, ExprId, UnaryOp};
use crate::hir::item_data::SemanticId;
use crate::hir::types::{LiteralKind, Primitive, Ty, TyKind, Visibility};
use crate::ir::def_map::TypeDefId;

use super::Inferer;

impl<'db, 'store> Inferer<'db, 'store> {
    pub(super) fn binary_operator_ty(&self, op: BinaryOp, left: Ty, right: Ty) -> Option<Ty> {
        let right_kind = right.kind(self.db);
        match left.kind(self.db) {
            TyKind::Primitive(primitive) => self.primitive_binary(op, primitive, left, right, &right_kind),
            TyKind::Literal(literal) => self.literal_binary(op, literal, left, right, &right_kind),
            TyKind::TypeDef(id) if id.is_contract_like() || matches!(id, TypeDefId::Enum(_)) => {
                if !is_comparison(op) {
                    return None;
                }
                self.common_ty(left, right).map(|_| self.boolean())
            }
            TyKind::FnPtr(_) | TyKind::Callable { .. } if matches!(op, BinaryOp::Eq | BinaryOp::Ne) => {
                // Only function-pointer-shaped values compare: an event or error is a
                // `Callable` too, with no visibility. solc 7641: internal ones don't compare.
                match (self.function_visibility(left), self.function_visibility(right)) {
                    (Some(Visibility::Internal), Some(Visibility::Internal)) => None,
                    (Some(_), Some(_)) => self.common_ty(left, right).map(|_| self.boolean()),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    pub(super) fn unary_operator_ty(&self, op: UnaryOp, operand: Ty) -> Option<Ty> {
        match (op, operand.kind(self.db)) {
            (UnaryOp::Not, TyKind::Primitive(Primitive::Boolean)) => Some(self.boolean()),
            (UnaryOp::Neg, TyKind::Primitive(Primitive::Int(_) | Primitive::Fixed(..) | Primitive::UFixed(..))) => Some(operand),
            (UnaryOp::BitNot, TyKind::Primitive(Primitive::Uint(_) | Primitive::Int(_) | Primitive::FixedBytes(_))) => Some(operand),
            (UnaryOp::Neg, TyKind::Literal(LiteralKind::Int { .. } | LiteralKind::Rational)) => Some(operand),
            (UnaryOp::BitNot, TyKind::Literal(LiteralKind::Int { .. })) => Some(operand),
            _ => None,
        }
    }

    pub(super) fn update_operator_ty(&self, operand: Ty) -> Option<Ty> {
        matches!(
            operand.kind(self.db),
            TyKind::Primitive(Primitive::Uint(_) | Primitive::Int(_) | Primitive::Fixed(..) | Primitive::UFixed(..))
        )
        .then_some(operand)
    }

    fn primitive_binary(&self, op: BinaryOp, primitive: Primitive, left: Ty, right: Ty, right_kind: &TyKind) -> Option<Ty> {
        match primitive {
            Primitive::Boolean => (matches!(right_kind, TyKind::Primitive(Primitive::Boolean))
                && matches!(op, BinaryOp::And | BinaryOp::Or | BinaryOp::Eq | BinaryOp::Ne))
            .then(|| self.boolean()),
            Primitive::Address | Primitive::AddressPayable => {
                if !is_comparison(op) {
                    return None;
                }
                self.common_ty(left, right).map(|_| self.boolean())
            }
            Primitive::Uint(_) | Primitive::Int(_) => self.integer_binary(op, left, right, right_kind),
            Primitive::FixedBytes(_) => self.fixed_bytes_binary(op, left, right, right_kind),
            Primitive::Fixed(..) | Primitive::UFixed(..) => self.fixed_point_binary(op, left, right),
            Primitive::Bytes | Primitive::String | Primitive::Undefined => None,
        }
    }

    fn integer_binary(&self, op: BinaryOp, left: Ty, right: Ty, right_kind: &TyKind) -> Option<Ty> {
        if is_logical(op) {
            return None;
        }
        if is_shift(op) || op == BinaryOp::Pow {
            return self.is_unsigned_integer(right_kind).then_some(left);
        }
        if !is_numeric_operand(right_kind) {
            return None;
        }
        let common = self.common_ty(left, right)?;
        if is_comparison(op) {
            return Some(self.boolean());
        }
        if is_bitwise(op) && !is_integer(&common.kind(self.db)) {
            return None;
        }
        Some(common)
    }

    fn fixed_bytes_binary(&self, op: BinaryOp, left: Ty, right: Ty, right_kind: &TyKind) -> Option<Ty> {
        if is_shift(op) {
            return self.is_unsigned_integer(right_kind).then_some(left);
        }
        if !is_comparison(op) && !is_bitwise(op) {
            return None;
        }
        let common = self.common_ty(left, right)?;
        if !matches!(common.kind(self.db), TyKind::Primitive(Primitive::FixedBytes(_))) {
            return None;
        }
        Some(if is_comparison(op) { self.boolean() } else { common })
    }

    fn fixed_point_binary(&self, op: BinaryOp, left: Ty, right: Ty) -> Option<Ty> {
        if (!is_arithmetic(op) && !is_comparison(op)) || !is_numeric_operand(&right.kind(self.db)) {
            return None;
        }
        let common = self.common_ty(left, right)?;
        Some(if is_comparison(op) { self.boolean() } else { common })
    }

    fn literal_binary(&self, op: BinaryOp, literal: LiteralKind, left: Ty, right: Ty, right_kind: &TyKind) -> Option<Ty> {
        match literal {
            LiteralKind::Int { neg, .. } => {
                if is_logical(op) {
                    return None;
                }
                // Two numeric literals: the evaluator is the rule — it owns the value and
                // the shift-amount/exponent checks, so `2 ** -1` folds to 1/2.
                if matches!(right_kind, TyKind::Literal(LiteralKind::Int { .. } | LiteralKind::Rational)) {
                    return Some(if is_comparison(op) { self.boolean() } else { left });
                }
                if is_shift(op) || op == BinaryOp::Pow {
                    return self
                        .is_unsigned_integer(right_kind)
                        .then(|| Ty::primitive(self.db, if neg { Primitive::Int(256) } else { Primitive::Uint(256) }));
                }
                // Against a typed operand a literal behaves as its mobile type, so the
                // integer rules decide — solc re-dispatches on the common type instead.
                self.integer_binary(op, left, right, right_kind)
            }
            // A fractional literal has no mobile integer type, so it only
            // combines with another literal; the evaluator decides the value.
            LiteralKind::Rational => {
                if is_logical(op) || !matches!(right_kind, TyKind::Literal(LiteralKind::Int { .. } | LiteralKind::Rational)) {
                    return None;
                }
                if is_comparison(op) {
                    return Some(self.boolean());
                }
                Some(left)
            }
            LiteralKind::String { .. } | LiteralKind::Hex { .. } => None,
        }
    }

    pub(super) fn invalid_binary_operator(&mut self, expr: ExprId, op: BinaryOp, left: Ty, right: Ty) -> Ty {
        self.fail(
            SemanticId::Expr(expr),
            format!(
                "operator `{op}` cannot be applied to `{}` and `{}`",
                left.display(self.db),
                right.display(self.db)
            ),
            Ty::invalid(self.db),
        )
    }

    pub(super) fn invalid_unary_operator(&mut self, expr: ExprId, op: &str, operand: Ty) -> Ty {
        self.fail(
            SemanticId::Expr(expr),
            format!("operator `{op}` cannot be applied to `{}`", operand.display(self.db)),
            Ty::invalid(self.db),
        )
    }

    fn common_ty(&self, left: Ty, right: Ty) -> Option<Ty> {
        Ty::common_ty(self.db, left, right)
    }

    fn boolean(&self) -> Ty {
        Ty::primitive(self.db, Primitive::Boolean)
    }

    fn is_unsigned_integer(&self, kind: &TyKind) -> bool {
        match kind {
            TyKind::Primitive(Primitive::Uint(_)) => true,
            TyKind::Literal(literal @ LiteralKind::Int { neg: false, .. }) => {
                matches!(literal.inferred_type(), Some(TyKind::Primitive(Primitive::Uint(_))))
            }
            _ => false,
        }
    }

    fn function_visibility(&self, ty: Ty) -> Option<Visibility> {
        match ty.kind(self.db) {
            TyKind::FnPtr(sig) => Some(sig.visibility),
            TyKind::Callable { callee, kind } => TyKind::fn_pointer(callee, kind, self.db).map(|sig| sig.visibility),
            _ => None,
        }
    }
}

fn is_comparison(op: BinaryOp) -> bool {
    matches!(
        op,
        BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Lt | BinaryOp::Gt | BinaryOp::Le | BinaryOp::Ge
    )
}

fn is_logical(op: BinaryOp) -> bool {
    matches!(op, BinaryOp::And | BinaryOp::Or)
}

fn is_bitwise(op: BinaryOp) -> bool {
    matches!(op, BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitXor)
}

fn is_shift(op: BinaryOp) -> bool {
    matches!(op, BinaryOp::Shl | BinaryOp::Shr)
}

fn is_arithmetic(op: BinaryOp) -> bool {
    matches!(op, BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod)
}

fn is_numeric_operand(kind: &TyKind) -> bool {
    matches!(
        kind,
        TyKind::Primitive(Primitive::Uint(_) | Primitive::Int(_) | Primitive::Fixed(..) | Primitive::UFixed(..))
            | TyKind::Literal(LiteralKind::Int { .. } | LiteralKind::Rational)
    )
}

fn is_integer(kind: &TyKind) -> bool {
    matches!(kind, TyKind::Primitive(Primitive::Uint(_) | Primitive::Int(_)))
}
