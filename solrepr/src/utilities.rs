use anyhow::Context;
use camino::Utf8Path;
#[cfg(test)]
use camino::Utf8PathBuf;
use lsp_types::{Position, PositionEncodingKind};
use ropey::Rope;
use tree_sitter::Point;

use crate::paths::NormalizedPath;
use crate::workspace::Remapping;

#[cfg(test)]
pub(crate) fn fixture_path(path: &str) -> NormalizedPath {
    NormalizedPath::new(Utf8PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(path))
}

///Resolves to a new path relative to a base path
pub(crate) fn resolve_path(base: &Utf8Path, rel_path: impl AsRef<Utf8Path>) -> anyhow::Result<NormalizedPath> {
    let resolved_path = base
        .parent()
        .context("Error: can't resolve path, base path has no parent")?
        .join(rel_path);
    Ok(NormalizedPath::new(resolved_path))
}

/// The remapping that applies to `import_str` from `base`, if any.
///
/// Longest context, then longest prefix: a manifest can declare one prefix twice
/// with different targets — Foundry's are relative to the package root and may
/// miss the installed layout, while the resolver found the real one.
pub(crate) fn remapping_for<'a>(import_str: &str, base: &Utf8Path, remappings: &'a [Remapping]) -> Option<&'a Remapping> {
    remappings
        .iter()
        .filter(|remapping| {
            import_str.starts_with(&remapping.prefix) && remapping.context.as_ref().is_none_or(|context| base.starts_with(context))
        })
        .max_by_key(|remapping| {
            (
                remapping.context.as_ref().map_or(0, |context| context.as_str().len()),
                remapping.prefix.len(),
                remapping.target.is_dir(),
            )
        })
}

/// Resolves a Solidity import string, checking remappings first, then falling back to relative resolution.
pub(crate) fn resolve_import(base: &Utf8Path, import_str: &str, remappings: &[Remapping]) -> anyhow::Result<NormalizedPath> {
    // Relative imports
    if import_str.starts_with("./") || import_str.starts_with("../") {
        return resolve_path(base, import_str);
    }

    if let Some(remapping) = remapping_for(import_str, base, remappings) {
        let suffix = &import_str[remapping.prefix.len()..];
        return Ok(NormalizedPath::new(remapping.target.join(suffix)));
    }

    // Fallback: try relative resolution against the base file's parent
    resolve_path(base, import_str)
}

/// The unit an LSP offset counts, negotiated once at `initialize` and fixed for
/// the session.
///
/// `Position.character` is a count of these units from the start of the line, so
/// both directions of the byte↔position conversion depend on it. The protocol
/// default is utf-16 code units, which is what a client advertising nothing gets.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Encoding {
    #[default]
    Utf16,
    Utf8,
    Utf32,
}

impl Encoding {
    /// The first encoding the client advertises that we support, else the
    /// protocol default. The preference order is the client's, not ours.
    pub(crate) fn negotiate(preferred: &[PositionEncodingKind]) -> Self {
        preferred
            .iter()
            .find_map(|kind| match kind.as_str() {
                "utf-8" => Some(Self::Utf8),
                "utf-16" => Some(Self::Utf16),
                "utf-32" => Some(Self::Utf32),
                _ => None,
            })
            .unwrap_or_default()
    }

    /// How the server names this encoding back to the client.
    pub(crate) fn kind(&self) -> PositionEncodingKind {
        match self {
            Self::Utf16 => PositionEncodingKind::UTF16,
            Self::Utf8 => PositionEncodingKind::UTF8,
            Self::Utf32 => PositionEncodingKind::UTF32,
        }
    }

    /// The wire position of `byte`. Clamps past the end, as a range can name a
    /// node the client has already cut off.
    pub(crate) fn position_of(&self, rope: &Rope, byte: usize) -> Position {
        let byte = byte.min(rope.len_bytes());
        let line = rope.byte_to_line(byte);
        let char_index = rope.byte_to_char(byte) - rope.line_to_char(line);
        let text = rope.line(line);
        let character = match self {
            Self::Utf8 => text.char_to_byte(char_index),
            Self::Utf16 => text.char_to_utf16_cu(char_index),
            Self::Utf32 => char_index,
        };
        Position {
            line: line as u32,
            character: character as u32,
        }
    }

    /// The char index `position` addresses. Clamps within the line: a client may
    /// point past text the server has not seen yet.
    pub(crate) fn char_index(&self, rope: &Rope, position: Position) -> usize {
        let line = (position.line as usize).min(rope.len_lines().saturating_sub(1));
        let text = rope.line(line);
        let character = position.character as usize;
        let within = match self {
            Self::Utf8 => text.byte_to_char(character.min(text.len_bytes())),
            Self::Utf16 => text.utf16_cu_to_char(character.min(text.len_utf16_cu())),
            Self::Utf32 => character.min(text.len_chars()),
        };
        rope.line_to_char(line) + within
    }
}

#[inline]
#[allow(unused)]
pub(crate) fn char_to_point(r: &Rope, char_idx: usize) -> Point {
    //assumes shar index is in unicode code points not utf16 code units
    let ctl = r.char_to_line(char_idx);
    Point {
        row: ctl,
        column: char_idx - r.line_to_char(ctl),
    }
}

#[inline]
#[allow(unused)]
pub(crate) fn byte_to_point(r: &Rope, byte_idx: usize) -> Point {
    let ctl = r.byte_to_line(byte_idx);
    Point {
        row: ctl,
        column: byte_idx - r.line_to_byte(ctl),
    }
}

pub(crate) fn log_info(message: impl Into<String>) {
    tracing::info!("{}", message.into());
}

/// Salsa events logger (for debug only):
/// `WillExecute` is a miss/recompute, `DidValidateMemoizedValue` is a hit.
/// The level is the knob — `debug` shows misses, `trace` adds hits and blocks.
pub(crate) fn logger(event: salsa::Event) {
    use salsa::EventKind;
    match event.kind {
        EventKind::WillExecute { database_key } => {
            tracing::debug!(query = ?database_key, "execute")
        }
        EventKind::DidValidateMemoizedValue { database_key } => {
            tracing::trace!(query = ?database_key, "hit")
        }
        EventKind::WillBlockOn { database_key, .. } => {
            tracing::trace!(query = ?database_key, "blocked")
        }
        EventKind::WillIterateCycle {
            database_key,
            iteration_count,
        } => {
            tracing::warn!(query = ?database_key, iteration_count = ?iteration_count, "cycle")
        }
        _ => {}
    }
}

pub(crate) fn print_tree(cursor: &mut tree_sitter::TreeCursor, source_code: &str, indentation: usize) -> String {
    let indent = "  ".repeat(indentation);
    let kind = cursor.node().kind();
    let text = &source_code[cursor.node().byte_range()].replace('\n', &format!("\n {indent} "));

    let mut result = format!("\n{indent}{kind}: \"{text}\""); //add field name and id if present so wee see what its about

    iterate_children!(cursor, {
        result.push_str(&print_tree(cursor, source_code, indentation + 2));
    });
    result
}

pub(crate) fn print_named_tree(cursor: &mut tree_sitter::TreeCursor, source_code: &str, indentation: usize) -> String {
    if !cursor.node().is_named() {
        return "".to_string();
    }
    let indent = "  ".repeat(indentation); //todo for only named nodes
    let kind = cursor.node().kind();

    let text = &source_code[cursor.node().byte_range()];
    // dont  print bodies, blocks and statements
    let mut result = if text.len() > 120 || kind == "statement" || text.contains("{") {
        format!("\n{indent}{kind}:")
    } else {
        let text = text.replace('\n', &format!("\n {indent} "));
        format!("\n{indent}{kind}: \"{text}\"") //add field name and id if present so wee see what its about
    };

    iterate_children!(cursor, {
        result.push_str(&print_named_tree(cursor, source_code, indentation + 2));
    });
    result
}

/**
 * Iterates over the children of the current node using a cursor
 * returns cursor back to parent node afterwards
 */
macro_rules! iterate_children {
    ($cursor:expr, $body:block) => {
        if $cursor.goto_first_child() {
            loop {
                $body
                if !$cursor.goto_next_sibling() {
                    break;
                }
            }
            $cursor.goto_parent();
        }
    };

    ($cursor:expr, $prefix:expr, $body:block) => {
        if $cursor.goto_first_child() {
            $prefix;
            loop {
                $body
                if !$cursor.goto_next_sibling() {
                    break;
                }
            }
            $cursor.goto_parent();
        }
    };
}

pub(crate) use iterate_children;

#[cfg(test)]
mod tests {
    use super::*;

    /// `α` is two bytes and one utf-16 unit, `😀` is four bytes and two, so the
    /// three encodings disagree on every offset after them — the disagreement a
    /// server that assumes utf-16 gets wrong.
    #[test]
    fn a_position_counts_the_negotiated_unit() {
        let rope = Rope::from_str("αx\n😀y");
        let position = |encoding: Encoding, byte| encoding.position_of(&rope, byte);

        assert_eq!(position(Encoding::Utf8, 2), Position { line: 0, character: 2 });
        assert_eq!(position(Encoding::Utf16, 2), Position { line: 0, character: 1 });
        assert_eq!(position(Encoding::Utf32, 2), Position { line: 0, character: 1 });

        assert_eq!(position(Encoding::Utf8, 8), Position { line: 1, character: 4 });
        assert_eq!(position(Encoding::Utf16, 8), Position { line: 1, character: 2 });
        assert_eq!(position(Encoding::Utf32, 8), Position { line: 1, character: 1 });

        // The line break is one byte in every encoding.
        assert_eq!(position(Encoding::Utf8, 4), Position { line: 1, character: 0 });
        assert_eq!(position(Encoding::Utf32, 4), Position { line: 1, character: 0 });
    }

    /// The two directions are one rule, so a position the server sent must read
    /// back as the offset it came from.
    #[test]
    fn char_index_inverts_position_of() {
        let rope = Rope::from_str("αx\n😀y");
        for encoding in [Encoding::Utf8, Encoding::Utf16, Encoding::Utf32] {
            for byte in [0, 1, 2, 3, 4, 6, 8, 9] {
                let position = encoding.position_of(&rope, byte);
                assert_eq!(
                    encoding.char_index(&rope, position),
                    rope.byte_to_char(byte),
                    "{encoding:?} at {byte}"
                );
            }
        }
    }

    /// The client's order decides, and a client that advertises nothing gets the
    /// protocol default rather than our favourite.
    #[test]
    fn negotiation_follows_the_client_and_falls_back_to_utf16() {
        use lsp_types::PositionEncodingKind as Kind;

        assert_eq!(Encoding::negotiate(&[Kind::UTF8, Kind::UTF16]), Encoding::Utf8);
        assert_eq!(Encoding::negotiate(&[Kind::UTF32, Kind::UTF8]), Encoding::Utf32);
        assert_eq!(Encoding::negotiate(&[Kind::from("utf-7"), Kind::UTF8]), Encoding::Utf8);
        assert_eq!(Encoding::negotiate(&[]), Encoding::Utf16);
        assert_eq!(Encoding::negotiate(&[Kind::from("utf-7")]), Encoding::Utf16);
    }

    /// A manifest can declare one prefix twice — Foundry's `remappings` are relative to the
    /// package root and may not match the installed layout, while the dependency resolver
    /// found the real package. Ties on specificity must prefer the target that exists;
    /// `max_by_key` returning the last of equal maxima used to pick the broken one.
    #[test]
    fn a_duplicate_prefix_prefers_the_target_that_exists() {
        let root = fixture_path("fixtures/workspaces/standalone/basic");
        let missing = root.join("node_modules-that-is-not-installed");
        assert!(!missing.is_dir());

        // Discovery sorts by target, so the missing one is last — the case that used to win.
        let remappings = vec![
            Remapping {
                context: None,
                prefix: "@oz/".to_string(),
                target: root.clone(),
            },
            Remapping {
                context: None,
                prefix: "@oz/".to_string(),
                target: NormalizedPath::new(missing),
            },
        ];

        let base = root.join("Main.sol");
        let resolved = resolve_import(&base, "@oz/Dependency.sol", &remappings).expect("resolves");
        assert_eq!(resolved, crate::paths::normalize(&root.join("Dependency.sol")));
    }

    #[test]
    fn test_print_tree() {
        //To run test:
        //TESTPATH=/path/to/sol/file.sol cargo test test_print_tree_counter_user

        let source = r#"// SPDX-License-Identifier: UNLICENSED
        pragma solidity ^0.8.30;

        contract A is B {

            function testD(string memory s) external returns (string storage, bytes memory b) {
               this.
            }

            function functionPointer() external view returns (uint256) {
                function(uint256) internal pure returns (uint256) fn = this.identity;
                return fn(1);
            }

            function identity(uint256 value) external pure returns (uint256) {
                return value;
            }
        }"#;

        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_solidity::LANGUAGE.into())
            .expect("failed to set language");
        let tree = parser.parse(source, None).expect("failed to parse");

        let output = print_named_tree(&mut tree.root_node().walk(), source, 0);
        assert!(!output.is_empty());
        println!("{}", output);
    }

    #[test]
    fn test_print_completion_context_trees() {
        let cases = [
            ("this_dot", "contract A { function f() { this.token. } }"),
            ("msg_dot", "contract A { function f() { msg. } }"),
            ("token_dot", "contract A { function f(IERC20 token) { token. } }"),
            ("cast_dot", "contract A { function f(address token) { token.IERC20(token)..some } }"),
            ("emit", "contract A { event E(); function f() { emit E(); } }"),
            ("emit_incomplete", "contract A { event E(); function f() { emit } }"),
            ("revert", "contract A { error E(); function f() { revert E(); } }"),
            ("revert_incomplete", "contract A { error E(); function f() { revert } }"),
            ("type", "contract A { function f() public returns (uint256) { return 0; } }"),
            ("type_incomplete", "contract A { function f() public returns ( { return 0; } }"),
            ("expression", "contract A { function f(uint256 value) { value; } }"),
            ("expression_incomplete", "contract A { function f(uint256 value) { value + } }"),
            ("call_incomplete", "contract A { function f(uint256 value) { foo( } }"),
            ("item_list", "contract A { }"),
        ];

        for (name, source) in cases {
            let mut parser = tree_sitter::Parser::new();
            parser
                .set_language(&tree_sitter_solidity::LANGUAGE.into())
                .expect("failed to set language");
            let tree = parser.parse(source, None).expect("failed to parse");
            let output = print_named_tree(&mut tree.root_node().walk(), source, 0);
            assert!(!output.is_empty(), "empty AST for {name}");
            println!("--- {name} ---\n{output}");
        }
    }

    #[test]
    fn context_remapping_wins_only_for_importers_in_its_context() {
        let root_remapping = Remapping {
            context: None,
            prefix: "@openzeppelin/contracts/".to_string(),
            target: NormalizedPath::new("/workspace/lib/openzeppelin-contracts/contracts"),
        };
        let nested_remapping = Remapping {
            context: Some(NormalizedPath::new("/workspace/lib/openzeppelin-contracts-upgradeable")),
            prefix: "@openzeppelin/contracts/".to_string(),
            target: NormalizedPath::new("/workspace/lib/openzeppelin-contracts-upgradeable/lib/openzeppelin-contracts/contracts"),
        };
        let remappings = [root_remapping, nested_remapping];
        let import = "@openzeppelin/contracts/token/ERC721/IERC721.sol";

        let nested = resolve_import(
            &NormalizedPath::new("/workspace/lib/openzeppelin-contracts-upgradeable/contracts/ERC721.sol"),
            import,
            &remappings,
        )
        .unwrap();
        assert_eq!(
            nested,
            NormalizedPath::new(
                "/workspace/lib/openzeppelin-contracts-upgradeable/lib/openzeppelin-contracts/contracts/token/ERC721/IERC721.sol"
            )
        );

        let root = resolve_import(&NormalizedPath::new("/workspace/src/MyNFT.sol"), import, &remappings).unwrap();
        assert_eq!(
            root,
            NormalizedPath::new("/workspace/lib/openzeppelin-contracts/contracts/token/ERC721/IERC721.sol")
        );
    }
}
