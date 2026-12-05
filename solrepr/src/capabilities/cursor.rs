use std::cell::OnceCell;

use crate::ast::kinds::{FieldKind, NodeKind};
use crate::ast::{AstNode, NodePtr, NodeRange};
use crate::ir::def_map::DefId;
use crate::salsa::root_db::RootDb;
use crate::salsa::{Db, File};
use tree_sitter::Node;

/// The cursor resolved once: its node, the word it addresses, and the def it sits in.
pub(crate) struct Cursor {
    /// The def the cursor is in.
    pub container: DefId,
    pub container_node: AstNode,
    /// The node at the cursor, which can be an `ERROR` in a broken tree.
    pub node: AstNode,
    /// The word the cursor is in or just behind.
    pub word: Option<NodePtr>,
    /// The cursor's byte offset.
    pub offset: u32,
    /// Collected on first use, so a scan that needs no comments pays nothing.
    comments: OnceCell<Vec<NodeRange>>,
}

impl Cursor {
    pub(crate) fn at(db: &Db, file: File, offset: u32) -> Option<Self> {
        let node = db.named_node_at(file, offset)?;
        let container = db.enclosing_container(node.node(), file)?;
        let root = db.root(file);
        let container_node = container
            .id()
            .and_then(|ast_id| db.ast_id_map(file).get_node(&root, ast_id))
            .unwrap_or_else(|| root.clone());

        Some(Self {
            word: word_at(&node, &container_node, offset),
            node,
            container,
            container_node,
            offset,
            comments: OnceCell::new(),
        })
    }

    pub(crate) fn source(&self) -> &str {
        self.node.source()
    }

    /// The text from `node`'s start to the cursor.
    pub(crate) fn text_before(&self, node: Node<'_>) -> &str {
        &self.source()[node.start_byte()..self.offset as usize]
    }

    /// The separator behind the word being typed; `None` inside a literal, where a dot is the literal's.
    pub(crate) fn punct_before(&self) -> Option<u8> {
        if is_literal(&self.node) {
            return None;
        }
        let source = self.source();
        punct_index(source, self.offset, self.comments(), self.container_start()).map(|at| source.as_bytes()[at])
    }

    /// The comments before the cursor, in its container.
    pub(crate) fn comments(&self) -> &[NodeRange] {
        self.comments.get_or_init(|| {
            let mut comments = Vec::new();
            collect_comments(self.container_node.node(), self.offset, &mut comments);
            comments
        })
    }

    /// Whether the cursor sits in a declaration's name slot, its type already written.
    pub(crate) fn in_name_slot(&self, node: Node<'_>) -> bool {
        match node.kind_id().into() {
            NodeKind::STRUCT_MEMBER | NodeKind::STATE_VAR_DECLARATION | NodeKind::PARAMETER | NodeKind::RETURN_PARAMETER => {
                type_completed_before(node, self.offset)
            }
            _ => last_child_before(node, self.offset).is_some_and(|child| type_completed_before(child, self.offset)),
        }
    }

    /// The receiver a dot completes on.
    pub(crate) fn receiver(&self) -> Option<NodeRange> {
        let current = self.node.node();
        // A dot inside a literal is not a member access.
        if is_literal(&self.node) {
            return None;
        }

        let comments = self.comments();
        let punct = punct_index(self.source(), self.offset, comments, self.container_start());
        let member = find_missing_member_property(current)
            .and_then(|property| property.parent())
            .filter(valid_member_expr)
            .or_else(|| valid_member_expr(&current).then_some(current))
            .or_else(|| current.parent().filter(valid_member_expr));

        if let Some(receiver) = member.and_then(|member| member.child_by_field_id(FieldKind::OBJECT.into())) {
            let range = NodeRange::from(&receiver);
            // Recovery can stretch a receiver past the dot; such a node is not an object.
            if punct.is_none_or(|punct| range.end <= punct as u32) {
                return Some(range);
            }
        }
        // Only a dot makes the expression before it a receiver: `x + |` ends at `x` too.
        punct
            .filter(|&punct| self.source().as_bytes()[punct] == b'.')
            .and_then(|dot| self.node_ending_at(dot, comments))
    }

    /// The first byte of the cursor's declaration, where every backwards scan stops.
    fn container_start(&self) -> usize {
        self.container_node.node().start_byte()
    }

    /// The node ending exactly at `dot`, after skipping trivia and climbing anonymous tails.
    fn node_ending_at(&self, dot: usize, comments: &[NodeRange]) -> Option<NodeRange> {
        let bytes = self.source().as_bytes();
        let mut end = dot;
        skip_trivia_back(bytes, &mut end, comments, self.container_start());
        if end == 0 {
            return None;
        }
        let container = self.container_node.node();
        let mut node = container.descendant_for_byte_range(end - 1, end)?;
        // Climb from the `]` to `array_access`: the parent must end here, and a recovery node past the dot stops it.
        while let Some(parent) = node
            .parent()
            .filter(|parent| parent.end_byte() == end && parent.id() != container.id())
        {
            node = parent;
        }
        (node.is_named() && node.end_byte() == end).then(|| NodeRange::from(&node))
    }
}

/// The token the cursor addresses; recovery can swallow its node but not its text.
fn word_at(node: &AstNode, container: &AstNode, offset: u32) -> Option<NodePtr> {
    // A literal is a value: the cursor addresses the literal, not a word inside it.
    if is_literal(node) {
        return Some(NodePtr::from_ast_node(node));
    }
    let span = container.node();
    match name_at(node.source(), offset, span.start_byte(), span.end_byte()) {
        Some(word) => match node_at(container, word) {
            Some(word_node) => Some(NodePtr::from_node(word_node.node())),
            // Recovery left no node for the word; the text still names it.
            None => Some(NodePtr {
                kind: NodeKind::IDENTIFIER,
                range: word,
            }),
        },
        None => None,
    }
}

/// The identifier the cursor is inside, on the first byte of, or directly behind, clamped to `floor..ceil`.
fn name_at(source: &str, offset: u32, floor: usize, ceil: usize) -> Option<NodeRange> {
    let bytes = source.as_bytes();
    let offset = (offset as usize).clamp(floor, ceil.min(bytes.len()));
    if !source.is_char_boundary(offset) {
        return None;
    }

    let mut start = offset;
    while start > floor && is_ident_byte(bytes[start - 1]) {
        start -= 1;
    }
    if start == offset && !bytes.get(offset).is_some_and(|byte| is_ident_byte(*byte)) {
        return None;
    }

    let mut end = offset;
    while end < ceil && is_ident_byte(bytes[end]) {
        end += 1;
    }
    Some(NodeRange {
        start: start as u32,
        end: end as u32,
    })
}

/// The index of the separator behind the word being typed, never before `floor`.
fn punct_index(source: &str, offset: u32, comments: &[NodeRange], floor: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    let mut index = (offset as usize).clamp(floor, bytes.len());
    skip_back(bytes, &mut index, is_ident_byte, comments, floor);
    skip_trivia_back(bytes, &mut index, comments, floor);
    (index > floor).then(|| index - 1)
}

fn skip_trivia_back(bytes: &[u8], index: &mut usize, comments: &[NodeRange], floor: usize) {
    skip_back(bytes, index, |byte| byte.is_ascii_whitespace(), comments, floor);
}

/// Skips back over one byte class and over comments, which solc treats as whitespace.
fn skip_back(bytes: &[u8], index: &mut usize, accept: impl Fn(u8) -> bool, comments: &[NodeRange], floor: usize) {
    loop {
        while *index > floor && accept(bytes[*index - 1]) {
            *index -= 1;
        }
        match comment_covering(comments, *index) {
            Some(range) => *index = (range.start as usize).max(floor),
            None => return,
        }
    }
}

fn comment_covering(comments: &[NodeRange], index: usize) -> Option<NodeRange> {
    comments
        .iter()
        .rev()
        .find(|range| (range.start as usize) < index && index <= range.end as usize)
        .copied()
}

/// The tree's node for exactly `range` — never one that merely contains it.
fn node_at(root: &AstNode, range: NodeRange) -> Option<AstNode> {
    let node = root.node().descendant_for_byte_range(range.start as usize, range.end as usize)?;
    let exact = node.start_byte() == range.start as usize && node.end_byte() == range.end as usize;
    if exact { Some(root.upcast(node)) } else { None }
}

fn is_ident_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$'
}

/// A literal or a comment is a leaf: the cursor addresses it whole, and no dot inside it is a member access.
fn is_literal(node: &AstNode) -> bool {
    matches!(
        node.node().kind_id().into(),
        NodeKind::STRING_LITERAL
            | NodeKind::STRING
            | NodeKind::UNICODE_STRING_LITERAL
            | NodeKind::NUMBER_LITERAL
            | NodeKind::BOOLEAN_LITERAL
            | NodeKind::HEX_STRING_LITERAL
            | NodeKind::COMMENT
    )
}

fn collect_comments(node: Node<'_>, offset: u32, ranges: &mut Vec<NodeRange>) {
    let mut cursor = node.walk();
    if !cursor.goto_first_child() {
        return;
    }
    loop {
        let child = cursor.node();
        if (child.start_byte() as u32) < offset {
            if child.kind_id() == NodeKind::COMMENT {
                ranges.push(NodeRange::from(&child));
            } else if child.child_count() > 0 {
                collect_comments(child, offset, ranges);
            }
        }
        if !cursor.goto_next_sibling() {
            return;
        }
    }
}

/// The last non-comment child of `node` starting before the cursor.
fn last_child_before<'a>(node: Node<'a>, offset: u32) -> Option<Node<'a>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|child| child.kind_id() != NodeKind::COMMENT)
        .take_while(|child| (child.start_byte() as u32) < offset)
        .last()
}

/// Whether `node` ends with a complete type while the cursor is still in the name.
fn type_completed_before(node: Node<'_>, offset: u32) -> bool {
    // A separator ends the slot: `uint256, |` starts a new parameter.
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

fn valid_member_expr(node: &Node) -> bool {
    node.kind_id() == NodeKind::INCOMPLETE_MEMBER_EXPRESSION || node.kind_id() == NodeKind::MEMBER_EXPRESSION
}

fn find_missing_member_property<'a>(node: Node<'a>) -> Option<Node<'a>> {
    if node.kind_id() == NodeKind::MISSING_MEMBER_PROPERTY || (node.kind_id() == NodeKind::IDENTIFIER && node.is_missing()) {
        return Some(node);
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if let Some(property) = find_missing_member_property(child) {
            return Some(property);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(source: &str, offset: u32) -> Option<(u32, u32)> {
        name_at(source, offset, 0, source.len()).map(|range| (range.start, range.end))
    }

    #[test]
    fn the_word_is_the_token_the_cursor_sits_on_or_behind() {
        assert_eq!(at("who.ca", 2), Some((0, 3)));
        assert_eq!(at("who.ca", 3), Some((0, 3)));
        assert_eq!(at("who.ca", 4), Some((4, 6)));
        assert_eq!(at("who.ca", 6), Some((4, 6)));
        assert_eq!(at("x  ", 1), Some((0, 1)));
        assert_eq!(at("  x", 2), Some((2, 3)));
        assert_eq!(at("a.b", 1), Some((0, 1)));
        // A number yields only its leading run, which is why literals never reach this scan.
        assert_eq!(at("1.5", 1), Some((0, 1)));
        assert_eq!(at("0x1F", 4), Some((0, 4)));
    }

    #[test]
    fn punctuation_and_split_chars_name_nothing() {
        assert_eq!(at("who .", 4), None);
        assert_eq!(at("é", 1), None);
    }

    #[test]
    fn the_punctuation_is_the_separator_the_word_was_typed_after() {
        let punct = |source: &str, offset: u32| punct_index(source, offset, &[], 0).map(|index| source.as_bytes()[index]);
        assert_eq!(punct("who.ca", 6), Some(b'.'));
        assert_eq!(punct("who . ca", 8), Some(b'.'));
        assert_eq!(punct("who.  ", 6), Some(b'.'));
        assert_eq!(punct("f(a, b", 6), Some(b','));
        assert_eq!(punct("f({a: 1", 7), Some(b':'));
        assert_eq!(punct("who", 3), None);
        // The scan stops at the floor: nothing before the declaration is a separator.
        assert_eq!(punct_index("x.y", 3, &[], 2), None);
        assert_eq!(punct_index("x.y", 3, &[], 1), Some(1));
    }
}
