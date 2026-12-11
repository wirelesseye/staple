//! Reconstructs source text for the entry module after macro expansion, for
//! `staple expand`.
//!
//! Macro expansion rewrites the AST in place but only regenerates a node's
//! token stream when the whole node is replaced wholesale (a top-level
//! item-position macro). For an expansion nested inside otherwise-untouched
//! syntax — a macro call in a function body, a `parse_quote` splice — the
//! enclosing node keeps its pre-expansion tokens, so [`Syntax::text`] alone is
//! stale there.
//!
//! This module walks the expanded AST and splices each faithful subtree's text
//! back into its parent:
//!
//!   * A subtree with no generated syntax anywhere inside it is emitted
//!     verbatim from its own tokens ([`Syntax::text`]).
//!   * Otherwise the node is rebuilt: its parent's tokens are emitted with the
//!     token span of every changed child replaced by that child's rendered
//!     text, recursively.
//!
//! An expansion made only of the caller's own code is not marked as generated,
//! so the expander also records the call each expansion replaced
//! ([`Program::expanded_call`]).
//!
//! Generated ([`Syntax::is_generated`]) nodes are emitted from their expanded
//! fields, including declaration types and patterns. Inline modules are read
//! from the expanded flattened module table rather than their parsed snapshot.
//! The completed source is parsed again before it is returned.

use crate::Program;
use staple_syntax::{
    Accessor, BlockExpression, Expression, Item, LogicalOperator, ParseError, Pattern,
    StringInterpolationFormat, StringTemplatePart, Submodule, Syntax, SyntaxToken, TokenKind,
    Visibility, format_token_stream, lex, parse,
};

/// Renders the entry module of `program` (already macro-expanded) as source.
pub fn render_expanded_module(program: &Program) -> Result<String, ParseError> {
    let module = &program.module(program.entry()).syntax;
    let mut output = String::new();
    render_items(program, &module.items, 0, &mut output);
    if !output.ends_with('\n') {
        output.push('\n');
    }
    let output = format_token_stream(&lex(&output));
    parse(&output)?;
    Ok(output)
}

fn render_items(program: &Program, items: &[Item], indent: usize, output: &mut String) {
    for item in items {
        if let Item::Submodule(submodule) = item {
            output.push_str(&indent_lines(&submodule_header(submodule), indent));
            output.push('\n');
            let items = program
                .child_module(submodule.syntax.id)
                .map(|module| program.module(module).syntax.items.as_slice())
                .unwrap_or(&submodule.module.items);
            render_items(program, items, indent + 1, output);
            output.push_str(&indent_lines("}", indent));
            output.push_str("\n\n");
            continue;
        }
        let text = render_item(program, item);
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        output.push_str(&indent_lines(text, indent));
        output.push_str(if indent == 0 { "\n\n" } else { "\n" });
    }
}

fn indent_lines(text: &str, indent: usize) -> String {
    if indent == 0 {
        return text.to_owned();
    }
    let pad = "    ".repeat(indent);
    text.lines()
        .map(|line| {
            if line.is_empty() {
                String::new()
            } else {
                format!("{pad}{line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn submodule_header(submodule: &Submodule) -> String {
    if submodule.companion {
        let target = submodule
            .companion_target
            .as_ref()
            .map(|ty| ty.syntax().text().trim().to_owned())
            .unwrap_or_else(|| submodule.name.clone());
        format!("companion {target} {{")
    } else {
        let visibility = match submodule.visibility {
            Visibility::Public => "pub ",
            Visibility::Package => "pub(package) ",
            Visibility::Private => "",
        };
        format!("{visibility}mod {} {{", submodule.name)
    }
}

// --- items --------------------------------------------------------------------

fn render_item(program: &Program, item: &Item) -> String {
    if !item_has_generated(program, item) {
        return item.syntax().text().trim().to_owned();
    }
    match item {
        Item::Expression(expression) => render_expr(program, expression),
        Item::Binding(binding) if binding.syntax.is_generated() => render_binding(program, binding),
        Item::Binding(binding) => match &binding.value {
            Some(value) => prefixed(program, &binding.syntax, TokenKind::Equals, value),
            None => binding.syntax.text().trim().to_owned(),
        },
        Item::PatternBinding(binding) if binding.syntax.is_generated() => format!(
            "let {}{} = {}",
            match binding.kind {
                staple_syntax::PatternBindingKind::Irrefutable => "",
                staple_syntax::PatternBindingKind::Propagating => "?",
            },
            render_pattern(&binding.pattern),
            render_expr(program, &binding.value),
        ),
        Item::PatternBinding(binding) => {
            prefixed(program, &binding.syntax, TokenKind::Equals, &binding.value)
        }
        Item::Assignment(assignment) => format!(
            "{} = {}",
            render_expr(program, &assignment.target),
            render_expr(program, &assignment.value),
        ),
        Item::Return(item) => prefixed(program, &item.syntax, TokenKind::Return, &item.value),
        Item::Break(item) => match &item.value {
            Some(value) => prefixed(program, &item.syntax, TokenKind::Break, value),
            None => item.syntax.text().trim().to_owned(),
        },
        Item::TraitImplementation(implementation) => {
            let children = implementation
                .members
                .iter()
                .map(|member| &member.value)
                .collect::<Vec<_>>();
            splice(program, &implementation.syntax, &children)
        }
        Item::TraitDeclaration(declaration) => {
            let children = declaration
                .members
                .iter()
                .filter_map(|member| member.default.as_ref())
                .collect::<Vec<_>>();
            splice(program, &declaration.syntax, &children)
        }
        Item::TypeDeclaration(declaration) => render_type_declaration(declaration),
        Item::Modified(modified) => render_item(program, &modified.item),
        Item::VisibilitySplice(splice) => render_item(program, &splice.item),
        _ => item.syntax().text().trim().to_owned(),
    }
}

fn visibility_prefix(visibility: Visibility) -> &'static str {
    match visibility {
        Visibility::Public => "pub ",
        Visibility::Package => "pub(package) ",
        Visibility::Private => "",
    }
}

fn render_binding(program: &Program, binding: &staple_syntax::Binding) -> String {
    let mut out = String::new();
    if binding.track_caller {
        out.push_str("@track_caller\n");
    }
    out.push_str(visibility_prefix(binding.visibility));
    if let Some(keyword) = binding.keyword() {
        out.push_str(keyword);
        out.push(' ');
        if binding.mutable {
            out.push_str("mut ");
        }
        if binding.signal {
            out.push_str("signal ");
        }
    }
    out.push_str(shown_name(&binding.name));
    if let Some(annotation) = &binding.annotation {
        out.push_str(": ");
        out.push_str(&annotation.to_string());
    }
    if let Some(value) = &binding.value {
        out.push_str(" = ");
        out.push_str(&render_expr(program, value));
    }
    out
}

fn render_type_declaration(declaration: &staple_syntax::TypeDeclaration) -> String {
    let mut out = String::new();
    if declaration.sized_opaque {
        out.push_str("@sized_opaque\n");
    }
    out.push_str(visibility_prefix(declaration.visibility));
    out.push_str("type ");
    out.push_str(&declaration.name);
    let mut parameters = declaration.type_parameters.iter();
    if let Some(staple_syntax::TypeParameterPattern::Effect(binding)) = parameters.next() {
        out.push('{');
        out.push_str(&binding.name);
        out.push('}');
    } else {
        parameters = declaration.type_parameters.iter();
    }
    let parameters = parameters.collect::<Vec<_>>();
    let constraints = render_constraints(
        &declaration.sized_relaxations,
        &declaration.trait_bounds,
        &declaration.subtype_bounds,
        &declaration.equality_bounds,
    );
    if !parameters.is_empty() {
        out.push('<');
        for (index, parameter) in parameters.into_iter().enumerate() {
            if index > 0 {
                out.push_str(", ");
            }
            out.push_str(&render_type_parameter(parameter));
            if let Some(default) = declaration
                .default_bounds
                .iter()
                .find(|bound| bound.parameter.name == *parameter.names().first().unwrap_or(&""))
            {
                out.push_str(" = ");
                out.push_str(&default.default.to_string());
            }
        }
        if !constraints.is_empty() {
            out.push_str(" where ");
            out.push_str(&constraints);
        }
        out.push('>');
    }
    if let Some(dependencies) = &declaration.resource_dependencies {
        out.push_str(" with ");
        out.push_str(&dependencies.to_string());
    }
    match declaration.kind() {
        staple_syntax::TypeDeclarationKind::Alias => {
            if let Some(underlying) = declaration.underlying() {
                out.push_str(" = ");
                out.push_str(&underlying.to_string());
            }
        }
        kind @ (staple_syntax::TypeDeclarationKind::Wrapper
        | staple_syntax::TypeDeclarationKind::From) => {
            if let Some(underlying) = declaration.underlying() {
                out.push_str(if kind == staple_syntax::TypeDeclarationKind::From {
                    " from "
                } else {
                    " wrap "
                });
                out.push_str(match declaration.representation_visibility() {
                    Visibility::Public => "pub ",
                    Visibility::Package => "pub(package) ",
                    Visibility::Private => "",
                });
                out.push_str(&underlying.to_string());
            }
        }
        staple_syntax::TypeDeclarationKind::Opaque => out.push_str(" opaque"),
        staple_syntax::TypeDeclarationKind::Singleton => {}
    }
    out
}

fn render_type_parameter(parameter: &staple_syntax::TypeParameterPattern) -> String {
    match parameter {
        staple_syntax::TypeParameterPattern::Binding(binding) => binding.name.clone(),
        staple_syntax::TypeParameterPattern::Effect(binding) => format!("effect {}", binding.name),
        staple_syntax::TypeParameterPattern::Product(product) => format!(
            "({})",
            product
                .elements
                .iter()
                .map(render_type_parameter)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        staple_syntax::TypeParameterPattern::Splice(splice) => format!("${}...", splice.name),
    }
}

fn render_constraints(
    relaxations: &[staple_syntax::SizedRelaxation],
    traits: &[staple_syntax::TraitBound],
    subtypes: &[staple_syntax::SubtypeBound],
    equalities: &[staple_syntax::EqualityBound],
) -> String {
    let mut entries = relaxations
        .iter()
        .map(|relaxation| format!("?Sized {}", relaxation.parameter.name))
        .collect::<Vec<_>>();
    entries.extend(traits.iter().map(|bound| {
        let name = match &bound.trait_name.namespace {
            Some(namespace) => format!("{namespace}.{}", bound.trait_name.name),
            None => bound.trait_name.name.clone(),
        };
        format!(
            "{} {}",
            name,
            bound
                .arguments
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" ")
        )
    }));
    entries.extend(
        subtypes
            .iter()
            .map(|bound| format!("{} <: {}", bound.parameter.name, bound.supertype)),
    );
    entries.extend(
        equalities
            .iter()
            .map(|bound| format!("{} == {}", bound.left, bound.right)),
    );
    entries.join(", ")
}

fn render_pattern(pattern: &Pattern) -> String {
    match pattern {
        Pattern::Binding(binding) => {
            let mut out = String::new();
            if binding.mutable {
                out.push_str("mut ");
            }
            if binding.moved {
                out.push_str("move ");
            }
            out.push_str(shown_name(&binding.name));
            if !matches!(binding.ty, staple_syntax::Type::Inferred(_)) {
                out.push_str(": ");
                out.push_str(&binding.ty.to_string());
            }
            out
        }
        Pattern::At(at) => format!(
            "{} @ {}",
            render_pattern(&Pattern::Binding(Box::new((*at.binding).clone()))),
            render_pattern(&at.pattern)
        ),
        Pattern::Wildcard(wildcard) => {
            if matches!(wildcard.ty, staple_syntax::Type::Inferred(_)) {
                "_".to_owned()
            } else {
                format!("_: {}", wildcard.ty)
            }
        }
        Pattern::StringLiteral(literal) => literal.literal.clone(),
        Pattern::CharLiteral(literal) => literal.literal.clone(),
        Pattern::Product(product) => {
            let prefix = if product.mutable {
                "mut "
            } else if product.moved {
                "move "
            } else {
                ""
            };
            // A single slot keeps its `;` so it does not reparse as grouping.
            let trailing = if product.slotted && product.elements.len() == 1 {
                ";"
            } else {
                ""
            };
            format!(
                "{}({}{})",
                prefix,
                product
                    .elements
                    .iter()
                    .enumerate()
                    .map(|(index, element)| {
                        let rest = product.rest && index + 1 == product.elements.len();
                        format!(
                            "{}{}",
                            if rest { "..." } else { "" },
                            render_pattern(element)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(if product.slotted { "; " } else { ", " }),
                trailing
            ) + &product
                .annotation
                .as_ref()
                .map(|annotation| format!(": {annotation}"))
                .unwrap_or_default()
        }
        Pattern::Nominal(nominal) => {
            let pattern = format!(
                "{}{} {}",
                nominal
                    .namespace
                    .as_ref()
                    .map(|namespace| format!("{namespace}."))
                    .unwrap_or_default(),
                nominal.name,
                render_pattern(&nominal.argument),
            );
            let moved = if nominal.moved { "move " } else { "" };
            match &nominal.annotation {
                Some(annotation) => format!("{moved}({pattern}): {annotation}"),
                None => format!("{moved}{pattern}"),
            }
        }
        Pattern::Splice(splice) => format!("${}", splice.name),
    }
}

// --- expressions ------------------------------------------------------------

fn render_expr(program: &Program, expression: &Expression) -> String {
    if let Expression::Char(value) = expression {
        return value.literal.clone();
    }
    if let Expression::Byte(value) = expression {
        return value.literal.clone();
    }
    if let Expression::CString(value) = expression {
        return format!("c_string {}", value.literal);
    }
    if !expr_is_rewritten(program, expression) {
        return expression.syntax().text().trim().to_owned();
    }
    match expression {
        Expression::Name(name) => shown_name(&name.name).to_owned(),
        Expression::StringTemplate(template) => render_string_template(program, template),
        Expression::Block(block) => render_block(program, block),
        Expression::Match(match_) => {
            let mut out = format!("match {} {{\n", render_expr(program, &match_.subject));
            for arm in &match_.arms {
                let body = indent_lines(&render_expr(program, &arm.body), 1);
                out.push_str(&format!(
                    "    {} => {},\n",
                    render_pattern(&arm.pattern),
                    body.trim_start(),
                ));
            }
            out.push('}');
            out
        }
        Expression::Function(function) => format!(
            "{}{} =>{} {}",
            function
                .generics
                .as_ref()
                .map_or_else(String::new, |g| format!("{g} ")),
            render_pattern(&function.pattern),
            function
                .effect_lower_bound
                .as_ref()
                .map_or_else(String::new, ToString::to_string),
            render_expr(program, &function.body),
        ),
        Expression::Loop(loop_) => format!("loop {}", render_block(program, &loop_.body)),
        Expression::Coro(coro) => format!("coro {}", render_block(program, &coro.body)),
        Expression::Await(await_) => format!("await {}", render_expr(program, &await_.operand)),
        Expression::Resource(resource) => format!("resource {}", resource.resource),
        Expression::With(with) => format!(
            "with {}{} = {} {}",
            if with.mutable { "mut " } else { "" },
            with.resource,
            render_expr(program, &with.value),
            render_block(program, &with.body),
        ),
        Expression::Product(product) => {
            let parts = product
                .elements
                .iter()
                .map(|element| {
                    let mut prefix = String::new();
                    if element.spread {
                        prefix.push_str(if element.named_spread { "...=" } else { "..." });
                    }
                    if let Some(name) = &element.name {
                        if element.designated {
                            prefix.push('.');
                        }
                        prefix.push_str(name);
                        prefix.push_str(": ");
                    }
                    format!("{prefix}{}", render_expr(program, &element.value))
                })
                .collect::<Vec<_>>();
            format!("({})", parts.join(", "))
        }
        Expression::RepeatedProduct(repeated) => {
            format!(
                "({} ^ {})",
                render_expr(program, &repeated.value),
                repeated.count,
            )
        }
        Expression::Call(call) => {
            let mut root = expression;
            let mut arguments = Vec::new();
            while let Expression::Call(call) = root {
                arguments.push(call.argument.as_ref());
                root = &call.callee;
            }
            if root.syntax().pipe_stage {
                arguments.reverse();
                let mut text = format!(
                    "({}) |> {}",
                    render_expr(program, arguments[0]),
                    render_expr(program, root)
                );
                for argument in &arguments[1..] {
                    text.push_str(&format!(" ({})", render_expr(program, argument)));
                }
                text
            } else if has_excess_argument(program, call) {
                format!(
                    "{} {}",
                    render_operand(program, &call.callee),
                    render_expr(program, &call.argument)
                )
            } else {
                splice(program, &call.syntax, &[&call.callee, &call.argument])
            }
        }
        Expression::Unary(unary) => {
            let operand = render_expr(program, &unary.operand);
            // A spliced operand can be looser than the operator, which the
            // source doesn't show.
            let looser = matches!(
                unary.operand.as_ref(),
                Expression::Call(_) | Expression::Await(_)
            ) || is_operator_expression(&unary.operand);
            if looser {
                format!("{}({operand})", unary.operator.text())
            } else {
                format!("{}{operand}", unary.operator.text())
            }
        }
        Expression::Try(try_) => format!("{} ?", render_operand(program, &try_.operand)),
        Expression::Conversion(conversion) => format!(
            "{} as {}",
            render_operand(program, &conversion.value),
            conversion.ty
        ),
        Expression::Binary(binary) => format!(
            "{} {} {}",
            render_operand(program, &binary.left),
            binary.operator.text(),
            render_operand(program, &binary.right),
        ),
        Expression::Pipe(pipe) => format!(
            "({}) |> {}",
            render_expr(program, &pipe.receiver),
            render_expr(program, &pipe.stage),
        ),
        Expression::Access(access) => {
            if let Accessor::Method(name) = &access.accessor {
                return name.clone();
            }
            format!(
                "{}{}",
                render_operand(program, &access.value),
                accessor_suffix(&access.accessor),
            )
        }
        Expression::Index(index) => {
            format!(
                "{}[{}]",
                render_operand(program, &index.value),
                render_expr(program, &index.index)
            )
        }
        Expression::Logical(logical) => format!(
            "{} {} {}",
            render_operand(program, &logical.left),
            match logical.operator {
                LogicalOperator::And => "&&",
                LogicalOperator::Or => "||",
            },
            render_operand(program, &logical.right),
        ),
        Expression::TypeApplication(application) => format!(
            "{}.<{}>",
            render_expr(program, &application.value),
            application
                .arguments
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", "),
        ),
        Expression::TypeAscription(ascription) => {
            format!(
                "{} :: {}",
                ascription.ty,
                render_expr(program, &ascription.value)
            )
        }
        _ => expression.syntax().text().trim().to_owned(),
    }
}

/// The name to print for `name`, which hygiene may have renamed.
///
/// A renamed capitalized name prints as it was written. Hygiene renames
/// `True` in a pattern as if it were a variable, and name resolution then
/// finds the type it means by the original name.
fn shown_name(name: &str) -> &str {
    match name.split_once("__macro_") {
        Some((original, _)) if original.starts_with(char::is_uppercase) => original,
        _ => name,
    }
}

/// Renders a string's interpolations. One whose code holds a string, which an
/// interpolation can't, leaves the whole string as written.
fn render_string_template(
    program: &Program,
    template: &staple_syntax::StringTemplateExpression,
) -> String {
    let mut out = String::from("\"");
    for part in &template.parts {
        match part {
            StringTemplatePart::Literal(text) => out.push_str(text),
            StringTemplatePart::Interpolation(interpolation) => {
                let text = render_expr(program, &interpolation.expression);
                if text.contains(['"', '\n']) {
                    return template.syntax.text().trim().to_owned();
                }
                let format = match interpolation.format {
                    StringInterpolationFormat::Display => "",
                    StringInterpolationFormat::Debug => ":?",
                };
                out.push_str(&format!("${{{text}{format}}}"));
            }
        }
    }
    out.push('"');
    out
}

/// Renders an operand, in parentheses if it is an expansion whose operators
/// would otherwise mix with those around it.
fn render_operand(program: &Program, operand: &Expression) -> String {
    let text = render_expr(program, operand);
    if program.expanded_call(operand.syntax().id).is_some() && is_operator_expression(operand) {
        format!("({text})")
    } else {
        text
    }
}

/// Whether `expression` is an operator or a function, which the code around it
/// could take apart.
fn is_operator_expression(expression: &Expression) -> bool {
    matches!(
        expression,
        Expression::Binary(_)
            | Expression::Logical(_)
            | Expression::Conversion(_)
            | Expression::Pipe(_)
            | Expression::Function(_)
            | Expression::TypeAscription(_)
    )
}

fn render_block(program: &Program, block: &BlockExpression) -> String {
    if !block_has_generated(program, block) {
        return block.syntax.text().trim().to_owned();
    }
    let mut inner = String::new();
    render_items(program, &block.items, 1, &mut inner);
    format!("{{\n{}\n}}", inner.trim_end())
}

fn accessor_suffix(accessor: &Accessor) -> String {
    match accessor {
        Accessor::Name(name) => format!(".{name}"),
        Accessor::Index(index) => format!(".{index}"),
        Accessor::Representation => ".*".to_owned(),
        Accessor::Method(method) => format!(" |> {method}"),
    }
}

/// Renders `<fixed prefix> <rendered value>`, where the prefix is `base`'s
/// tokens up to and including the last `separator` (the `=` of a binding, the
/// `return`/`break` keyword). Falls back to a plain splice if no separator is
/// present.
fn prefixed(program: &Program, base: &Syntax, separator: TokenKind, value: &Expression) -> String {
    let tokens = base.tokens();
    let split = match separator {
        // The binding `=`: the first one at bracket depth zero, so a default in
        // a type-parameter list (`<T = U>`) or a nested `let` in the body is
        // not mistaken for it.
        TokenKind::Equals => {
            let mut depth = 0i32;
            tokens.iter().position(|token| match token.kind {
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => {
                    depth += 1;
                    false
                }
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                    depth -= 1;
                    false
                }
                TokenKind::Operator if token.text == "<" => {
                    depth += 1;
                    false
                }
                TokenKind::Operator if token.text == ">" => {
                    depth -= 1;
                    false
                }
                TokenKind::Equals => depth == 0,
                _ => false,
            })
        }
        _ => tokens.iter().position(|token| token.kind == separator),
    };
    match split {
        Some(index) => {
            let prefix: String = tokens[..=index]
                .iter()
                .map(|token| token.text.as_str())
                .collect();
            format!("{} {}", prefix.trim(), render_expr(program, value))
        }
        None => splice(program, base, &[value]),
    }
}

// --- token-stream splice --------------------------------------------------

/// Emits `base`'s tokens, replacing the span of each changed child with its
/// rendered text. `children` must be in source order.
fn splice(program: &Program, base: &Syntax, children: &[&Expression]) -> String {
    let stream = base.token_stream();
    let range = base.token_range();
    if stream.is_empty() || range.start >= range.end {
        return children
            .iter()
            .map(|child| render_expr(program, child))
            .collect::<Vec<_>>()
            .join(" ");
    }

    // (absolute start, absolute end, child, anchored) — anchored children sit at
    // a known span; foreign children fill the gap up to the next anchor.
    let anchors = children
        .iter()
        .map(|&child| {
            // An expansion stands where the call it replaced was written.
            let syntax = program
                .expanded_call(child.syntax().id)
                .unwrap_or_else(|| child.syntax());
            if base.shares_token_stream(syntax) {
                let child_range = syntax.token_range();
                (child_range.start, child_range.end, child, true)
            } else {
                (usize::MAX, usize::MAX, child, false)
            }
        })
        .collect::<Vec<_>>();

    let mut out = String::new();
    let mut cursor = range.start;
    for (index, &(start, end, child, anchored)) in anchors.iter().enumerate() {
        if anchored {
            out.push_str(&token_text(stream, cursor, start.max(cursor)));
            if expr_has_generated(program, child) {
                append_child(&mut out, &render_expr(program, child));
            } else {
                append_child(&mut out, &token_text(stream, start, end));
            }
            cursor = end.max(cursor);
        } else {
            let next_anchor = anchors[index + 1..]
                .iter()
                .find(|(_, _, _, anchored)| *anchored)
                .map(|&(start, ..)| start)
                .unwrap_or(range.end);
            let mut trivia = cursor;
            while trivia < next_anchor && stream[trivia].kind.is_trivia() {
                out.push_str(&stream[trivia].text);
                trivia += 1;
            }
            append_child(&mut out, &render_expr(program, child));
            cursor = next_anchor.max(cursor);
        }
    }
    out.push_str(&token_text(stream, cursor, range.end));
    out.trim().to_owned()
}

fn append_child(out: &mut String, child: &str) {
    if let Some(last) = out.chars().next_back()
        && !last.is_whitespace()
        && !matches!(last, '(' | '[' | '{' | '.')
    {
        out.push(' ');
    }
    out.push_str(child);
}

fn token_text(stream: &[SyntaxToken], start: usize, end: usize) -> String {
    let end = end.min(stream.len());
    if start >= end {
        return String::new();
    }
    stream[start..end]
        .iter()
        .map(|token| token.text.as_str())
        .collect()
}

// --- "contains a macro-generated node" queries ----------------------------

fn item_has_generated(program: &Program, item: &Item) -> bool {
    if item.syntax().is_generated() {
        return true;
    }
    match item {
        Item::Binding(binding) => binding
            .value
            .as_ref()
            .is_some_and(|value| expr_has_generated(program, value)),
        Item::PatternBinding(binding) => expr_has_generated(program, &binding.value),
        Item::Assignment(assignment) => {
            expr_has_generated(program, &assignment.target)
                || expr_has_generated(program, &assignment.value)
        }
        Item::Return(item) => expr_has_generated(program, &item.value),
        Item::Break(item) => item
            .value
            .as_ref()
            .is_some_and(|value| expr_has_generated(program, value)),
        Item::Expression(expression) => expr_has_generated(program, expression),
        Item::TraitImplementation(implementation) => implementation
            .members
            .iter()
            .any(|member| expr_has_generated(program, &member.value)),
        Item::TraitDeclaration(declaration) => declaration.members.iter().any(|member| {
            member
                .default
                .as_ref()
                .is_some_and(|value| expr_has_generated(program, value))
        }),
        Item::Submodule(submodule) => submodule
            .module
            .items
            .iter()
            .any(|item| item_has_generated(program, item)),
        Item::Modified(modified) => item_has_generated(program, &modified.item),
        Item::VisibilitySplice(splice) => item_has_generated(program, &splice.item),
        _ => false,
    }
}

fn block_has_generated(program: &Program, block: &BlockExpression) -> bool {
    block.syntax.is_generated()
        || block
            .items
            .iter()
            .any(|item| item_has_generated(program, item))
}

/// Whether the code around `expression` has tokens that no longer show it,
/// because it is what a macro call expanded to or contains something that is.
fn expr_has_generated(program: &Program, expression: &Expression) -> bool {
    program.expanded_call(expression.syntax().id).is_some()
        || expr_is_rewritten(program, expression)
}

/// Whether `expression`'s own tokens are stale, because it is generated or
/// something inside it was expanded.
fn expr_is_rewritten(program: &Program, expression: &Expression) -> bool {
    if expression.syntax().is_generated() {
        return true;
    }
    match expression {
        Expression::Name(name) => {
            let shown = shown_name(&name.name);
            shown.contains("__macro_") && name.syntax.text().trim() != shown
        }
        Expression::StringTemplate(template) => template.parts.iter().any(|part| match part {
            StringTemplatePart::Literal(_) => false,
            StringTemplatePart::Interpolation(interpolation) => {
                expr_has_generated(program, &interpolation.expression)
            }
        }),
        Expression::Function(function) => expr_has_generated(program, &function.body),
        Expression::TypeApplication(application) => expr_has_generated(program, &application.value),
        Expression::TypeAscription(ascription) => expr_has_generated(program, &ascription.value),
        Expression::Match(match_) => {
            expr_has_generated(program, &match_.subject)
                || match_.arms.iter().any(|arm| {
                    expr_has_generated(program, &arm.body) || pattern_is_generated(&arm.pattern)
                })
        }
        Expression::Loop(loop_) => block_has_generated(program, &loop_.body),
        Expression::Coro(coro) => block_has_generated(program, &coro.body),
        Expression::Await(await_) => expr_has_generated(program, &await_.operand),
        Expression::With(with) => {
            expr_has_generated(program, &with.value) || block_has_generated(program, &with.body)
        }
        Expression::Block(block) => block_has_generated(program, block),
        Expression::Product(product) => product
            .elements
            .iter()
            .any(|element| expr_has_generated(program, &element.value)),
        Expression::RepeatedProduct(repeated) => expr_has_generated(program, &repeated.value),
        Expression::Call(call) => {
            has_excess_argument(program, call)
                || expr_has_generated(program, &call.callee)
                || expr_has_generated(program, &call.argument)
        }
        Expression::Access(access) => expr_has_generated(program, &access.value),
        Expression::Index(index) => {
            expr_has_generated(program, &index.value) || expr_has_generated(program, &index.index)
        }
        Expression::Binary(binary) => {
            expr_has_generated(program, &binary.left) || expr_has_generated(program, &binary.right)
        }
        Expression::Pipe(pipe) => {
            expr_has_generated(program, &pipe.receiver) || expr_has_generated(program, &pipe.stage)
        }
        Expression::Unary(unary) => expr_has_generated(program, &unary.operand),
        Expression::Try(try_) => expr_has_generated(program, &try_.operand),
        Expression::Conversion(conversion) => expr_has_generated(program, &conversion.value),
        Expression::Logical(logical) => {
            expr_has_generated(program, &logical.left)
                || expr_has_generated(program, &logical.right)
        }
        _ => false,
    }
}

/// Whether `call` applies what a macro call expanded to, to an argument left
/// after the macro's own. Its syntax is the expansion's, without the argument.
fn has_excess_argument(program: &Program, call: &staple_syntax::CallExpression) -> bool {
    let argument = program
        .expanded_call(call.argument.syntax().id)
        .unwrap_or_else(|| call.argument.syntax());
    let range = call.syntax.token_range();
    !call.syntax.is_generated()
        && !range.is_empty()
        && (!call.syntax.shares_token_stream(argument) || argument.token_range().start >= range.end)
}

fn pattern_is_generated(pattern: &Pattern) -> bool {
    pattern.syntax().is_generated()
}

#[cfg(test)]
mod slotted_pattern_tests {
    use super::*;

    #[test]
    fn renders_function_patterns_from_their_product_kind() {
        for (source, expected) in [
            ("def f = (a; b) => a\n", "(a; b)"),
            ("def f = (a, b) => a\n", "(a, b)"),
            ("def f = (a; b, c) => a\n", "(a; (b, c))"),
            ("def f = (a;) => a\n", "(a;)"),
        ] {
            let module = staple_syntax::parse(source).expect("function parses");
            let Item::Binding(binding) = &module.items[0] else {
                panic!("binding")
            };
            let Some(Expression::Function(function)) = &binding.value else {
                panic!("function")
            };
            assert_eq!(render_pattern(&function.pattern), expected);
        }
    }
}
