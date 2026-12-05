//! Where the cursor is: the tree node when syntax is complete, the text when recovery merged it.

use crate::ast::kinds::NodeKind;
use crate::capabilities::cursor::Cursor;
use lsp_types::CompletionTriggerKind;
use rustc_hash::FxHashSet;

use super::CompletionContextKind;
use super::braced::braced_group;
use super::imports::{import_list_context, import_names_context, import_path_context, is_import_source};
use super::overrides::override_context;

pub(crate) fn detect_ctx(
    cursor: &Cursor,
    trigger_kind: CompletionTriggerKind,
    trigger_character: Option<&str>,
) -> Option<CompletionContextKind> {
    match trigger_kind {
        CompletionTriggerKind::TRIGGER_CHARACTER => match trigger_character {
            // `.` is a member access first and a path separator second.
            Some(".") => dot_access(cursor).or_else(|| import_path_context(&cursor.node)),
            Some("/" | "\"") => import_path_context(&cursor.node),
            Some("{" | ",") => braced_group(&cursor.node, cursor.offset).or_else(|| import_names_context(cursor)),
            _ => None,
        },
        // No trigger signal, so the separator the cursor sits behind orders the probes.
        CompletionTriggerKind::INVOKED => match cursor.punct_before() {
            // `.` is a member access and nothing else, so nothing is probed first.
            Some(b'.') => dot_access(cursor)
                .or_else(|| import_path_context(&cursor.node))
                .or_else(|| context_from_ancestors(cursor)),
            // `,` and `{` rule out the dot and the path, not the lists.
            Some(b',' | b'{') => braced_group(&cursor.node, cursor.offset)
                .or_else(|| import_names_context(cursor))
                .or_else(|| context_from_ancestors(cursor)),
            _ => braced_group(&cursor.node, cursor.offset)
                .or_else(|| dot_access(cursor))
                .or_else(|| import_path_context(&cursor.node))
                .or_else(|| context_from_ancestors(cursor)),
        },
        _ => None,
    }
}

/// A member access at the cursor, with the filter of the slot it must land in.
fn dot_access(cursor: &Cursor) -> Option<CompletionContextKind> {
    let receiver = cursor.receiver()?;
    let filter = context_from_ancestors(cursor).unwrap_or(CompletionContextKind::Expr).filter();
    Some(CompletionContextKind::DotAccess { receiver, filter })
}

/// Classifies a position from the node under the cursor and its ancestors, stopping at its container.
fn context_from_ancestors(cursor: &Cursor) -> Option<CompletionContextKind> {
    let bound = cursor.container_node.node().id();
    let mut current = Some(cursor.node.node());
    while let Some(node) = current {
        let text = cursor.text_before(node);
        match node.kind_id().into() {
            // Recovery merges an unterminated statement into the next line, so the text decides.
            NodeKind::CALL_ARGUMENT | NodeKind::FUNCTION_BODY | NodeKind::BLOCK_STATEMENT => {
                return Some(context_from_text(text).unwrap_or(CompletionContextKind::Expr));
            }
            _ if is_import_source(node) => {
                return Some(CompletionContextKind::ImportPath {
                    source_node: cursor.node.upcast(node),
                });
            }
            NodeKind::SOURCE_FILE | NodeKind::CONTRACT_BODY => {
                return Some(if cursor.in_name_slot(node) {
                    CompletionContextKind::None
                } else {
                    CompletionContextKind::ItemList
                });
            }
            NodeKind::IMPORT_DIRECTIVE => {
                return Some(import_list_context(cursor, node).unwrap_or(CompletionContextKind::None));
            }
            NodeKind::OVERRIDE_SPECIFIER => return Some(override_context(node, cursor.source())),
            NodeKind::ENUM_DEFINITION => return Some(CompletionContextKind::None),
            NodeKind::TYPE_NAME => return Some(CompletionContextKind::Type),
            NodeKind::PARAMETER | NodeKind::RETURN_PARAMETER | NodeKind::STRUCT_BODY | NodeKind::RETURN_DEFINITION => {
                return Some(if cursor.in_name_slot(node) {
                    CompletionContextKind::None
                } else {
                    CompletionContextKind::Type
                });
            }
            NodeKind::STATE_VAR_DECLARATION | NodeKind::CONST_VAR_DECLARATION => {
                return Some(if has_assignment(text) {
                    CompletionContextKind::Expr
                } else if cursor.in_name_slot(node) {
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
            // A `using` directive has no name slot, and its MISSING type must not read as complete.
            NodeKind::USING_DIRECTIVE => {
                return Some(context_from_text(text).unwrap_or(CompletionContextKind::Type));
            }
            NodeKind::EMIT_STATEMENT
            | NodeKind::REVERT_STATEMENT
            | NodeKind::FUNCTION_DEFINITION
            | NodeKind::MODIFIER_DEFINITION
            | NodeKind::CONSTRUCTOR_DEFINITION
            | NodeKind::CONTRACT_DEFINITION
            | NodeKind::INTERFACE_DEFINITION
            | NodeKind::LIBRARY_DEFINITION => {
                if cursor.in_name_slot(node) {
                    return Some(CompletionContextKind::None);
                }
                return context_from_text(text).or(Some(CompletionContextKind::Expr));
            }
            _ if node.is_error() => {
                if cursor.in_name_slot(node) {
                    return Some(CompletionContextKind::None);
                }
                match context_from_text(text) {
                    Some(kind) => return Some(kind),
                    None => current = node.parent(),
                }
            }
            // The container is the ceiling: a slot outside it is one the cursor cannot fill.
            _ if node.id() == bound => return Some(CompletionContextKind::Expr),
            _ => current = node.parent(),
        }
    }
    Some(CompletionContextKind::Expr)
}

/// The context of a statement, read from the keyword that opened it.
fn context_from_text(text: &str) -> Option<CompletionContextKind> {
    let statement = text[statement_start(text)..].trim_start();
    match leading_keyword(statement) {
        // A `using` directive's `{` opens its alias list, not a block, so it is read first.
        Some("using") => Some(using_slot_context(statement)),
        // A struct or enum body is a type slot whatever the last `;` said.
        Some("struct") if statement.contains('{') => Some(CompletionContextKind::Type),
        Some("enum") if statement.contains('{') => Some(CompletionContextKind::None),
        Some("import") => Some(CompletionContextKind::None),
        Some("emit") => Some(argument_context(statement, CompletionContextKind::Emit)),
        Some("revert") => Some(argument_context(statement, CompletionContextKind::Revert)),
        Some("function" | "modifier") => Some(header_context(statement)),
        // A constructor's post-parameter list accepts base constructors and modifiers.
        Some("constructor") => Some(match header_context(statement) {
            CompletionContextKind::Modifier => CompletionContextKind::Constructor,
            other => other,
        }),
        Some("contract" | "interface" | "library") if contains_word(statement, "is") => {
            Some(argument_context(statement, CompletionContextKind::Inheritance))
        }
        // Before the base list exists, nothing is valid to insert.
        Some("contract" | "interface" | "library") => Some(CompletionContextKind::None),
        _ if has_assignment(statement) => Some(CompletionContextKind::Expr),
        _ => None,
    }
}

/// Where the statement the cursor is in begins: a keyword at a boundary, or just after a `;`.
fn statement_start(text: &str) -> usize {
    let mut start = 0;
    let mut at_boundary = true;
    let mut word: Option<usize> = None;
    // The trailing space flushes the last word without moving the boundary.
    for (index, ch) in text.char_indices().chain([(text.len(), ' ')]) {
        if is_word_char(ch) {
            word.get_or_insert(index);
            continue;
        }
        if let Some(word_start) = word.take() {
            // A keyword anywhere else belongs to an expression, like the `function` in a function type.
            if at_boundary && is_statement_keyword(&text[word_start..index]) {
                start = word_start;
            }
            at_boundary = false;
        }
        // Only `;` resets; `{`, `}` and a newline just let a keyword follow.
        match ch {
            ';' => {
                start = index + 1;
                at_boundary = true;
            }
            '{' | '}' | '\n' => at_boundary = true,
            ch if ch.is_whitespace() => {}
            _ => at_boundary = false,
        }
    }
    start
}

/// The words that open a declaration or a statement.
fn is_statement_keyword(word: &str) -> bool {
    matches!(
        word,
        "contract"
            | "interface"
            | "library"
            | "function"
            | "modifier"
            | "constructor"
            | "import"
            | "using"
            | "emit"
            | "revert"
            | "struct"
            | "enum"
    )
}

/// Which of a `using` directive's two source slots the cursor is in: the bare form takes a library only.
fn using_slot_context(statement: &str) -> CompletionContextKind {
    // `for` can only be the directive's own keyword, so the cursor is in its target.
    if contains_word(statement, "for") {
        return CompletionContextKind::Type;
    }
    if statement.contains('{') {
        CompletionContextKind::UsingFunction
    } else {
        CompletionContextKind::UsingLibrary
    }
}

fn has_assignment(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.iter().enumerate().any(|(i, &b)| b == b'=' && bytes.get(i + 1) != Some(&b'>'))
}

/// An invocation's own name position, or its argument list.
fn argument_context(text: &str, name_context: CompletionContextKind) -> CompletionContextKind {
    if open_paren(text).is_some() {
        CompletionContextKind::Expr
    } else {
        name_context
    }
}

/// A function or modifier header: types until the list closes, then modifiers.
fn header_context(text: &str) -> CompletionContextKind {
    match open_paren(text) {
        // An unclosed `override(` parses as a specifier plus an `ERROR` paren.
        Some(open) if last_word(&text[..open]) == "override" => CompletionContextKind::OverrideBases {
            existing: FxHashSet::default(),
        },
        Some(open) if Some(open) == text.find('(') || last_word(&text[..open]) == "returns" => CompletionContextKind::Type,
        Some(_) => CompletionContextKind::Expr,
        None => CompletionContextKind::Modifier,
    }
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

/// The characters a keyword, a name and a type are spelled with.
fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// Every word in `text`, in order — the tokenization every keyword scan reads.
fn words(text: &str) -> impl DoubleEndedIterator<Item = &str> {
    text.split(|ch: char| !is_word_char(ch)).filter(|word| !word.is_empty())
}

/// The first word of a statement; `abstract` is skipped so a contract classifies.
fn leading_keyword(statement: &str) -> Option<&str> {
    let rest = statement
        .strip_prefix("abstract")
        .filter(|rest| rest.starts_with(char::is_whitespace))
        .map_or(statement, str::trim_start);
    // A statement that does not *start* with a word has no leading keyword.
    let end = rest.find(|ch: char| !is_word_char(ch))?;
    (end > 0).then(|| &rest[..end])
}

fn last_word(text: &str) -> &str {
    words(text).next_back().unwrap_or("")
}

pub(super) fn contains_word(text: &str, word: &str) -> bool {
    words(text).any(|token| token == word)
}

#[cfg(test)]
mod tests {
    use super::statement_start;

    /// The statement is what follows the start the scan finds.
    fn statement(text: &str) -> &str {
        &text[statement_start(text)..]
    }

    #[test]
    fn a_closed_statement_or_an_opened_block_moves_the_start() {
        // `;` ends the statement, and the keyword after it begins the new one.
        assert_eq!(statement("uint x = 1; using L for "), "using L for ");
        assert_eq!(statement("contract C { uint x = 1; "), " ");
    }

    #[test]
    fn a_keyword_at_a_boundary_starts_a_new_statement() {
        // A newline is a boundary, so a broken statement cannot claim the next line.
        assert_eq!(statement("uint x =\n using L for "), "using L for ");
        assert_eq!(statement("f(\n using L for "), "using L for ");
        // A `}` is one too: the construct after a closed block is its own.
        assert_eq!(statement("contract A {} contract B is "), "contract B is ");
    }

    #[test]
    fn a_keyword_inside_an_expression_is_not_a_statement() {
        // The inner `function` follows a `(`, so the outer header is still the statement.
        assert_eq!(
            statement("function f(function(uint) external cb, "),
            "function f(function(uint) external cb, "
        );
        // A newline inside an open parameter list does not end the header.
        assert_eq!(statement("function f(\n uint x\n) external "), "function f(\n uint x\n) external ");
        // A `struct`'s brace opens a member list, not a statement.
        assert_eq!(statement("struct S { "), "struct S { ");
    }
}
