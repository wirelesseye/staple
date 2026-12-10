//! Macro signatures as meta types, and matching a call's arguments against
//! them: splitting the written syntax into one fragment per parameter,
//! checking each fragment's category, and ranking overloads by how specific
//! their signatures are.
use super::*;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum MetaType {
    Syntax,
    SyntaxNode,
    Expr,
    Ident(Option<String>),
    CallExpr,
    StringExpr,
    CharExpr,
    UnstructuredExpr,
    Type,
    /// A plain comma product type whose fields are exposed; see
    /// [`is_structured_product_type`].
    ProductType,
    /// One field of a [`MetaType::ProductType`]. Exposed for inspection only;
    /// it has no syntax of its own.
    ProductTypeField,
    UnstructuredType,
    Pattern,
    BindingPattern,
    NominalPattern,
    Item,
    Modifier,
    ModifierCall,
    UnstructuredModifier,
    ModifiedItem,
    TypeDeclarationItem,
    TypeBody,
    TypeParameter,
    TypeParameters,
    UnstructuredItem,
    Visibility,
    MacroCallMetadata,
    Comma,
    Equals,
    FatArrow,
    /// A slotted product shape `(A; B)`: its elements are juxtaposed.
    SlottedProduct(Vec<MetaType>),
    /// A product shape `(A, B)`: a parenthesized, comma-separated group.
    Product(Vec<MetaType>),
    Optional(Box<MetaType>),
    Sequence(Box<MetaType>),
    Delimited(DelimiterKind, DelimitedMetaContents),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum DelimiterKind {
    Parenthesized,
    Bracketed,
    Angled,
    Braced,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum DelimitedMetaContents {
    /// Juxtaposed contents, declared as a slotted product or a single shape.
    Slotted(Vec<MetaType>),
    /// Comma-separated contents, declared as a product.
    Product(Vec<MetaType>),
    Sequence(Box<MetaType>),
    Separated {
        element: Box<MetaType>,
        separator: Box<MetaType>,
    },
}

impl MetaType {
    pub(super) fn is_expression(&self) -> bool {
        matches!(
            self,
            Self::Expr
                | Self::Ident(_)
                | Self::CallExpr
                | Self::CharExpr
                | Self::StringExpr
                | Self::UnstructuredExpr
                | Self::Delimited(DelimiterKind::Parenthesized | DelimiterKind::Braced, _)
        )
    }
}

#[derive(Clone)]
#[allow(clippy::large_enum_variant)] // Short-lived: read as soon as it is matched.
pub(super) enum MatchedValue {
    Syntax(SyntaxValue),
    /// A product, an optional, a type body or a separated list. Matching
    /// needs only to know that the fragment has the shape; nothing reads what
    /// it holds.
    Structured,
    Sequence(Vec<MatchedValue>),
}

pub(super) fn meta_type(ty: &Type) -> Option<MetaType> {
    match ty {
        Type::Named(named) if named.namespace.is_none() => match named.name.as_str() {
            "Syntax" => Some(MetaType::Syntax),
            "SyntaxNode" => Some(MetaType::SyntaxNode),
            "Expr" => Some(MetaType::Expr),
            "Ident" => Some(MetaType::Ident(None)),
            "CallExpr" => Some(MetaType::CallExpr),
            "CharExpr" => Some(MetaType::CharExpr),
            "StringExpr" => Some(MetaType::StringExpr),
            "UnstructuredExpr" => Some(MetaType::UnstructuredExpr),
            "Type" => Some(MetaType::Type),
            "ProductType" => Some(MetaType::ProductType),
            "UnstructuredType" => Some(MetaType::UnstructuredType),
            "ProductTypeField" => Some(MetaType::ProductTypeField),
            "Pattern" => Some(MetaType::Pattern),
            "BindingPattern" => Some(MetaType::BindingPattern),
            "NominalPattern" => Some(MetaType::NominalPattern),
            "Item" => Some(MetaType::Item),
            "Modifier" => Some(MetaType::Modifier),
            "ModifierCall" => Some(MetaType::ModifierCall),
            "UnstructuredModifier" => Some(MetaType::UnstructuredModifier),
            "ModifiedItem" => Some(MetaType::ModifiedItem),
            "TypeDeclarationItem" => Some(MetaType::TypeDeclarationItem),
            "TypeBody" => Some(MetaType::TypeBody),
            "TypeParameter" => Some(MetaType::TypeParameter),
            "TypeParameters" => Some(MetaType::TypeParameters),
            "UnstructuredItem" => Some(MetaType::UnstructuredItem),
            "Visibility" => Some(MetaType::Visibility),
            "MacroCallMetadata" => Some(MetaType::MacroCallMetadata),
            "Comma" => Some(MetaType::Comma),
            "Equals" => Some(MetaType::Equals),
            "FatArrow" => Some(MetaType::FatArrow),
            _ => None,
        },
        Type::Application(application) => {
            if let Some(element) = sequence_meta_type(ty) {
                return Some(MetaType::Sequence(Box::new(element)));
            }
            if let Some(element) = applied_meta_type(application, "Option") {
                return Some(MetaType::Optional(Box::new(element)));
            }
            if let Some(element) = applied_meta_type(application, "Sequence") {
                return Some(MetaType::Sequence(Box::new(element)));
            }
            let Type::Named(callee) = application.callee.as_ref() else {
                return None;
            };
            if callee.namespace.is_some() {
                return None;
            }
            if let Some(kind) = delimiter_kind(&callee.name) {
                return delimiter_contents_meta(application.argument.as_ref())
                    .map(|contents| MetaType::Delimited(kind, contents));
            }
            if callee.name != "Ident" {
                return None;
            }
            match application.argument.as_ref() {
                Type::Named(argument)
                    if argument.namespace.is_none() && argument.name == "String" =>
                {
                    Some(MetaType::Ident(None))
                }
                Type::StringLiteral(literal) => {
                    staple_syntax::string_literal::decode(&literal.literal)
                        .ok()
                        .map(|spelling| MetaType::Ident(Some(spelling)))
                }
                _ => None,
            }
        }
        Type::Product(product)
            if product
                .elements
                .iter()
                .all(|element| element.name.is_none() && !element.spread) =>
        {
            let elements = product
                .elements
                .iter()
                .map(|element| meta_type(&element.ty))
                .collect::<Option<Vec<_>>>()?;
            // A slotted product juxtaposes its elements; a product is a
            // parenthesized, comma-separated group.
            Some(if product.slotted {
                MetaType::SlottedProduct(elements)
            } else {
                MetaType::Product(elements)
            })
        }
        _ => None,
    }
}

fn applied_meta_type(
    application: &staple_syntax::TypeApplication,
    expected: &str,
) -> Option<MetaType> {
    let Type::Named(callee) = application.callee.as_ref() else {
        return None;
    };
    (callee.namespace.is_none() && callee.name == expected)
        .then(|| meta_type(unwrap_singleton_product(&application.argument)))
        .flatten()
}

fn delimiter_kind(name: &str) -> Option<DelimiterKind> {
    match name {
        "Parenthesized" => Some(DelimiterKind::Parenthesized),
        "Bracketed" => Some(DelimiterKind::Bracketed),
        "Angled" => Some(DelimiterKind::Angled),
        "Braced" => Some(DelimiterKind::Braced),
        _ => None,
    }
}

fn delimiter_contents_meta(ty: &Type) -> Option<DelimitedMetaContents> {
    // A single element doesn't need the grouping parens that separate
    // multiple fixed contents, so `Parenthesized<Expr>` is read the same as
    // `Parenthesized<(Expr)>`.
    let Type::Product(product) = ty else {
        if let Some(element) = sequence_meta_type(ty) {
            return Some(DelimitedMetaContents::Sequence(Box::new(element)));
        }
        if let Some((element, separator)) = separated_meta_type(ty) {
            return Some(DelimitedMetaContents::Separated {
                element: Box::new(element),
                separator: Box::new(separator),
            });
        }
        return meta_type(ty).map(|single| DelimitedMetaContents::Slotted(vec![single]));
    };
    if product.elements.len() == 1
        && !product.elements[0].spread
        && let Some(element) = sequence_meta_type(&product.elements[0].ty)
    {
        return Some(DelimitedMetaContents::Sequence(Box::new(element)));
    }
    if product.elements.len() == 1
        && !product.elements[0].spread
        && let Some((element, separator)) = separated_meta_type(&product.elements[0].ty)
    {
        return Some(DelimitedMetaContents::Separated {
            element: Box::new(element),
            separator: Box::new(separator),
        });
    }
    let elements = product
        .elements
        .iter()
        .map(|element| {
            (!element.spread && element.name.is_none())
                .then(|| meta_type(&element.ty))
                .flatten()
        })
        .collect::<Option<Vec<_>>>()?;
    // Slotted contents `(A; B)` are juxtaposed, while product contents
    // `(A, B)` are separated by commas.
    Some(if product.slotted || elements.len() < 2 {
        DelimitedMetaContents::Slotted(elements)
    } else {
        DelimitedMetaContents::Product(elements)
    })
}

fn separated_meta_type(ty: &Type) -> Option<(MetaType, MetaType)> {
    let mut arguments = Vec::new();
    let mut current = ty;
    while let Type::Application(application) = current {
        arguments.push(application.argument.as_ref());
        current = application.callee.as_ref();
    }
    arguments.reverse();
    let Type::Named(name) = current else {
        return None;
    };
    if name.namespace.is_some() || name.name != "Separated" {
        return None;
    }
    let [element, separator] = arguments.as_slice() else {
        return None;
    };
    let separator = meta_type(separator)?;
    if separator != MetaType::Comma {
        return None;
    }
    Some((meta_type(unwrap_singleton_product(element))?, separator))
}

fn unwrap_singleton_product(mut ty: &Type) -> &Type {
    while let Type::Product(product) = ty
        && let [element] = product.elements.as_slice()
        && element.name.is_none()
        && !element.spread
    {
        ty = &element.ty;
    }
    ty
}

/// Reads `Sequence<T>` as a repeated syntax element of type `T`.
fn sequence_meta_type(ty: &Type) -> Option<MetaType> {
    let mut arguments = Vec::new();
    let mut current = ty;
    while let Type::Application(application) = current {
        arguments.push(application.argument.as_ref());
        current = application.callee.as_ref();
    }
    arguments.reverse();
    let Type::Named(name) = current else {
        return None;
    };
    if name.namespace.is_some() || name.name != "Sequence" || arguments.is_empty() {
        return None;
    }
    match arguments.as_slice() {
        [element] => meta_type(unwrap_singleton_product(element)),
        _ => None,
    }
}

pub(super) fn meta_type_contains_macro_call_metadata(meta: &MetaType) -> bool {
    match meta {
        MetaType::MacroCallMetadata => true,
        MetaType::SlottedProduct(elements) | MetaType::Product(elements) => {
            elements.iter().any(meta_type_contains_macro_call_metadata)
        }
        MetaType::Optional(element) | MetaType::Sequence(element) => {
            meta_type_contains_macro_call_metadata(element)
        }
        MetaType::Delimited(_, contents) => match contents {
            DelimitedMetaContents::Slotted(elements) | DelimitedMetaContents::Product(elements) => {
                elements.iter().any(meta_type_contains_macro_call_metadata)
            }
            DelimitedMetaContents::Sequence(element) => {
                meta_type_contains_macro_call_metadata(element)
            }
            DelimitedMetaContents::Separated { element, separator } => {
                meta_type_contains_macro_call_metadata(element)
                    || meta_type_contains_macro_call_metadata(separator)
            }
        },
        _ => false,
    }
}

pub(super) fn meta_type_matches(expected: &MetaType, argument: &Expression) -> bool {
    let expression_argument = meta_argument_expression(expected, argument);
    match expected {
        MetaType::TypeParameter | MetaType::TypeParameters => {
            let mut next_syntax_id = 0;
            match_syntax_fragment(expected, argument.syntax(), &mut next_syntax_id).is_some()
        }
        MetaType::Type | MetaType::ProductType | MetaType::UnstructuredType => {
            let mut next_syntax_id = 0;
            parse_type_argument(argument, &mut next_syntax_id)
                .is_some_and(|ty| type_category_matches(expected, &ty))
        }
        MetaType::Pattern | MetaType::BindingPattern | MetaType::NominalPattern => {
            let mut next_syntax_id = 0;
            parse_pattern_argument(argument, &mut next_syntax_id).is_some_and(|pattern| {
                matches!(expected, MetaType::Pattern)
                    || matches!(expected, MetaType::BindingPattern)
                        && matches!(pattern, Pattern::Binding(_))
                    || matches!(expected, MetaType::NominalPattern)
                        && matches!(pattern, Pattern::Nominal(_))
            })
        }
        MetaType::Visibility => matches!(argument, Expression::VisibilityArgument(_)),
        MetaType::MacroCallMetadata | MetaType::ProductTypeField => false,
        MetaType::Syntax => true,
        MetaType::SyntaxNode => !matches!(argument, Expression::SyntaxArgument(_)),
        MetaType::Expr => !matches!(
            argument,
            Expression::SyntaxArgument(_) | Expression::VisibilityArgument(_)
        ),
        MetaType::Ident(spelling) => match expression_argument {
            Expression::Name(name) if is_plain_identifier(name) => spelling
                .as_ref()
                .is_none_or(|expected| expected == &name.name),
            _ => false,
        },
        MetaType::CallExpr => matches!(expression_argument, Expression::Call(_)),
        MetaType::CharExpr => matches!(expression_argument, Expression::Char(_)),
        MetaType::StringExpr => matches!(expression_argument, Expression::String(_)),
        MetaType::UnstructuredExpr => !matches!(
            expression_argument,
            Expression::Name(_) | Expression::Call(_) | Expression::VisibilityArgument(_)
        ),
        MetaType::Item
        | MetaType::Modifier
        | MetaType::ModifierCall
        | MetaType::UnstructuredModifier
        | MetaType::ModifiedItem
        | MetaType::TypeDeclarationItem
        | MetaType::TypeBody
        | MetaType::UnstructuredItem
        | MetaType::SlottedProduct(_)
        | MetaType::Optional(_)
        | MetaType::Sequence(_) => false,
        MetaType::Comma => matches_single_token(argument.syntax(), staple_syntax::TokenKind::Comma),
        MetaType::Equals => {
            matches_single_token(argument.syntax(), staple_syntax::TokenKind::Equals)
        }
        MetaType::FatArrow => {
            matches_single_token(argument.syntax(), staple_syntax::TokenKind::FatArrow)
        }
        MetaType::Delimited(_, _) => {
            let mut next_syntax_id = 0;
            delimiter_argument_value(expected, argument.syntax(), &mut next_syntax_id).is_some()
        }
        MetaType::Product(_) => {
            let mut next_syntax_id = 0;
            match_syntax_fragment(expected, argument.syntax(), &mut next_syntax_id).is_some()
        }
    }
}

fn delimiter_argument_value(
    expected: &MetaType,
    syntax: &Syntax,
    next_syntax_id: &mut usize,
) -> Option<SyntaxValue> {
    let MetaType::Delimited(expected_kind, expected_contents) = expected else {
        return None;
    };
    let tokens = syntax.tokens();
    let first = tokens.iter().position(|token| !token.kind.is_trivia())?;
    let last = tokens.iter().rposition(|token| !token.kind.is_trivia())?;
    if !delimiter_kind_matches(*expected_kind, tokens, first, last) {
        return None;
    }
    let kind = *expected_kind;
    let contents = match expected_contents {
        DelimitedMetaContents::Slotted(elements) if elements.as_slice() == [MetaType::Syntax] => {
            Some(DelimitedValueContents::Slotted(vec![(
                None,
                MatchedValue::Syntax(SyntaxValue::Raw(syntax_slice(syntax, first + 1, last))),
            )]))
        }
        DelimitedMetaContents::Slotted(elements) => {
            match_slotted_contents(syntax, first + 1, last, elements, next_syntax_id)
                .map(DelimitedValueContents::Slotted)
        }
        DelimitedMetaContents::Product(elements) => {
            match_product_contents(syntax, first + 1, last, elements, next_syntax_id)
                .map(DelimitedValueContents::Product)
        }
        DelimitedMetaContents::Sequence(element) => {
            match_sequence_contents(syntax, first + 1, last, element, next_syntax_id)
                .map(DelimitedValueContents::Sequence)
        }
        DelimitedMetaContents::Separated { element, separator } => {
            match_separated_contents(syntax, first + 1, last, element, separator, next_syntax_id)
                .map(
                    |(elements, _, trailing)| DelimitedValueContents::Separated {
                        elements,
                        trailing,
                    },
                )
        }
    }?;
    let expression = staple_syntax::parse_expression_fragment(syntax, next_syntax_id)
        .ok()
        .map(Box::new);
    Some(SyntaxValue::Delimited(DelimitedSyntaxValue {
        kind,
        syntax: syntax.clone(),
        contents,
        generated: Vec::new(),
        expression,
    }))
}

/// Whether the tokens `first` and `last` delimit a group of the kind
/// `expected`.
pub(super) fn delimiter_kind_matches(
    expected: DelimiterKind,
    tokens: &[staple_syntax::SyntaxToken],
    first: usize,
    last: usize,
) -> bool {
    if expected == DelimiterKind::Angled {
        return tokens[first].text == "<" && matching_angle_close(tokens, first) == Some(last);
    }
    let kind = match (tokens[first].kind, tokens[last].kind) {
        (staple_syntax::TokenKind::LParen, staple_syntax::TokenKind::RParen) => {
            DelimiterKind::Parenthesized
        }
        (staple_syntax::TokenKind::LBracket, staple_syntax::TokenKind::RBracket) => {
            DelimiterKind::Bracketed
        }
        (staple_syntax::TokenKind::LBrace, staple_syntax::TokenKind::RBrace) => {
            DelimiterKind::Braced
        }
        _ => return false,
    };
    kind == expected
}

fn match_separated_contents(
    parent: &Syntax,
    mut cursor: usize,
    end: usize,
    element: &MetaType,
    separator: &MetaType,
    next_syntax_id: &mut usize,
) -> Option<(Vec<MatchedValue>, MatchedValue, bool)> {
    let modifier_prefixed = matches!(element, MetaType::SlottedProduct(elements) if matches!(elements.first(), Some(MetaType::Sequence(element)) if **element == MetaType::Modifier));
    if !modifier_prefixed {
        cursor = skip_trivia(parent.tokens(), cursor, end);
    }
    let separator_value = constructed_separator(separator)?;
    if skip_trivia(parent.tokens(), cursor, end) == end {
        return Some((Vec::new(), separator_value, false));
    }
    let mut elements = Vec::new();
    loop {
        let (value, separator_at) =
            match_before_separator(parent, cursor, end, element, separator, next_syntax_id)?;
        elements.push(value);
        let Some(separator_at) = separator_at else {
            return Some((elements, separator_value, false));
        };
        let separator_end = separator_at + 1;
        let separator_fragment = syntax_slice(parent, separator_at, separator_end);
        match_syntax_fragment(separator, &separator_fragment, next_syntax_id)?;
        cursor = if modifier_prefixed {
            separator_end
        } else {
            skip_trivia(parent.tokens(), separator_end, end)
        };
        if skip_trivia(parent.tokens(), cursor, end) == end {
            return Some((elements, separator_value, true));
        }
    }
}

/// Let the expected syntax grammar decide which comma ends an element. A comma
/// inside `Map<K, V>` is not a separator, while commas after comparisons are.
fn match_before_separator(
    parent: &Syntax,
    cursor: usize,
    end: usize,
    element: &MetaType,
    separator: &MetaType,
    next_syntax_id: &mut usize,
) -> Option<(MatchedValue, Option<usize>)> {
    let mut search = cursor;
    loop {
        let separator_at = find_top_level_separator(parent.tokens(), search, end, separator);
        let element_end =
            trim_trailing_trivia(parent.tokens(), cursor, separator_at.unwrap_or(end));
        let checkpoint = *next_syntax_id;
        if element_end > cursor {
            let fragment = syntax_slice(parent, cursor, element_end);
            if let Some(value) = match_syntax_fragment(element, &fragment, next_syntax_id) {
                return Some((value, separator_at));
            }
        }
        *next_syntax_id = checkpoint;
        search = separator_at? + 1;
    }
}

pub(super) fn constructed_separator(separator: &MetaType) -> Option<MatchedValue> {
    match separator {
        MetaType::Comma => Some(MatchedValue::Syntax(SyntaxValue::Comma(Syntax::compiler()))),
        _ => None,
    }
}

pub(super) fn find_top_level_separator(
    tokens: &[staple_syntax::SyntaxToken],
    cursor: usize,
    end: usize,
    separator: &MetaType,
) -> Option<usize> {
    let separator_kind = match separator {
        MetaType::Comma => staple_syntax::TokenKind::Comma,
        _ => return None,
    };
    let mut delimiters = Vec::new();
    for (index, token) in tokens.iter().enumerate().take(end).skip(cursor) {
        match token.kind {
            staple_syntax::TokenKind::LParen => delimiters.push(staple_syntax::TokenKind::RParen),
            staple_syntax::TokenKind::LBracket => {
                delimiters.push(staple_syntax::TokenKind::RBracket)
            }
            staple_syntax::TokenKind::LBrace => delimiters.push(staple_syntax::TokenKind::RBrace),
            staple_syntax::TokenKind::RParen
            | staple_syntax::TokenKind::RBracket
            | staple_syntax::TokenKind::RBrace => {
                if delimiters.last() == Some(&token.kind) {
                    delimiters.pop();
                }
            }
            kind if delimiters.is_empty() && kind == separator_kind => return Some(index),
            _ => {}
        }
    }
    None
}

pub(super) fn trim_trailing_trivia(
    tokens: &[staple_syntax::SyntaxToken],
    start: usize,
    mut end: usize,
) -> usize {
    while end > start && tokens[end - 1].kind.is_trivia() {
        end -= 1;
    }
    end
}

/// Matches comma-separated contents against a product shape: exactly one
/// element per expected shape, with an optional trailing comma.
fn match_product_contents(
    parent: &Syntax,
    mut cursor: usize,
    end: usize,
    expected: &[MetaType],
    next_syntax_id: &mut usize,
) -> Option<Vec<(Option<String>, MatchedValue)>> {
    let checkpoint = *next_syntax_id;
    let mut values = Vec::with_capacity(expected.len());
    for (index, element) in expected.iter().enumerate() {
        cursor = skip_trivia(parent.tokens(), cursor, end);
        let Some((value, separator_at)) = match_before_separator(
            parent,
            cursor,
            end,
            element,
            &MetaType::Comma,
            next_syntax_id,
        ) else {
            *next_syntax_id = checkpoint;
            return None;
        };
        values.push((None, value));
        match separator_at {
            Some(separator_at) => cursor = separator_at + 1,
            None if index + 1 == expected.len() => cursor = end,
            None => {
                *next_syntax_id = checkpoint;
                return None;
            }
        }
    }
    if skip_trivia(parent.tokens(), cursor, end) != end {
        *next_syntax_id = checkpoint;
        return None;
    }
    Some(values)
}

fn match_slotted_contents(
    parent: &Syntax,
    cursor: usize,
    end: usize,
    expected: &[MetaType],
    next_syntax_id: &mut usize,
) -> Option<Vec<(Option<String>, MatchedValue)>> {
    let Some((first, rest)) = expected.split_first() else {
        return (skip_trivia(parent.tokens(), cursor, end) == end).then(Vec::new);
    };
    let cursor = if matches!(first, MetaType::Sequence(element) if **element == MetaType::Modifier)
    {
        cursor
    } else {
        skip_trivia(parent.tokens(), cursor, end)
    };
    if let MetaType::Sequence(element) = first {
        if **element == MetaType::Modifier
            && let Some((docs, doc_end)) = leading_doc_modifiers(parent, cursor, end)
        {
            let checkpoint = *next_syntax_id;
            if let Some(mut values) =
                match_slotted_contents(parent, doc_end, end, expected, next_syntax_id)
                && let Some((_, MatchedValue::Sequence(sequence))) = values.first_mut()
            {
                for doc in docs.into_iter().rev() {
                    sequence.insert(
                        0,
                        MatchedValue::Syntax(SyntaxValue::Modifier(Box::new(OpaqueModifier {
                            invocation: doc,
                        }))),
                    );
                }
                return Some(values);
            }
            *next_syntax_id = checkpoint;
            return None;
        }
        let cursor = skip_trivia(parent.tokens(), cursor, end);
        let checkpoint = *next_syntax_id;
        if let Some(mut values) = match_slotted_contents(parent, cursor, end, rest, next_syntax_id)
        {
            values.insert(0, (None, MatchedValue::Sequence(Vec::new())));
            return Some(values);
        }
        *next_syntax_id = checkpoint;
        for candidate_end in candidate_ends(parent.tokens(), cursor, end) {
            let fragment = syntax_slice(parent, cursor, candidate_end);
            let checkpoint = *next_syntax_id;
            if let Some(value) = match_syntax_fragment(element, &fragment, next_syntax_id)
                && let Some(mut values) =
                    match_slotted_contents(parent, candidate_end, end, expected, next_syntax_id)
                && let Some((_, MatchedValue::Sequence(sequence))) = values.first_mut()
            {
                sequence.insert(0, value);
                return Some(values);
            }
            *next_syntax_id = checkpoint;
        }
        return None;
    }
    if matches!(first, MetaType::Optional(_)) {
        let checkpoint = *next_syntax_id;
        if let Some(mut values) = match_slotted_contents(parent, cursor, end, rest, next_syntax_id)
        {
            values.insert(0, (None, MatchedValue::Structured));
            return Some(values);
        }
        *next_syntax_id = checkpoint;
    }
    for candidate_end in candidate_ends(parent.tokens(), cursor, end) {
        let fragment = syntax_slice(parent, cursor, candidate_end);
        let checkpoint = *next_syntax_id;
        if let Some(value) = match_syntax_fragment(first, &fragment, next_syntax_id)
            && let Some(mut values) =
                match_slotted_contents(parent, candidate_end, end, rest, next_syntax_id)
        {
            values.insert(0, (None, value));
            return Some(values);
        }
        *next_syntax_id = checkpoint;
    }
    None
}

fn match_sequence_contents(
    parent: &Syntax,
    mut cursor: usize,
    end: usize,
    expected: &MetaType,
    next_syntax_id: &mut usize,
) -> Option<Vec<MatchedValue>> {
    let mut values = Vec::new();
    loop {
        if *expected == MetaType::Modifier
            && let Some((docs, doc_end)) = leading_doc_modifiers(parent, cursor, end)
        {
            for doc in docs {
                values.push(MatchedValue::Syntax(SyntaxValue::Modifier(Box::new(
                    OpaqueModifier { invocation: doc },
                ))));
            }
            cursor = doc_end;
            continue;
        }
        cursor = skip_trivia(parent.tokens(), cursor, end);
        if cursor == end {
            return Some(values);
        }
        let mut matched = None;
        for candidate_end in candidate_ends(parent.tokens(), cursor, end) {
            let fragment = syntax_slice(parent, cursor, candidate_end);
            let checkpoint = *next_syntax_id;
            if let Some(value) = match_syntax_fragment(expected, &fragment, next_syntax_id) {
                matched = Some((value, candidate_end));
                break;
            }
            *next_syntax_id = checkpoint;
        }
        let (value, candidate_end) = matched?;
        values.push(value);
        cursor = candidate_end;
    }
}

pub(super) fn leading_doc_modifiers(
    parent: &Syntax,
    start: usize,
    end: usize,
) -> Option<(Vec<staple_syntax::ModifierInvocation>, usize)> {
    let tokens = parent.tokens();
    let mut position = start;
    let mut line_start = start == 0
        || tokens[..start]
            .last()
            .is_some_and(|token| token.kind == staple_syntax::TokenKind::Newline);
    let mut docs = Vec::new();
    while position < end {
        let token = &tokens[position];
        match token.kind {
            staple_syntax::TokenKind::Whitespace => position += 1,
            staple_syntax::TokenKind::Newline => {
                line_start = true;
                position += 1;
            }
            staple_syntax::TokenKind::LineComment
                if line_start
                    && token.text.starts_with("///")
                    && !token.text.starts_with("////") =>
            {
                docs.push(staple_syntax::ModifierInvocation {
                    syntax: syntax_slice(parent, start, position + 1),
                    namespace: None,
                    name: "doc".to_owned(),
                    argument: None,
                    doc: Some(token.text[3..].to_owned()),
                });
                line_start = false;
                position += 1;
            }
            _ => break,
        }
    }
    (!docs.is_empty()).then_some((docs, position))
}

pub(super) fn match_syntax_fragment(
    expected: &MetaType,
    syntax: &Syntax,
    next_syntax_id: &mut usize,
) -> Option<MatchedValue> {
    match expected {
        MetaType::SlottedProduct(elements) => {
            match_slotted_contents(syntax, 0, syntax.tokens().len(), elements, next_syntax_id)?;
            return Some(MatchedValue::Structured);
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
            match_product_contents(syntax, first + 1, last, elements, next_syntax_id)?;
            return Some(MatchedValue::Structured);
        }
        MetaType::Optional(element) => {
            let empty = syntax.tokens().iter().all(|token| token.kind.is_trivia());
            return if empty {
                Some(MatchedValue::Structured)
            } else {
                match_syntax_fragment(element, syntax, next_syntax_id)
                    .map(|_| MatchedValue::Structured)
            };
        }
        MetaType::Sequence(element) => {
            let values =
                match_sequence_contents(syntax, 0, syntax.tokens().len(), element, next_syntax_id)?;
            return Some(MatchedValue::Sequence(values));
        }
        MetaType::TypeParameter | MetaType::TypeParameters => {
            let (value, consumed) = parse_parameter_syntax(expected, syntax, next_syntax_id)?;
            return (skip_trivia(syntax.tokens(), consumed, syntax.tokens().len())
                == syntax.tokens().len())
            .then_some(value);
        }
        MetaType::TypeBody => {
            staple_syntax::parse_type_body_fragment(syntax, next_syntax_id).ok()?;
            return Some(MatchedValue::Structured);
        }
        MetaType::Delimited(_, _) => {
            return delimiter_argument_value(expected, syntax, next_syntax_id)
                .map(MatchedValue::Syntax);
        }
        _ => {}
    }
    match_syntax_leaf(expected, syntax, next_syntax_id).map(MatchedValue::Syntax)
}

/// Matches `syntax` against a category that is one fragment, not a product,
/// sequence, option or delimited group.
pub(super) fn match_syntax_leaf(
    expected: &MetaType,
    syntax: &Syntax,
    next_syntax_id: &mut usize,
) -> Option<SyntaxValue> {
    let expression = || {
        let mut ids = *next_syntax_id;
        let value = staple_syntax::parse_expression_fragment(syntax, &mut ids).ok()?;
        Some((value, ids))
    };
    let syntax_value = match expected {
        MetaType::Ident(spelling) => {
            let mut tokens = syntax
                .tokens()
                .iter()
                .filter(|token| !token.kind.is_trivia());
            let token = tokens.next()?;
            if token.kind != staple_syntax::TokenKind::Identifier
                || tokens.next().is_some()
                || spelling
                    .as_ref()
                    .is_some_and(|expected| expected != &token.text)
            {
                return None;
            }
            SyntaxValue::Ident(staple_syntax::NameExpression {
                syntax: syntax.clone(),
                name: token.text.clone(),
            })
        }
        MetaType::Comma => {
            if !matches_single_token(syntax, staple_syntax::TokenKind::Comma) {
                return None;
            }
            SyntaxValue::Comma(syntax.clone())
        }
        MetaType::Equals => {
            if !matches_single_token(syntax, staple_syntax::TokenKind::Equals) {
                return None;
            }
            SyntaxValue::Equals(syntax.clone())
        }
        MetaType::FatArrow => {
            if !matches_single_token(syntax, staple_syntax::TokenKind::FatArrow) {
                return None;
            }
            SyntaxValue::FatArrow(syntax.clone())
        }
        MetaType::Expr
        | MetaType::CallExpr
        | MetaType::CharExpr
        | MetaType::StringExpr
        | MetaType::UnstructuredExpr => {
            let (value, ids) = expression()?;
            let value = SyntaxValue::from_expression(value);
            if matches!(expected, MetaType::CallExpr) && !matches!(value, SyntaxValue::Call(_))
                || matches!(expected, MetaType::CharExpr)
                    && !matches!(value, SyntaxValue::Unstructured(Expression::Char(_)))
                || matches!(expected, MetaType::StringExpr)
                    && !matches!(value, SyntaxValue::Unstructured(Expression::String(_)))
                || matches!(expected, MetaType::UnstructuredExpr)
                    && !matches!(value, SyntaxValue::Unstructured(_))
            {
                return None;
            }
            *next_syntax_id = ids;
            value
        }
        MetaType::Type | MetaType::ProductType | MetaType::UnstructuredType => {
            let ty = staple_syntax::parse_type_fragment(syntax, false, next_syntax_id).ok()?;
            if !type_category_matches(expected, &ty) {
                return None;
            }
            SyntaxValue::Type(ty)
        }
        MetaType::Pattern | MetaType::BindingPattern | MetaType::NominalPattern => {
            let pattern =
                staple_syntax::parse_pattern_fragment(syntax, false, next_syntax_id).ok()?;
            if matches!(expected, MetaType::BindingPattern)
                && !matches!(pattern, Pattern::Binding(_))
                || matches!(expected, MetaType::NominalPattern)
                    && !matches!(pattern, Pattern::Nominal(_))
            {
                return None;
            }
            SyntaxValue::Pattern(pattern)
        }
        MetaType::Item
        | MetaType::ModifiedItem
        | MetaType::TypeDeclarationItem
        | MetaType::UnstructuredItem => {
            let item = staple_syntax::parse_item_fragment(syntax, next_syntax_id).ok()?;
            if matches!(expected, MetaType::ModifiedItem) && !matches!(item, Item::Modified(_))
                || matches!(expected, MetaType::TypeDeclarationItem)
                    && !matches!(item, Item::TypeDeclaration(_))
                || matches!(expected, MetaType::UnstructuredItem)
                    && matches!(item, Item::Modified(_) | Item::TypeDeclaration(_))
            {
                return None;
            }
            SyntaxValue::Item(Box::new(item))
        }
        MetaType::Modifier | MetaType::ModifierCall | MetaType::UnstructuredModifier => {
            let invocation = staple_syntax::parse_modifier_fragment(syntax, next_syntax_id).ok()?;
            if matches!(expected, MetaType::ModifierCall) && invocation.doc.is_some()
                || matches!(expected, MetaType::UnstructuredModifier) && invocation.doc.is_none()
            {
                return None;
            }
            SyntaxValue::Modifier(Box::new(OpaqueModifier { invocation }))
        }
        MetaType::Visibility => {
            let (value, ids) = expression()?;
            let Expression::VisibilityArgument(value) = value else {
                return None;
            };
            *next_syntax_id = ids;
            SyntaxValue::Visibility(value)
        }
        MetaType::Syntax => SyntaxValue::Raw(syntax.clone()),
        MetaType::SyntaxNode => structural_syntax_value(syntax, next_syntax_id)?,
        MetaType::SlottedProduct(_)
        | MetaType::Product(_)
        | MetaType::Optional(_)
        | MetaType::Sequence(_)
        | MetaType::Delimited(_, _) => unreachable!("structured syntax is matched as a whole"),
        MetaType::TypeBody | MetaType::TypeParameter | MetaType::TypeParameters => {
            unreachable!("declaration syntax is matched before expression parsing")
        }
        MetaType::MacroCallMetadata => unreachable!(),
        // Only built from a product type's fields; it has no syntax to parse.
        MetaType::ProductTypeField => return None,
    };
    Some(syntax_value)
}

/// Whether a parsed type belongs to the `Type` subcategory `expected`.
pub(super) fn type_category_matches(expected: &MetaType, ty: &Type) -> bool {
    match expected {
        MetaType::ProductType => is_structured_product_type(ty),
        MetaType::UnstructuredType => !is_structured_product_type(ty),
        _ => true,
    }
}

pub(super) fn structural_syntax_value(
    syntax: &Syntax,
    next_syntax_id: &mut usize,
) -> Option<SyntaxValue> {
    let tokens = syntax
        .tokens()
        .iter()
        .filter(|token| !token.kind.is_trivia())
        .collect::<Vec<_>>();
    if let [token] = tokens.as_slice()
        && token.kind == staple_syntax::TokenKind::Identifier
    {
        return Some(SyntaxValue::Ident(staple_syntax::NameExpression {
            syntax: syntax.clone(),
            name: token.text.clone(),
        }));
    }
    if let [token] = tokens.as_slice()
        && token.kind == staple_syntax::TokenKind::Comma
    {
        return Some(SyntaxValue::Comma(syntax.clone()));
    }
    if let [token] = tokens.as_slice()
        && token.kind == staple_syntax::TokenKind::Equals
    {
        return Some(SyntaxValue::Equals(syntax.clone()));
    }
    if let [token] = tokens.as_slice()
        && token.kind == staple_syntax::TokenKind::FatArrow
    {
        return Some(SyntaxValue::FatArrow(syntax.clone()));
    }
    if let Some((open, close, kind)) =
        tokens
            .first()
            .zip(tokens.last())
            .and_then(|(open, close)| match (open.kind, close.kind) {
                (staple_syntax::TokenKind::LParen, staple_syntax::TokenKind::RParen) => {
                    Some((open, close, DelimiterKind::Parenthesized))
                }
                (staple_syntax::TokenKind::LBracket, staple_syntax::TokenKind::RBracket) => {
                    Some((open, close, DelimiterKind::Bracketed))
                }
                (staple_syntax::TokenKind::LBrace, staple_syntax::TokenKind::RBrace) => {
                    Some((open, close, DelimiterKind::Braced))
                }
                _ => None,
            })
    {
        let _ = (open, close);
        let expected = MetaType::Delimited(
            kind,
            DelimitedMetaContents::Sequence(Box::new(MetaType::SyntaxNode)),
        );
        // A group whose contents don't split into nodes, such as
        // `(inner.value)` with its `.`, is still whole syntax of another kind.
        if let Some(value) = delimiter_argument_value(&expected, syntax, next_syntax_id) {
            return Some(value);
        }
    }
    if let Ok(expression) = staple_syntax::parse_expression_fragment(syntax, next_syntax_id) {
        return Some(SyntaxValue::from_expression(expression));
    }
    if let Ok(item) = staple_syntax::parse_item_fragment(syntax, next_syntax_id) {
        return Some(SyntaxValue::Item(Box::new(item)));
    }
    if let Ok(ty) = staple_syntax::parse_type_fragment(syntax, false, next_syntax_id) {
        return Some(SyntaxValue::Type(ty));
    }
    staple_syntax::parse_pattern_fragment(syntax, false, next_syntax_id)
        .ok()
        .map(SyntaxValue::Pattern)
}

pub(super) fn candidate_ends(
    tokens: &[staple_syntax::SyntaxToken],
    cursor: usize,
    end: usize,
) -> impl Iterator<Item = usize> + '_ {
    (cursor + 1..=end).filter(|candidate| !tokens[candidate - 1].kind.is_trivia())
}

/// The matched arguments, how many call arguments they consumed, and the
/// effective parameters.
type MatchedArguments = (Vec<MacroArgument>, usize, Vec<(MetaType, bool)>);

pub(super) fn match_macro_arguments(
    definition: &MacroDefinition,
    arguments: &[&Expression],
    call_metadata: Option<&MacroCallMetadata>,
) -> Option<MatchedArguments> {
    let mut matched = Vec::with_capacity(definition.parameters.len());
    let mut effective = Vec::new();
    let mut parameter_index = 0;

    if definition.parameters.first() == Some(&MetaType::MacroCallMetadata) {
        matched.push(MacroArgument::Metadata(call_metadata.cloned().unwrap_or(
            MacroCallMetadata {
                modifiers: Vec::new(),
                visibility: private_visibility(),
            },
        )));
        parameter_index += 1;
    } else if call_metadata.is_some() {
        return None;
    }

    let consumed = match_macro_parameter_suffix(
        &definition.parameters[parameter_index..],
        arguments,
        0,
        &mut matched,
        &mut effective,
    )?;
    Some((matched, consumed, effective))
}

fn match_macro_parameter_suffix(
    parameters: &[MetaType],
    arguments: &[&Expression],
    argument_index: usize,
    matched: &mut Vec<MacroArgument>,
    effective: &mut Vec<(MetaType, bool)>,
) -> Option<usize> {
    let Some((expected, rest)) = parameters.split_first() else {
        return Some(argument_index);
    };
    match expected {
        MetaType::Optional(element) => {
            let checkpoint = matched.len();
            let effective_checkpoint = effective.len();
            if let Some(argument) = arguments.get(argument_index)
                && match_syntax_fragment(element, argument.syntax(), &mut 0).is_some()
            {
                matched.push(MacroArgument::Optional(Some((*argument).clone())));
                effective.push(((**element).clone(), false));
                if let Some(consumed) = match_macro_parameter_suffix(
                    rest,
                    arguments,
                    argument_index + 1,
                    matched,
                    effective,
                ) {
                    return Some(consumed);
                }
                matched.truncate(checkpoint);
                effective.truncate(effective_checkpoint);
            }
            matched.push(MacroArgument::Optional(None));
            let result =
                match_macro_parameter_suffix(rest, arguments, argument_index, matched, effective);
            if result.is_none() {
                matched.truncate(checkpoint);
            }
            result
        }
        MetaType::Visibility => {
            let matched_len = matched.len();
            let effective_len = effective.len();
            if let Some(Expression::VisibilityArgument(visibility)) =
                arguments.get(argument_index).copied()
            {
                matched.push(MacroArgument::Visibility(visibility.clone()));
                effective.push((MetaType::Visibility, false));
                if let Some(consumed) = match_macro_parameter_suffix(
                    rest,
                    arguments,
                    argument_index + 1,
                    matched,
                    effective,
                ) {
                    return Some(consumed);
                }
                matched.truncate(matched_len);
                effective.truncate(effective_len);
            }
            matched.push(MacroArgument::Visibility(private_visibility()));
            let result =
                match_macro_parameter_suffix(rest, arguments, argument_index, matched, effective);
            if result.is_none() {
                matched.truncate(matched_len);
                effective.truncate(effective_len);
            }
            result
        }
        MetaType::Sequence(element) => {
            let mut maximum = argument_index;
            while arguments
                .get(maximum)
                .is_some_and(|argument| meta_type_matches(element, argument))
            {
                maximum += 1;
            }
            for end in (argument_index..=maximum).rev() {
                let matched_len = matched.len();
                let effective_len = effective.len();
                matched.push(MacroArgument::Sequence(
                    arguments[argument_index..end]
                        .iter()
                        .map(|argument| (*argument).clone())
                        .collect(),
                ));
                effective.extend((argument_index..end).map(|_| ((**element).clone(), true)));
                if let Some(consumed) =
                    match_macro_parameter_suffix(rest, arguments, end, matched, effective)
                {
                    return Some(consumed);
                }
                matched.truncate(matched_len);
                effective.truncate(effective_len);
            }
            None
        }
        MetaType::MacroCallMetadata => None,
        _ => {
            let argument = arguments.get(argument_index).copied()?;
            if !meta_type_matches(expected, argument) {
                return None;
            }
            let matched_len = matched.len();
            let effective_len = effective.len();
            matched.push(MacroArgument::Expression(argument.clone()));
            effective.push((expected.clone(), false));
            let result = match_macro_parameter_suffix(
                rest,
                arguments,
                argument_index + 1,
                matched,
                effective,
            );
            if result.is_none() {
                matched.truncate(matched_len);
                effective.truncate(effective_len);
            }
            result
        }
    }
}

pub(super) fn private_visibility() -> VisibilitySyntax {
    VisibilitySyntax {
        syntax: Syntax::compiler(),
        kind: VisibilityKind::Private,
    }
}

/// Unwraps a modifier's declared leading-argument type, which must be
/// spelled `Parenthesized<(...)>` to match how every other delimited macro
/// argument is declared, down to the single meta type it wraps.
pub(super) fn modifier_argument_meta_type(declared: &MetaType) -> Option<&MetaType> {
    if matches!(declared, MetaType::Delimited(DelimiterKind::Parenthesized, DelimitedMetaContents::Separated { element, separator }) if **element == MetaType::Modifier && **separator == MetaType::Comma)
    {
        return Some(declared);
    }
    let MetaType::Delimited(DelimiterKind::Parenthesized, DelimitedMetaContents::Slotted(inner)) =
        declared
    else {
        return None;
    };
    match inner.as_slice() {
        [expected] => Some(expected),
        _ => None,
    }
}

pub(super) fn modifier_argument_matches(expected: &MetaType, argument: &ModifierArgument) -> bool {
    parse_modifier_argument_value(expected, argument, &mut 0).is_some()
}

pub(super) fn valid_modifier_argument(expected: &MetaType) -> bool {
    matches!(
        expected,
        MetaType::Expr
            | MetaType::Ident(_)
            | MetaType::CallExpr
            | MetaType::UnstructuredExpr
            | MetaType::Type
            | MetaType::ProductType
            | MetaType::UnstructuredType
            | MetaType::Pattern
            | MetaType::Modifier
    ) || matches!(expected, MetaType::Delimited(DelimiterKind::Parenthesized, DelimitedMetaContents::Separated { element, separator }) if **element == MetaType::Modifier && **separator == MetaType::Comma)
}

pub(super) fn parse_modifier_argument_value(
    expected: &MetaType,
    argument: &ModifierArgument,
    ids: &mut usize,
) -> Option<MatchedValue> {
    match expected {
        MetaType::Type | MetaType::ProductType | MetaType::UnstructuredType => {
            staple_syntax::parse_type_fragment(&argument.syntax, true, ids)
                .ok()
                .filter(|value| type_category_matches(expected, value))
                .map(|value| MatchedValue::Syntax(SyntaxValue::Type(value)))
        }
        MetaType::Pattern => staple_syntax::parse_pattern_fragment(&argument.syntax, true, ids)
            .ok()
            .map(|value| MatchedValue::Syntax(SyntaxValue::Pattern(value))),
        MetaType::Modifier => {
            let tokens = argument.syntax.tokens();
            let first = tokens.iter().position(|token| !token.kind.is_trivia())?;
            let last = tokens.iter().rposition(|token| !token.kind.is_trivia())?;
            match_syntax_fragment(
                expected,
                &syntax_slice(&argument.syntax, first + 1, last),
                ids,
            )
        }
        MetaType::Delimited(_, DelimitedMetaContents::Separated { .. }) => {
            let SyntaxValue::Delimited(value) =
                delimiter_argument_value(expected, &argument.syntax, ids)?
            else {
                return None;
            };
            matches!(value.contents, DelimitedValueContents::Separated { .. })
                .then_some(MatchedValue::Structured)
        }
        _ if valid_modifier_argument(expected) => argument
            .expression
            .as_ref()
            .filter(|expression| meta_type_matches(expected, expression))
            .map(|expression| {
                MatchedValue::Syntax(SyntaxValue::from_expression(
                    meta_argument_expression(expected, expression).clone(),
                ))
            }),
        _ => None,
    }
}

fn category_argument_syntax(argument: &Expression) -> Option<(&Syntax, bool)> {
    match argument {
        Expression::SyntaxArgument(argument) => Some((&argument.syntax, true)),
        Expression::Product(product) => Some((&product.syntax, true)),
        Expression::Name(name) => Some((&name.syntax, false)),
        Expression::Access(access) => Some((&access.syntax, false)),
        Expression::Char(c) => Some((&c.syntax, false)),
        Expression::String(string) => Some((&string.syntax, false)),
        _ => None,
    }
}

/// Reinterprets an expression-shaped macro argument as type syntax.
///
/// Parentheses normally delimit a compound category argument and are removed.
/// If their contents are not a complete type, retry with the parentheses as
/// part of the type so product types can use their natural spelling.
pub(super) fn parse_type_argument(
    argument: &Expression,
    next_syntax_id: &mut usize,
) -> Option<Type> {
    let (syntax, grouped) = category_argument_syntax(argument)?;
    if grouped && let Ok(ty) = staple_syntax::parse_type_fragment(syntax, true, next_syntax_id) {
        return Some(ty);
    }
    staple_syntax::parse_type_fragment(syntax, false, next_syntax_id).ok()
}

/// Reinterprets an expression-shaped macro argument as pattern syntax.
///
/// As with types, preserve the existing grouping interpretation when it is
/// valid, then retain the parentheses when they form the pattern itself. This
/// lets `(left, right)` be captured directly as a product pattern while keeping
/// `((left, right))` and `(Some value)` compatible with existing macros.
pub(super) fn parse_pattern_argument(
    argument: &Expression,
    next_syntax_id: &mut usize,
) -> Option<Pattern> {
    let (syntax, grouped) = category_argument_syntax(argument)?;
    if grouped
        && let Ok(pattern) = staple_syntax::parse_pattern_fragment(syntax, true, next_syntax_id)
    {
        return Some(pattern);
    }
    staple_syntax::parse_pattern_fragment(syntax, false, next_syntax_id).ok()
}

pub(super) fn meta_argument_expression<'a>(
    expected: &MetaType,
    argument: &'a Expression,
) -> &'a Expression {
    if matches!(
        expected,
        MetaType::Syntax | MetaType::SyntaxNode | MetaType::Expr
    ) {
        return argument;
    }
    let mut argument = argument;
    while let Expression::Product(product) = argument
        && let [element] = product.elements.as_slice()
        && element.name.is_none()
        && !element.spread
    {
        argument = &element.value;
    }
    argument
}

fn meta_type_at_least_as_specific(left: &MetaType, right: &MetaType) -> bool {
    left == right
        || matches!(right, MetaType::Syntax)
        || matches!(right, MetaType::SyntaxNode) && !matches!(left, MetaType::Syntax)
        || matches!(left, MetaType::Delimited(_, _))
            && matches!(right, MetaType::Expr | MetaType::Type | MetaType::Pattern)
        || match (left, right) {
            (MetaType::SlottedProduct(left), MetaType::SlottedProduct(right))
            | (MetaType::Product(left), MetaType::Product(right)) => {
                left.len() == right.len()
                    && left
                        .iter()
                        .zip(right)
                        .all(|(left, right)| meta_type_at_least_as_specific(left, right))
            }
            (MetaType::Optional(left), MetaType::Optional(right))
            | (MetaType::Sequence(left), MetaType::Sequence(right)) => {
                meta_type_at_least_as_specific(left, right)
            }
            (
                MetaType::Delimited(left_kind, left_contents),
                MetaType::Delimited(right_kind, right_contents),
            ) if left_kind == right_kind => {
                contents_at_least_as_specific(left_contents, right_contents)
            }
            _ => false,
        }
        || matches!(
            (left, right),
            (MetaType::Ident(_), MetaType::Expr)
                | (MetaType::CallExpr, MetaType::Expr)
                | (MetaType::UnstructuredExpr, MetaType::Expr)
                | (MetaType::ProductType, MetaType::Type)
                | (MetaType::UnstructuredType, MetaType::Type)
                | (MetaType::Ident(Some(_)), MetaType::Ident(None))
        )
}

fn contents_at_least_as_specific(
    left: &DelimitedMetaContents,
    right: &DelimitedMetaContents,
) -> bool {
    match (left, right) {
        (DelimitedMetaContents::Slotted(left), DelimitedMetaContents::Slotted(right))
        | (DelimitedMetaContents::Product(left), DelimitedMetaContents::Product(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| meta_type_at_least_as_specific(left, right))
        }
        (DelimitedMetaContents::Sequence(left), DelimitedMetaContents::Sequence(right)) => {
            meta_type_at_least_as_specific(left, right)
        }
        (DelimitedMetaContents::Slotted(left), DelimitedMetaContents::Sequence(right)) => left
            .iter()
            .all(|left| meta_type_at_least_as_specific(left, right)),
        (DelimitedMetaContents::Sequence(_), DelimitedMetaContents::Slotted(_)) => false,
        (
            DelimitedMetaContents::Separated {
                element: left_element,
                separator: left_separator,
            },
            DelimitedMetaContents::Separated {
                element: right_element,
                separator: right_separator,
            },
        ) => {
            meta_type_at_least_as_specific(left_element, right_element)
                && meta_type_at_least_as_specific(left_separator, right_separator)
        }
        (
            DelimitedMetaContents::Separated { element, separator },
            DelimitedMetaContents::Sequence(right),
        ) => {
            meta_type_at_least_as_specific(element, right)
                && meta_type_at_least_as_specific(separator, right)
        }
        (
            DelimitedMetaContents::Slotted(left),
            DelimitedMetaContents::Separated { element, separator },
        ) => fixed_matches_separated(left, element, separator),
        (
            DelimitedMetaContents::Product(left),
            DelimitedMetaContents::Separated { element, .. },
        ) => left
            .iter()
            .all(|left| meta_type_at_least_as_specific(left, element)),
        (DelimitedMetaContents::Sequence(_), DelimitedMetaContents::Separated { .. })
        | (DelimitedMetaContents::Separated { .. }, DelimitedMetaContents::Slotted(_))
        | (DelimitedMetaContents::Separated { .. }, DelimitedMetaContents::Product(_))
        | (DelimitedMetaContents::Product(_), DelimitedMetaContents::Slotted(_))
        | (DelimitedMetaContents::Product(_), DelimitedMetaContents::Sequence(_))
        | (DelimitedMetaContents::Slotted(_), DelimitedMetaContents::Product(_))
        | (DelimitedMetaContents::Sequence(_), DelimitedMetaContents::Product(_)) => false,
    }
}

fn fixed_matches_separated(left: &[MetaType], element: &MetaType, separator: &MetaType) -> bool {
    left.iter().enumerate().all(|(index, value)| {
        meta_type_at_least_as_specific(value, if index % 2 == 0 { element } else { separator })
    })
}

pub(super) fn signature_more_specific(left: &[MetaType], right: &[MetaType]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(left, right)| meta_type_at_least_as_specific(left, right))
        && left != right
}

pub(super) fn effective_signature_more_specific(
    left: &[(MetaType, bool)],
    right: &[(MetaType, bool)],
) -> bool {
    left.len() == right.len()
        && left.iter().zip(right).all(
            |((left_type, left_repeated), (right_type, right_repeated))| {
                meta_type_at_least_as_specific(left_type, right_type)
                    && (!left_repeated || *right_repeated)
            },
        )
        && left != right
}

pub(super) fn format_meta_signature(parameters: &[MetaType]) -> String {
    let rendered = parameters
        .iter()
        .map(|parameter| match parameter {
            MetaType::Syntax => "Syntax".to_owned(),
            MetaType::SyntaxNode => "SyntaxNode".to_owned(),
            MetaType::Expr => "Expr".to_owned(),
            MetaType::Ident(None) => "Ident<String>".to_owned(),
            MetaType::Ident(Some(spelling)) => format!("Ident<{spelling:?}>"),
            MetaType::CallExpr => "CallExpr".to_owned(),
            MetaType::CharExpr => "CharExpr".to_owned(),
            MetaType::StringExpr => "StringExpr".to_owned(),
            MetaType::UnstructuredExpr => "UnstructuredExpr".to_owned(),
            MetaType::Type => "Type".to_owned(),
            MetaType::ProductType => "ProductType".to_owned(),
            MetaType::ProductTypeField => "ProductTypeField".to_owned(),
            MetaType::UnstructuredType => "UnstructuredType".to_owned(),
            MetaType::Pattern => "Pattern".to_owned(),
            MetaType::BindingPattern => "BindingPattern".to_owned(),
            MetaType::NominalPattern => "NominalPattern".to_owned(),
            MetaType::Item => "Item".to_owned(),
            MetaType::Modifier => "Modifier".to_owned(),
            MetaType::ModifierCall => "ModifierCall".to_owned(),
            MetaType::UnstructuredModifier => "UnstructuredModifier".to_owned(),
            MetaType::ModifiedItem => "ModifiedItem".to_owned(),
            MetaType::TypeDeclarationItem => "TypeDeclarationItem".to_owned(),
            MetaType::TypeBody => "TypeBody".to_owned(),
            MetaType::TypeParameter => "TypeParameter".to_owned(),
            MetaType::TypeParameters => "TypeParameters".to_owned(),
            MetaType::UnstructuredItem => "UnstructuredItem".to_owned(),
            MetaType::Visibility => "Visibility".to_owned(),
            MetaType::MacroCallMetadata => "MacroCallMetadata".to_owned(),
            MetaType::Comma => "Comma".to_owned(),
            MetaType::Equals => "Equals".to_owned(),
            MetaType::FatArrow => "FatArrow".to_owned(),
            MetaType::SlottedProduct(_)
            | MetaType::Product(_)
            | MetaType::Optional(_)
            | MetaType::Sequence(_) => format_meta_type(parameter),
            MetaType::Delimited(_, _) => format_meta_type(parameter),
        })
        .collect::<Vec<_>>()
        .join("; ");
    if parameters.len() > 1 {
        format!("({rendered})")
    } else {
        rendered
    }
}

pub(crate) fn format_meta_type(meta: &MetaType) -> String {
    match meta {
        MetaType::Syntax => "Syntax".to_owned(),
        MetaType::SyntaxNode => "SyntaxNode".to_owned(),
        MetaType::Expr => "Expr".to_owned(),
        MetaType::Ident(None) => "Ident<String>".to_owned(),
        MetaType::Ident(Some(spelling)) => format!("Ident<{spelling:?}>"),
        MetaType::CallExpr => "CallExpr".to_owned(),
        MetaType::CharExpr => "CharExpr".to_owned(),
        MetaType::StringExpr => "StringExpr".to_owned(),
        MetaType::UnstructuredExpr => "UnstructuredExpr".to_owned(),
        MetaType::Type => "Type".to_owned(),
        MetaType::ProductType => "ProductType".to_owned(),
        MetaType::ProductTypeField => "ProductTypeField".to_owned(),
        MetaType::UnstructuredType => "UnstructuredType".to_owned(),
        MetaType::Pattern => "Pattern".to_owned(),
        MetaType::BindingPattern => "BindingPattern".to_owned(),
        MetaType::NominalPattern => "NominalPattern".to_owned(),
        MetaType::Item => "Item".to_owned(),
        MetaType::Modifier => "Modifier".to_owned(),
        MetaType::ModifierCall => "ModifierCall".to_owned(),
        MetaType::UnstructuredModifier => "UnstructuredModifier".to_owned(),
        MetaType::ModifiedItem => "ModifiedItem".to_owned(),
        MetaType::TypeDeclarationItem => "TypeDeclarationItem".to_owned(),
        MetaType::TypeBody => "TypeBody".to_owned(),
        MetaType::TypeParameter => "TypeParameter".to_owned(),
        MetaType::TypeParameters => "TypeParameters".to_owned(),
        MetaType::UnstructuredItem => "UnstructuredItem".to_owned(),
        MetaType::Visibility => "Visibility".to_owned(),
        MetaType::MacroCallMetadata => "MacroCallMetadata".to_owned(),
        MetaType::Comma => "Comma".to_owned(),
        MetaType::Equals => "Equals".to_owned(),
        MetaType::FatArrow => "FatArrow".to_owned(),
        MetaType::SlottedProduct(elements) => format_meta_elements(elements, "; "),
        MetaType::Product(elements) => format_meta_elements(elements, ", "),
        MetaType::Optional(element) => format!("Option<{}>", format_meta_type(element)),
        MetaType::Sequence(element) => format!("Sequence<{}>", format_meta_type(element)),
        MetaType::Delimited(kind, contents) => {
            let name = match kind {
                DelimiterKind::Parenthesized => "Parenthesized",
                DelimiterKind::Bracketed => "Bracketed",
                DelimiterKind::Angled => "Angled",
                DelimiterKind::Braced => "Braced",
            };
            let contents = match contents {
                DelimitedMetaContents::Slotted(elements) if elements.len() == 1 => {
                    format_meta_type(&elements[0])
                }
                DelimitedMetaContents::Slotted(elements) => format_meta_elements(elements, "; "),
                DelimitedMetaContents::Product(elements) => format_meta_elements(elements, ", "),
                DelimitedMetaContents::Sequence(element) => {
                    format!("Sequence<{}>", format_meta_type(element))
                }
                DelimitedMetaContents::Separated { element, separator } => format!(
                    "Separated<{}, {}>",
                    format_meta_type(element),
                    format_meta_type(separator)
                ),
            };
            format!("{name}<{contents}>")
        }
    }
}

fn format_meta_elements(elements: &[MetaType], separator: &str) -> String {
    format!(
        "({})",
        elements
            .iter()
            .map(format_meta_type)
            .collect::<Vec<_>>()
            .join(separator)
    )
}

pub(super) fn vocabulary_argument_meta(ty: &Type) -> Option<MetaType> {
    let expected = if let Some((element, separator)) = separated_meta_type(ty) {
        MetaType::Delimited(
            DelimiterKind::Parenthesized,
            DelimitedMetaContents::Separated {
                element: Box::new(element),
                separator: Box::new(separator),
            },
        )
    } else {
        meta_type(ty)?
    };
    valid_modifier_argument(&expected).then_some(expected)
}
