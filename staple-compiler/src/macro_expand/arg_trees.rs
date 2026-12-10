//! Argument trees built from a matched call's syntax.
//!
//! A macro with a body, compiled or a template, takes each parameter as an
//! [`ArgTree`]: the fragments the call wrote, in the shape of the parameter's
//! declared type. These functions find the fragments the way the matcher
//! does, so a tree splits a call exactly where matching split it, and parse a
//! leaf only to check its category and to find its extent.

use staple_syntax::{Expression, ModifierArgument, Syntax, TypeBodyKind, VisibilityKind};

use super::compiled_call::{trimmed, with_docs, written};
use super::{
    DelimitedMetaContents, MacroArgument, MacroCallMetadata, MatchedValue, MetaType,
    OpaqueModifier, SyntaxValue, candidate_ends, constructed_separator, delimiter_kind_matches,
    find_top_level_separator, leading_doc_modifiers, match_syntax_leaf, matching_close,
    meta_argument_expression, meta_type_matches, parse_parameter_syntax, parse_pattern_argument,
    parse_type_argument, skip_trivia, structural_syntax_value, syntax_slice, trim_trailing_trivia,
    type_category_matches, valid_modifier_argument,
};
use crate::macro_runtime::args::ArgTree;

/// The tree of one matched argument, for the parameter it was matched to.
pub(super) fn argument_tree(
    expected: &MetaType,
    argument: &MacroArgument,
    ids: &mut usize,
) -> Option<ArgTree> {
    match argument {
        MacroArgument::Optional(None) => Some(ArgTree::Absent),
        MacroArgument::Optional(Some(argument)) => {
            let MetaType::Optional(element) = expected else {
                return None;
            };
            syntax_tree(element, argument.syntax(), &mut 0)
        }
        // A product parameter takes a parenthesized, comma-separated argument.
        MacroArgument::Expression(argument) if matches!(expected, MetaType::Product(_)) => {
            syntax_tree(expected, argument.syntax(), ids)
        }
        MacroArgument::Expression(argument) => expression_tree(expected, argument, ids),
        MacroArgument::Visibility(visibility) => Some(visibility_tree(visibility.kind)),
        MacroArgument::Metadata(metadata) => Some(metadata_tree(metadata)),
        MacroArgument::Sequence(arguments) => {
            let MetaType::Sequence(element) = expected else {
                return None;
            };
            arguments
                .iter()
                .map(|argument| expression_tree(element, argument, ids))
                .collect::<Option<_>>()
                .map(ArgTree::List)
        }
    }
}

/// A modifier's explicit argument: the whole parenthesized group, as for any
/// `Parenthesized<X>` parameter, around its contents read as `expected`.
pub(super) fn modifier_argument_tree(
    expected: &MetaType,
    argument: &ModifierArgument,
) -> Option<ArgTree> {
    let ids = &mut 0;
    let contents = match expected {
        MetaType::Type | MetaType::ProductType | MetaType::UnstructuredType => {
            let ty = staple_syntax::parse_type_fragment(&argument.syntax, true, ids)
                .ok()
                .filter(|ty| type_category_matches(expected, ty))?;
            node(ty.syntax())
        }
        MetaType::Pattern => {
            let pattern =
                staple_syntax::parse_pattern_fragment(&argument.syntax, true, ids).ok()?;
            node(pattern.syntax())
        }
        MetaType::Modifier => {
            let tokens = argument.syntax.tokens();
            let first = tokens.iter().position(|token| !token.kind.is_trivia())?;
            let last = tokens.iter().rposition(|token| !token.kind.is_trivia())?;
            syntax_tree(
                expected,
                &syntax_slice(&argument.syntax, first + 1, last),
                ids,
            )?
        }
        MetaType::Delimited(_, DelimitedMetaContents::Separated { .. }) => {
            let ArgTree::Group(_, contents) = syntax_tree(expected, &argument.syntax, ids)? else {
                return None;
            };
            *contents
        }
        _ if valid_modifier_argument(expected) => {
            let expression = argument
                .expression
                .as_ref()
                .filter(|expression| meta_type_matches(expected, expression))?;
            leaf_tree(SyntaxValue::from_expression(
                meta_argument_expression(expected, expression).clone(),
            ))?
        }
        _ => return None,
    };
    Some(ArgTree::Group(
        trimmed(&argument.syntax),
        Box::new(contents),
    ))
}

/// An argument written as an expression, read as the category `expected`.
fn expression_tree(expected: &MetaType, argument: &Expression, ids: &mut usize) -> Option<ArgTree> {
    if let Expression::VisibilityArgument(visibility) = argument {
        return matches!(
            expected,
            MetaType::Syntax | MetaType::SyntaxNode | MetaType::Visibility
        )
        .then(|| visibility_tree(visibility.kind));
    }
    match expected {
        MetaType::TypeParameter | MetaType::TypeParameters => {
            syntax_tree(expected, argument.syntax(), ids)
        }
        MetaType::Type | MetaType::ProductType | MetaType::UnstructuredType => {
            let ty = parse_type_argument(argument, ids)
                .filter(|ty| type_category_matches(expected, ty))?;
            Some(node(ty.syntax()))
        }
        MetaType::Pattern => Some(node(parse_pattern_argument(argument, ids)?.syntax())),
        MetaType::Visibility | MetaType::Item => None,
        MetaType::Comma | MetaType::Equals | MetaType::FatArrow => Some(node(argument.syntax())),
        MetaType::Delimited(_, _) => delimited_tree(expected, argument.syntax(), ids),
        _ => leaf_tree(SyntaxValue::from_expression(
            meta_argument_expression(expected, argument).clone(),
        )),
    }
}

/// Matches `syntax` against `expected` and returns its tree.
pub(super) fn syntax_tree(
    expected: &MetaType,
    syntax: &Syntax,
    ids: &mut usize,
) -> Option<ArgTree> {
    let length = syntax.tokens().len();
    match expected {
        MetaType::SlottedProduct(elements) => {
            slotted_trees(syntax, 0, length, elements, ids).map(ArgTree::List)
        }
        MetaType::Product(elements) => {
            let tokens = syntax.tokens();
            let first = tokens.iter().position(|token| !token.kind.is_trivia())?;
            let last = tokens.iter().rposition(|token| !token.kind.is_trivia())?;
            if tokens[first].kind != staple_syntax::TokenKind::LParen
                || tokens[last].kind != staple_syntax::TokenKind::RParen
                || matching_close(tokens, first) != Some(last)
            {
                return None;
            }
            product_trees(syntax, first + 1, last, elements, ids).map(ArgTree::List)
        }
        MetaType::Optional(element) => {
            if syntax.tokens().iter().all(|token| token.kind.is_trivia()) {
                Some(ArgTree::Absent)
            } else {
                syntax_tree(element, syntax, ids)
            }
        }
        MetaType::Sequence(element) => {
            sequence_trees(syntax, 0, length, element, ids).map(ArgTree::List)
        }
        MetaType::TypeParameter | MetaType::TypeParameters => {
            let (value, consumed) = parse_parameter_syntax(expected, syntax, ids)?;
            if skip_trivia(syntax.tokens(), consumed, length) != length {
                return None;
            }
            let MatchedValue::Syntax(value) = value else {
                return None;
            };
            leaf_tree(value)
        }
        MetaType::TypeBody => {
            let body = staple_syntax::parse_type_body_fragment(syntax, ids).ok()?;
            Some(type_body_tree(&body))
        }
        MetaType::Delimited(_, _) => delimited_tree(expected, syntax, ids),
        // A delimited fragment read as a node is a group of nodes.
        MetaType::SyntaxNode => match structural_syntax_value(syntax, &mut ids.clone())? {
            SyntaxValue::Delimited(delimited) => delimited_tree(
                &MetaType::Delimited(
                    delimited.kind,
                    DelimitedMetaContents::Sequence(Box::new(MetaType::SyntaxNode)),
                ),
                syntax,
                ids,
            ),
            _ => leaf_tree(structural_syntax_value(syntax, ids)?),
        },
        _ => leaf_tree(match_syntax_leaf(expected, syntax, ids)?),
    }
}

/// A leaf's tree: the fragment without the trivia around it. A doc comment
/// is a modifier with no tokens of its own, and a visibility's syntax need not
/// spell it, so both are written out.
fn leaf_tree(value: SyntaxValue) -> Option<ArgTree> {
    Some(match value {
        SyntaxValue::Items(items) => ArgTree::List(
            items
                .iter()
                .map(|item| {
                    ArgTree::Node(trimmed(&with_docs(
                        item,
                        super::syntax_ops::item_syntax(item).clone(),
                    )))
                })
                .collect(),
        ),
        SyntaxValue::Modifier(modifier) if modifier.invocation.doc.is_some() => {
            doc_tree(modifier.invocation.doc.as_deref().unwrap_or_default())
        }
        SyntaxValue::Visibility(visibility) => visibility_tree(visibility.kind),
        SyntaxValue::Delimited(_) => return None,
        value => node(value.syntax()?),
    })
}

fn node(syntax: &Syntax) -> ArgTree {
    ArgTree::Node(trimmed(syntax))
}

fn doc_tree(doc: &str) -> ArgTree {
    ArgTree::Node(written(&format!("///{doc}\n")))
}

fn visibility_tree(kind: VisibilityKind) -> ArgTree {
    ArgTree::Node(written(visibility_text(kind)))
}

fn visibility_text(kind: VisibilityKind) -> &'static str {
    match kind {
        VisibilityKind::Public => "pub",
        VisibilityKind::Package => "pub(package)",
        VisibilityKind::Private => "",
    }
}

/// A call's modifiers and visibility, as `MacroCallMetadata`'s two fields.
fn metadata_tree(metadata: &MacroCallMetadata) -> ArgTree {
    let modifiers = metadata
        .modifiers
        .iter()
        .filter_map(|invocation| {
            leaf_tree(SyntaxValue::Modifier(OpaqueModifier {
                invocation: invocation.clone(),
            }))
        })
        .collect();
    ArgTree::List(vec![
        ArgTree::List(modifiers),
        visibility_tree(metadata.visibility.kind),
    ])
}

/// A type declaration's body, written out as it is spelled.
fn type_body_tree(body: &staple_syntax::TypeBody) -> ArgTree {
    let underlying = || {
        body.underlying
            .as_ref()
            .map(|ty| ty.syntax().text())
            .unwrap_or_default()
    };
    ArgTree::Node(written(&match body.kind {
        TypeBodyKind::Alias => format!("= {}", underlying()),
        TypeBodyKind::Wrapper | TypeBodyKind::From => {
            let keyword = if body.kind == TypeBodyKind::From {
                "from"
            } else {
                "wrap"
            };
            let visibility = match visibility_text(body.representation.kind) {
                "" => String::new(),
                text => format!("{text} "),
            };
            format!("{keyword} {visibility}{}", underlying())
        }
        TypeBodyKind::Opaque => "opaque".to_owned(),
    }))
}

/// A delimited fragment: a group around its contents. A single slot is the
/// contents themselves.
fn delimited_tree(expected: &MetaType, syntax: &Syntax, ids: &mut usize) -> Option<ArgTree> {
    let MetaType::Delimited(kind, contents) = expected else {
        return None;
    };
    let tokens = syntax.tokens();
    let first = tokens.iter().position(|token| !token.kind.is_trivia())?;
    let last = tokens.iter().rposition(|token| !token.kind.is_trivia())?;
    if !delimiter_kind_matches(*kind, tokens, first, last) {
        return None;
    }
    let contents = match contents {
        DelimitedMetaContents::Slotted(elements) if elements.as_slice() == [MetaType::Syntax] => {
            node(&syntax_slice(syntax, first + 1, last))
        }
        DelimitedMetaContents::Slotted(elements) => {
            let mut trees = slotted_trees(syntax, first + 1, last, elements, ids)?;
            if trees.len() == 1 {
                trees.pop()?
            } else {
                ArgTree::List(trees)
            }
        }
        DelimitedMetaContents::Product(elements) => {
            ArgTree::List(product_trees(syntax, first + 1, last, elements, ids)?)
        }
        DelimitedMetaContents::Sequence(element) => {
            ArgTree::List(sequence_trees(syntax, first + 1, last, element, ids)?)
        }
        DelimitedMetaContents::Separated { element, separator } => {
            separated_trees(syntax, first + 1, last, element, separator, ids)?
        }
    };
    // Argument matching parses the group's expression too; parsing it here
    // keeps fresh syntax ids in step.
    let _ = staple_syntax::parse_expression_fragment(syntax, ids);
    Some(ArgTree::Group(trimmed(syntax), Box::new(contents)))
}

/// A separated list: its elements, its separator and its trailing separator,
/// absent when there is none.
fn separated_trees(
    parent: &Syntax,
    mut cursor: usize,
    end: usize,
    element: &MetaType,
    separator: &MetaType,
    ids: &mut usize,
) -> Option<ArgTree> {
    let modifier_prefixed = matches!(element, MetaType::SlottedProduct(elements) if matches!(elements.first(), Some(MetaType::Sequence(element)) if **element == MetaType::Modifier));
    if !modifier_prefixed {
        cursor = skip_trivia(parent.tokens(), cursor, end);
    }
    if constructed_separator(separator).is_none() {
        return None;
    }
    let separator_tree = node(&Syntax::compiler());
    let list = |elements, trailing: bool| {
        let trailing = if trailing {
            separator_tree.clone()
        } else {
            ArgTree::Absent
        };
        Some(ArgTree::List(vec![
            ArgTree::List(elements),
            separator_tree.clone(),
            trailing,
        ]))
    };
    if skip_trivia(parent.tokens(), cursor, end) == end {
        return list(Vec::new(), false);
    }
    let mut elements = Vec::new();
    loop {
        let (tree, separator_at) =
            tree_before_separator(parent, cursor, end, element, separator, ids)?;
        elements.push(tree);
        let Some(separator_at) = separator_at else {
            return list(elements, false);
        };
        let separator_end = separator_at + 1;
        syntax_tree(
            separator,
            &syntax_slice(parent, separator_at, separator_end),
            ids,
        )?;
        cursor = if modifier_prefixed {
            separator_end
        } else {
            skip_trivia(parent.tokens(), separator_end, end)
        };
        if skip_trivia(parent.tokens(), cursor, end) == end {
            return list(elements, true);
        }
    }
}

/// The element that ends at the first separator after `cursor` at which it
/// matches, and that separator.
fn tree_before_separator(
    parent: &Syntax,
    cursor: usize,
    end: usize,
    element: &MetaType,
    separator: &MetaType,
    ids: &mut usize,
) -> Option<(ArgTree, Option<usize>)> {
    let mut search = cursor;
    loop {
        let separator_at = find_top_level_separator(parent.tokens(), search, end, separator);
        let element_end =
            trim_trailing_trivia(parent.tokens(), cursor, separator_at.unwrap_or(end));
        let checkpoint = *ids;
        if element_end > cursor {
            let fragment = syntax_slice(parent, cursor, element_end);
            if let Some(tree) = syntax_tree(element, &fragment, ids) {
                return Some((tree, separator_at));
            }
        }
        *ids = checkpoint;
        search = separator_at? + 1;
    }
}

/// Comma-separated contents, one element per expected shape, with an optional
/// trailing comma.
fn product_trees(
    parent: &Syntax,
    mut cursor: usize,
    end: usize,
    expected: &[MetaType],
    ids: &mut usize,
) -> Option<Vec<ArgTree>> {
    let checkpoint = *ids;
    let mut trees = Vec::with_capacity(expected.len());
    let fail = |ids: &mut usize| {
        *ids = checkpoint;
        None
    };
    for (index, element) in expected.iter().enumerate() {
        cursor = skip_trivia(parent.tokens(), cursor, end);
        let Some((tree, separator_at)) =
            tree_before_separator(parent, cursor, end, element, &MetaType::Comma, ids)
        else {
            return fail(ids);
        };
        trees.push(tree);
        match separator_at {
            Some(separator_at) => cursor = separator_at + 1,
            None if index + 1 == expected.len() => cursor = end,
            None => return fail(ids),
        }
    }
    if skip_trivia(parent.tokens(), cursor, end) != end {
        return fail(ids);
    }
    Some(trees)
}

/// Juxtaposed contents, one tree per slot. A leading `Sequence<Modifier>`
/// takes the doc comments in front.
fn slotted_trees(
    parent: &Syntax,
    cursor: usize,
    end: usize,
    expected: &[MetaType],
    ids: &mut usize,
) -> Option<Vec<ArgTree>> {
    let Some((first, rest)) = expected.split_first() else {
        return (skip_trivia(parent.tokens(), cursor, end) == end).then(Vec::new);
    };
    let modifiers = matches!(first, MetaType::Sequence(element) if **element == MetaType::Modifier);
    let cursor = if modifiers {
        cursor
    } else {
        skip_trivia(parent.tokens(), cursor, end)
    };
    // Prepends `tree` to the leading sequence of `trees`.
    let prepend = |trees: &mut Vec<ArgTree>, tree: ArgTree| match trees.first_mut() {
        Some(ArgTree::List(sequence)) => {
            sequence.insert(0, tree);
            true
        }
        _ => false,
    };
    if let MetaType::Sequence(element) = first {
        if modifiers && let Some((docs, doc_end)) = leading_doc_modifiers(parent, cursor, end) {
            let checkpoint = *ids;
            if let Some(mut trees) = slotted_trees(parent, doc_end, end, expected, ids)
                && matches!(trees.first(), Some(ArgTree::List(_)))
            {
                for doc in docs.into_iter().rev() {
                    prepend(&mut trees, doc_tree(doc.doc.as_deref().unwrap_or_default()));
                }
                return Some(trees);
            }
            *ids = checkpoint;
            return None;
        }
        let cursor = skip_trivia(parent.tokens(), cursor, end);
        let checkpoint = *ids;
        if let Some(mut trees) = slotted_trees(parent, cursor, end, rest, ids) {
            trees.insert(0, ArgTree::List(Vec::new()));
            return Some(trees);
        }
        *ids = checkpoint;
        for candidate_end in candidate_ends(parent.tokens(), cursor, end) {
            let fragment = syntax_slice(parent, cursor, candidate_end);
            let checkpoint = *ids;
            if let Some(tree) = syntax_tree(element, &fragment, ids)
                && let Some(mut trees) = slotted_trees(parent, candidate_end, end, expected, ids)
                && prepend(&mut trees, tree.clone())
            {
                return Some(trees);
            }
            *ids = checkpoint;
        }
        return None;
    }
    if matches!(first, MetaType::Optional(_)) {
        let checkpoint = *ids;
        if let Some(mut trees) = slotted_trees(parent, cursor, end, rest, ids) {
            trees.insert(0, ArgTree::Absent);
            return Some(trees);
        }
        *ids = checkpoint;
    }
    for candidate_end in candidate_ends(parent.tokens(), cursor, end) {
        let fragment = syntax_slice(parent, cursor, candidate_end);
        let checkpoint = *ids;
        if let Some(tree) = syntax_tree(first, &fragment, ids)
            && let Some(mut trees) = slotted_trees(parent, candidate_end, end, rest, ids)
        {
            trees.insert(0, tree);
            return Some(trees);
        }
        *ids = checkpoint;
    }
    None
}

/// A sequence's elements, each the shortest fragment that matches, with doc
/// comments read as modifiers.
fn sequence_trees(
    parent: &Syntax,
    mut cursor: usize,
    end: usize,
    expected: &MetaType,
    ids: &mut usize,
) -> Option<Vec<ArgTree>> {
    let mut trees = Vec::new();
    loop {
        if *expected == MetaType::Modifier
            && let Some((docs, doc_end)) = leading_doc_modifiers(parent, cursor, end)
        {
            trees.extend(
                docs.iter()
                    .map(|doc| doc_tree(doc.doc.as_deref().unwrap_or_default())),
            );
            cursor = doc_end;
            continue;
        }
        cursor = skip_trivia(parent.tokens(), cursor, end);
        if cursor == end {
            return Some(trees);
        }
        let mut matched = None;
        for candidate_end in candidate_ends(parent.tokens(), cursor, end) {
            let fragment = syntax_slice(parent, cursor, candidate_end);
            let checkpoint = *ids;
            if let Some(tree) = syntax_tree(expected, &fragment, ids) {
                matched = Some((tree, candidate_end));
                break;
            }
            *ids = checkpoint;
        }
        let (tree, candidate_end) = matched?;
        trees.push(tree);
        cursor = candidate_end;
    }
}
