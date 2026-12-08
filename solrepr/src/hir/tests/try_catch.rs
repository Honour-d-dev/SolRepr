use super::*;

/// The happy path: an external call with a matching returns clause, every catch
/// clause shape, and a creation. All of it compiles under solc 0.8.33.
#[test]
fn try_catch_accepts_every_legal_shape() {
    for source in [
        r#"contract C {
            function g() external returns (uint256) { return 1; }
            function f() external {
                try this.g() returns (uint256 v) { uint256 x = v; }
                catch Error(string memory reason) { string memory r = reason; }
                catch Panic(uint256 code) { uint256 c = code; }
                catch (bytes memory data) { bytes memory d = data; }
            }
        }"#,
        // The bare low-level clause is the other spelling of the same kind.
        r#"contract C {
            function g() external returns (uint256) { return 1; }
            function f() external { try this.g() { } catch { } }
        }"#,
        // No returns clause on a returning callee: the values are ignored.
        r#"contract C {
            function g() external returns (uint256) { return 1; }
            function f() external { try this.g() { } catch { } }
        }"#,
        // A creation attempt returns the new contract.
        r#"contract D { constructor(uint256) { } }
            contract C { function f() external { try new D(1) returns (D d) { D x = d; } catch { } } }"#,
        // Call options reach the attempt.
        r#"contract C {
            function g() external payable returns (uint256) { return 1; }
            function f() external payable { try this.g{value: 1}() returns (uint256 v) { } catch { } }
        }"#,
        // `catch ()` and `returns ()` are written-but-empty, not absent.
        r#"contract C {
            function g() external returns (uint256) { return 1; }
            function f() external { try this.g() returns (uint256) { } catch () { } }
        }"#,
        // A public getter is an external call.
        r#"contract C {
            uint256 public x;
            function f() external { try this.x() returns (uint256 v) { } catch { } }
        }"#,
        // An overloaded callee selects first; the selection is what the try awaits.
        r#"contract C {
            function g(uint256) external returns (uint256) { return 1; }
            function g(bool) external returns (uint256) { return 1; }
            function f() external { try this.g(1) returns (uint256 v) { } catch { } }
        }"#,
    ] {
        let (db, file) = make_test_db(source);
        let diagnostics = collect_diagnostics(&db, file);
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
    }
}

/// solc 5347/2536: only a call that can revert at runtime may be attempted — an
/// external call, a creation, or a library delegatecall.
#[test]
fn a_try_attempt_must_be_a_call_that_can_fail_at_runtime() {
    for source in [
        // Not a call at all.
        "contract C { function f() external { try 1 { } catch { } } }",
        "contract C { function f(uint256 a, uint256 b) external { try a + b { } catch { } } }",
        "contract C { function f() external { try (this.g) { } catch { } } function g() external { } }",
        // A jump: an internal call.
        r#"contract C {
            function h() internal returns (uint256) { return 1; }
            function f() external { try h() { } catch { } }
        }"#,
        // A jump: an internal library function.
        r#"library L { function h() internal pure returns (uint256) { return 1; } }
            contract C { function f() external { try L.h() { } catch { } } }"#,
        // An allocation is not a creation.
        "contract C { function f() external { try new uint256[](3) { } catch { } } }",
        // A builtin is not an external call.
        r#"contract C {
            function f(address target) external {
                try target.call("") { } catch { }
            }
        }"#,
    ] {
        let (db, file) = make_test_db(source);
        let diagnostics = collect_diagnostics(&db, file);
        assert!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic.message.contains("try can only be used with external function calls")),
            "{source}: {diagnostics:?}"
        );
    }

    // A public library function is a delegatecall, so it can be attempted.
    let (db, file) = make_test_db(
        r#"library L { function h() public pure returns (uint256) { return 1; } }
            contract C { function f() external { try L.h() returns (uint256 v) { } catch { } } }"#,
    );
    let diagnostics = collect_diagnostics(&db, file);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
}

/// solc 2800/6509: the returns clause mirrors the callee's returns — the same
/// count, and each type equal rather than convertible.
#[test]
fn the_returns_clause_mirrors_the_callee_returns() {
    for (source, needle) in [
        (
            r#"contract C {
                function g() external returns (uint256) { return 1; }
                function f() external { try this.g() returns (uint256 a, uint256 b) { } catch { } }
            }"#,
            "function returns 1 values, but the returns clause has 2 variables",
        ),
        (
            r#"contract C {
                function g() external { }
                function f() external { try this.g() returns (uint256 v) { } catch { } }
            }"#,
            "function returns 0 values, but the returns clause has 1 variables",
        ),
        (
            r#"contract C {
                function g() external returns (uint256) { return 1; }
                function f() external { try this.g() returns () { } catch { } }
            }"#,
            "but the returns clause has 0 variables",
        ),
        (
            r#"contract C {
                function g() external returns (uint256) { return 1; }
                function f() external { try this.g() returns (bool v) { } catch { } }
            }"#,
            "invalid type, expected `uint256` but got `bool`",
        ),
        // Equality, not conversion: `uint8` does not mirror a `uint256` return.
        (
            r#"contract C {
                function g() external returns (uint256) { return 1; }
                function f() external { try this.g() returns (uint8 v) { } catch { } }
            }"#,
            "invalid type, expected `uint256` but got `uint8`",
        ),
    ] {
        let (db, file) = make_test_db(source);
        let diagnostics = collect_diagnostics(&db, file);
        assert!(
            diagnostics.iter().any(|diagnostic| diagnostic.message.contains(needle)),
            "{source}: {diagnostics:?}"
        );
    }
}

/// solc 6231/2943/1271/3542: each clause kind has one parameter shape, and the
/// name selects the kind.
#[test]
fn catch_clauses_have_one_legal_shape_each() {
    for source in [
        r#"contract C {
            function g() external returns (uint256) { return 1; }
            function f() external { try this.g() { } catch Error(uint256 code) { } }
        }"#,
        r#"contract C {
            function g() external returns (uint256) { return 1; }
            function f() external { try this.g() { } catch Error() { } }
        }"#,
        r#"contract C {
            function g() external returns (uint256) { return 1; }
            function f() external { try this.g() { } catch Panic(string memory reason) { } }
        }"#,
        r#"contract C {
            function g() external returns (uint256) { return 1; }
            function f() external { try this.g() { } catch Panic() { } }
        }"#,
        r#"contract C {
            function g() external returns (uint256) { return 1; }
            function f() external { try this.g() { } catch (uint256 code) { } }
        }"#,
        r#"contract C {
            function g() external returns (uint256) { return 1; }
            function f() external { try this.g() { } catch Bogus(string memory reason) { } }
        }"#,
    ] {
        let (db, file) = make_test_db(source);
        let diagnostics = collect_diagnostics(&db, file);
        assert_eq!(diagnostics.len(), 1, "{source}: {diagnostics:?}");
    }
}

/// solc 5320/1036/6732: at most one clause of each kind.
#[test]
fn a_try_statement_allows_one_clause_of_each_kind() {
    for (source, needle) in [
        (
            r#"contract C {
                function g() external returns (uint256) { return 1; }
                function f() external { try this.g() { } catch { } catch { } }
            }"#,
            "already has a low-level catch clause",
        ),
        (
            r#"contract C {
                function g() external returns (uint256) { return 1; }
                function f() external { try this.g() { }
                    catch Error(string memory a) { }
                    catch Error(string memory b) { } }
            }"#,
            "already has an \"Error\" catch clause",
        ),
        (
            r#"contract C {
                function g() external returns (uint256) { return 1; }
                function f() external { try this.g() { }
                    catch Panic(uint256 a) { }
                    catch Panic(uint256 b) { } }
            }"#,
            "already has a \"Panic\" catch clause",
        ),
    ] {
        let (db, file) = make_test_db(source);
        let diagnostics = collect_diagnostics(&db, file);
        assert!(
            diagnostics.iter().any(|diagnostic| diagnostic.message.contains(needle)),
            "{source}: {diagnostics:?}"
        );
    }
}

/// An unnamed parameter still declares a type, so `catch Error(string memory)`
/// is well formed even though nothing can name it.
#[test]
fn unnamed_catch_parameters_still_count() {
    let (db, file) = make_test_db(
        r#"contract C {
            function g() external returns (uint256) { return 1; }
            function f() external {
                try this.g() returns (uint256) { }
                catch Error(string memory) { }
                catch Panic(uint256) { }
                catch (bytes memory) { }
            }
        }"#,
    );
    let diagnostics = collect_diagnostics(&db, file);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
}
