//! `try`/`catch` semantics: what a `try` may attempt, what its `returns` clause
//! must mirror, and which catch clauses are well formed.

use crate::hir::body_map::LocalId;
use crate::hir::exprs::{Expr, ExprId};
use crate::hir::item_data::SemanticId;
use crate::hir::resolution::{Callable, Resolution};
use crate::hir::types::{CallKind, Callee, Location, Primitive, Ty, Type, ViaTypeKind, Visibility};

use super::Inferer;

/// solc 5347 and 2536 spell the same rule: the attempt must be a call that can fail
/// at runtime.
const NOT_A_CALL: &str = "try can only be used with external function calls and contract creation calls";

impl<'db, 'store> Inferer<'db, 'store> {
    pub(super) fn check_try(&mut self, attempt: ExprId, attempt_ty: Ty, returns: Option<&[LocalId]>, clauses: &[ExprId]) {
        // The attempt's own check already spoke; a `try` error would stack on it.
        if attempt_ty.is_invalid(self.db) {
            return;
        }

        // solc 5347 — the attempt is a call expression, not a value.
        let Expr::Call { callee, .. } = &self.input.store.exprs[attempt] else {
            return self.fail(SemanticId::Expr(attempt), NOT_A_CALL, ());
        };
        // What the call selected — an overloaded callee has no single type.
        let selected = match self.tables.expr_resolution(attempt) {
            Some(Resolution::Callable(callable)) => Some(*callable),
            _ => self.callable_from_callee(self.tables.expr_ty(*callee)),
        };
        let Some(callable) = selected else {
            return self.fail(SemanticId::Expr(attempt), NOT_A_CALL, ());
        };
        // solc 2536 — the call must be a message call, a creation, or a delegatecall.
        if !self.is_tryable(&callable) {
            return self.fail(SemanticId::Expr(attempt), NOT_A_CALL, ());
        }

        self.check_returns(attempt, &callable, returns);
        self.check_catch_duplicates(clauses);
    }

    /// A `try` awaits a call that can revert: an external call, a contract creation,
    /// or a library delegatecall. A jump, an allocation, or a builtin cannot fail
    /// this way, so it is not awaitable.
    fn is_tryable(&self, callable: &Callable) -> bool {
        match callable.callee() {
            Callee::Constructor(_) => true,
            Callee::Function(id) => match callable.kind() {
                CallKind::External => true,
                // `L.f()` is a jump for an internal library function and a
                // delegatecall otherwise.
                CallKind::ViaType(ViaTypeKind::Library) => {
                    matches!(self.db.function_data(id).vis, Visibility::Public | Visibility::External)
                }
                _ => false,
            },
            // A getter is a message call only through an instance — `this.x()`, `c.x()`.
            Callee::Getter(_) => callable.kind() == CallKind::External,
            Callee::Allocation(_) | Callee::Builtin(_) | Callee::Error(_) | Callee::Event(_) | Callee::Modifier(_) => false,
        }
    }

    /// solc 2800/6509 — the returns clause mirrors the callee's return list exactly:
    /// the same count, and each declared type equal to the return type, not merely
    /// convertible to it.
    fn check_returns(&mut self, attempt: ExprId, callable: &Callable, returns: Option<&[LocalId]>) {
        let Some(returns) = returns else { return };
        let Ok(sig) = self.try_callable_sig(callable) else { return };

        if sig.returns.len() != returns.len() {
            return self.fail(
                SemanticId::Expr(attempt),
                format!(
                    "function returns {} values, but the returns clause has {} variables",
                    sig.returns.len(),
                    returns.len()
                ),
                (),
            );
        }
        for (local, expected) in returns.iter().zip(sig.returns.iter()) {
            let actual = self.tables.local_ty(*local);
            if actual != *expected {
                self.fail(
                    SemanticId::Local(*local),
                    format!(
                        "invalid type, expected `{}` but got `{}`",
                        expected.display(self.db),
                        actual.display(self.db)
                    ),
                    (),
                );
            }
        }
    }

    /// solc 5320/1036/6732 — at most one clause of each kind.
    fn check_catch_duplicates(&mut self, clauses: &[ExprId]) {
        let (mut low, mut error, mut panic) = (false, false, false);
        for clause in clauses {
            let Expr::CatchClause { name, .. } = &self.input.store.exprs[*clause] else {
                continue;
            };
            let (seen, message) = match name.as_deref() {
                None => (&mut low, "this try statement already has a low-level catch clause"),
                Some("Error") => (&mut error, "this try statement already has an \"Error\" catch clause"),
                Some("Panic") => (&mut panic, "this try statement already has a \"Panic\" catch clause"),
                // An unknown name is the clause's own error.
                Some(_) => continue,
            };
            if std::mem::replace(seen, true) {
                self.fail(SemanticId::Expr(*clause), message, ());
            }
        }
    }

    /// solc 6231/2943/1271/3542 — the clause taxonomy. A low-level clause takes no
    /// parameters or one `bytes memory`; `Error` takes exactly one `string memory`;
    /// `Panic` exactly one `uint256`.
    pub(super) fn check_catch_clause(&mut self, expr: ExprId, name: Option<&str>, params: &[LocalId]) {
        let memory = |primitive| Type::primitive(self.db, primitive).at_loc(self.db, Location::Memory);
        let (expected, message) = match name {
            // `catch ()` is legal and means "no parameters".
            None if params.is_empty() => return,
            None => (memory(Primitive::Bytes), "expected `catch (bytes memory …) { … }` or `catch { … }`"),
            Some("Error") => (memory(Primitive::String), "expected `catch Error(string memory …) { … }`"),
            Some("Panic") => (
                Type::primitive(self.db, Primitive::Uint(256)),
                "expected `catch Panic(uint256 …) { … }`",
            ),
            Some(_) => {
                return self.fail(
                    SemanticId::Expr(expr),
                    "invalid catch clause name — expected `catch (…)`, `catch Error(…)`, or `catch Panic(…)`",
                    (),
                );
            }
        };
        if params.len() != 1 || self.tables.local_ty(params[0]) != expected {
            self.fail(SemanticId::Expr(expr), message, ());
        }
    }
}
