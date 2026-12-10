//! Template macros: overloads whose body only fills in a quotation or returns
//! a parameter, so they can be instantiated without evaluating anything else.
use super::*;
use crate::macro_runtime::args::ArgTree;
use compiled_call::ExpandedSyntax;

/// The parts of a template overload's curried body.
pub(super) struct TemplateParts<'a> {
    /// One pattern per curried parameter, in application order.
    pub(super) parameters: Vec<&'a Pattern>,
    /// The quotation, a type ascription of one, or the parameter name.
    pub(super) body: &'a Expression,
}

/// Splits a macro value into its curried parameters and final body when the
/// overload is a template: the body, after the parameter list, is exactly a
/// `quote`/`parse_quote` whose splices name only parameters (optionally behind
/// a type ascription), or a parameter name on its own.
pub(super) fn template_parts(value: &Expression) -> Option<TemplateParts<'_>> {
    let mut parameters = Vec::new();
    let mut body = value;
    while let Expression::Function(function) = body {
        if function.generics.is_some() || function.effect_lower_bound.is_some() {
            return None;
        }
        parameters.push(&function.pattern);
        body = &function.body;
    }
    let mut names = HashSet::new();
    for pattern in &parameters {
        if !collect_parameter_names(pattern, &mut names) {
            return None;
        }
    }
    let mut tail = body;
    while let Expression::TypeAscription(ascription) = tail {
        tail = &ascription.value;
    }
    match tail {
        Expression::Quote(quote) => {
            let only_parameters = super::lower_quote::splice_names(quote.contents.tokens())
                .all(|name| names.contains(name));
            only_parameters.then_some(TemplateParts { parameters, body })
        }
        Expression::Name(name) => names
            .contains(&name.name)
            .then_some(TemplateParts { parameters, body }),
        _ => None,
    }
}

/// Collects the names a parameter pattern binds, rejecting patterns that do
/// more than name syntax values (literals, constructors, `mut` parameters).
fn collect_parameter_names(pattern: &Pattern, names: &mut HashSet<String>) -> bool {
    match pattern {
        Pattern::Binding(binding) => {
            let plain = !binding.mutable
                && binding
                    .name
                    .chars()
                    .next()
                    .is_some_and(|first| !first.is_uppercase());
            if plain {
                names.insert(binding.name.clone());
            }
            plain
        }
        Pattern::Wildcard(_) => true,
        Pattern::Product(product) => {
            !product.mutable
                && product
                    .elements
                    .iter()
                    .all(|element| collect_parameter_names(element, names))
        }
        _ => false,
    }
}

impl MacroExpander {
    /// Instantiates a template overload for `arguments`, one matched tree per
    /// curried parameter, by filling its quotation with their syntax. The
    /// result is read by the macro's declared category, as a compiled call's
    /// is. `None` means the overload is not applicable to this call shape and
    /// the general path must run.
    ///
    /// A modifier passes the `item` it modifies. A template that returns that
    /// item gives it back as it is, with what earlier modifiers recorded on it.
    pub(super) fn instantiate_template(
        &mut self,
        definition: &MacroDefinition,
        parameters: &[MetaType],
        arguments: Vec<ArgTree>,
        item: Option<&Item>,
    ) -> Option<Option<SyntaxValue>> {
        let MacroKind::User(value) = &definition.kind else {
            return None;
        };
        let parts = template_parts(value)?;
        if parts.parameters.len() != arguments.len() || parameters.len() != arguments.len() {
            return None;
        }
        if let Some(item) = item
            && let Some(Pattern::Binding(last)) = parts.parameters.last()
            && let Expression::Name(name) = parts.body
            && name.name == last.name
        {
            return Some(Some(SyntaxValue::Item(Box::new(item.clone()))));
        }
        let mut bound = HashMap::new();
        for ((pattern, expected), argument) in
            parts.parameters.iter().zip(parameters).zip(&arguments)
        {
            if !bind_tree(pattern, expected, argument, &mut bound) {
                self.diagnostics.push(Diagnostic::new(
                    definition.declaration.syntax.span.clone(),
                    "compile-time function argument does not match its parameter",
                ));
                return Some(None);
            }
        }
        let first_mark = self.next_mark;
        let Some(syntax) = self.fill_template_body(definition, parts.body, &bound) else {
            return Some(None);
        };
        let mut value = match compiled_call::compiled_result(
            &definition.result,
            syntax,
            &mut self.next_syntax_id,
        ) {
            Ok(ExpandedSyntax(value)) => value,
            Err(message) => {
                self.diagnostics
                    .push(Diagnostic::new(parts.body.syntax().span.clone(), message));
                return Some(None);
            }
        };
        // The names the quotation binds take its mark, and each node resolves
        // where its tokens were written, as a compiled call's result does.
        let marks = Marks::Quoted(compiled_call::quotation_marks(
            &value,
            first_mark..self.next_mark,
        ));
        let mark = self.next_mark;
        alpha_rename_value(&mut value, &marks);
        self.freshen_by_tokens(&mut value, definition.key.module, mark);
        Some(Some(value))
    }

    /// The tokens of a template's body: its quotation filled with the bound
    /// parameters, or the one parameter it returns.
    fn fill_template_body(
        &mut self,
        definition: &MacroDefinition,
        body: &Expression,
        bound: &HashMap<String, Vec<Syntax>>,
    ) -> Option<Syntax> {
        let module = definition.key.module;
        let mut context = None;
        let mut tail = body;
        while let Expression::TypeAscription(ascription) = tail {
            if let Expression::Quote(quote) = ascription.value.as_ref()
                && quote.kind == staple_syntax::QuoteKind::ParseQuote
            {
                context = Some(ascription.ty.clone());
            }
            tail = &ascription.value;
        }
        let quote = match tail {
            Expression::Quote(quote) => quote,
            Expression::Name(name) => {
                let Some(fragments) = bound.get(&name.name) else {
                    self.diagnostics.push(Diagnostic::new(
                        name.syntax.span.clone(),
                        format!("`{}` does not contain syntax", name.name),
                    ));
                    return None;
                };
                return Some(joined_syntax(fragments, &name.syntax));
            }
            _ => unreachable!("a template's body is a quotation or a parameter"),
        };
        let expected = match quote.kind {
            staple_syntax::QuoteKind::Quote => MetaType::Syntax,
            staple_syntax::QuoteKind::ParseQuote => match context {
                Some(ty) => {
                    let expected = meta_type(&ty)?;
                    if !quote_result_type(&expected) {
                        self.diagnostics.push(Diagnostic::new(
                            ty.syntax().span.clone(),
                            format!(
                                "{} is not a supported `parse_quote` context",
                                format_meta_type(&expected)
                            ),
                        ));
                        return None;
                    }
                    expected
                }
                None if quote_result_type(&definition.result) => definition.result.clone(),
                None => {
                    self.diagnostics.push(Diagnostic::new(
                        quote.syntax.span.clone(),
                        NO_PARSE_QUOTE_CONTEXT,
                    ));
                    return None;
                }
            },
        };
        self.resolve_quote_macro(module, quote)?;
        let mark = self.next_mark;
        self.next_mark += 1;
        let id = self.fresh_id();
        let diagnostics = &mut self.diagnostics;
        let filled = fill_quote(&quote.contents, module.0, mark, id, |name, output| {
            let Some(fragments) = bound.get(name) else {
                diagnostics.push(Diagnostic::new(
                    quote.contents.span.clone(),
                    format!("unknown syntax splice `${name}`"),
                ));
                return Err(());
            };
            for fragment in fragments {
                append_syntax_tokens(output, fragment, root_hygiene(fragment));
            }
            Ok(())
        })
        .ok()?;
        // `parse_quote` reads its tokens as the category its context names.
        if expected != MetaType::Syntax
            && expected != definition.result
            && compiled_call::compiled_result(&expected, filled.clone(), &mut self.next_syntax_id)
                .is_err()
        {
            self.diagnostics.push(Diagnostic::new(
                quote.contents.span.clone(),
                format!(
                    "quotation cannot be interpreted as {}",
                    format_meta_type(&expected)
                ),
            ));
            return None;
        }
        Some(filled)
    }
}

/// Binds the names `pattern` introduces to the fragments `argument` splices.
/// A sequence splices its elements side by side, and a delimited group its
/// whole source.
fn bind_tree(
    pattern: &Pattern,
    expected: &MetaType,
    argument: &ArgTree,
    bound: &mut HashMap<String, Vec<Syntax>>,
) -> bool {
    match pattern {
        Pattern::Binding(binding) => match splice_fragments(argument) {
            Some(fragments) => {
                bound.insert(binding.name.clone(), fragments);
                true
            }
            // A value that splices nothing, such as an absent option, can
            // still be bound; splicing it is reported.
            None => true,
        },
        Pattern::Wildcard(_) => true,
        Pattern::Product(product) => {
            let fields = match argument {
                ArgTree::List(fields) => fields,
                ArgTree::Group(_, contents) => match contents.as_ref() {
                    ArgTree::List(fields) => fields,
                    _ => return false,
                },
                _ => return false,
            };
            let types = match expected {
                MetaType::Product(types) | MetaType::SlottedProduct(types) => types.clone(),
                MetaType::Delimited(_, _) => vec![MetaType::Syntax; fields.len()],
                _ => return false,
            };
            product.elements.len() == fields.len()
                && types.len() == fields.len()
                && product
                    .elements
                    .iter()
                    .zip(&types)
                    .zip(fields)
                    .all(|((element, expected), field)| bind_tree(element, expected, field, bound))
        }
        _ => false,
    }
}

/// The fragments splicing `argument` appends, in order.
fn splice_fragments(argument: &ArgTree) -> Option<Vec<Syntax>> {
    match argument {
        ArgTree::Node(syntax) | ArgTree::Group(syntax, _) => Some(vec![syntax.clone()]),
        ArgTree::List(elements) => {
            let mut fragments = Vec::new();
            for element in elements {
                fragments.extend(splice_fragments(element)?);
            }
            Some(fragments)
        }
        ArgTree::Absent => None,
    }
}

/// The syntax of a parameter a template returns as it is: its one fragment,
/// or its fragments side by side.
fn joined_syntax(fragments: &[Syntax], like: &Syntax) -> Syntax {
    if let [fragment] = fragments {
        return fragment.clone();
    }
    let mut tokens = Vec::new();
    for fragment in fragments {
        append_syntax_tokens(&mut tokens, fragment, root_hygiene(fragment));
    }
    let length = syntax_ops::number_stream(&mut tokens);
    let source: Arc<str> = Arc::from(
        tokens
            .iter()
            .map(|token| token.text.as_str())
            .collect::<String>(),
    );
    let mut syntax = fragments.first().unwrap_or(like).clone();
    syntax.tokens = Arc::from(tokens);
    syntax.token_range = 0..syntax.tokens.len();
    syntax.span = Span::User {
        source: Some(source),
        range: 0..length,
        location: None,
    };
    syntax
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether the single macro declared by `source` is a template overload.
    fn is_template(source: &str) -> bool {
        let module = staple_syntax::parse(source).expect("source should parse");
        let declaration = module
            .items
            .iter()
            .find_map(|item| match item {
                Item::MacroDeclaration(declaration) => Some(declaration),
                _ => None,
            })
            .expect("source declares a macro");
        let mut next_syntax_id = usize::MAX / 2;
        let declaration = with_curried_macro_value(declaration, &mut next_syntax_id);
        declaration
            .value
            .as_ref()
            .and_then(template_parts)
            .is_some()
    }

    #[test]
    fn a_quotation_over_parameters_is_a_template() {
        assert!(is_template(
            "macro twice = value: Expr => parse_quote { ($value, $value) }\n"
        ));
        assert!(is_template(
            "macro both = (left: Expr; right: Expr) => parse_quote { ($left, $right) }\n"
        ));
    }

    #[test]
    fn a_type_ascription_on_the_body_is_allowed() {
        assert!(is_template(
            "macro wrapped = value: Expr => Expr :: parse_quote { ($value) }\n"
        ));
    }

    #[test]
    fn a_parameter_on_its_own_is_a_template() {
        assert!(is_template(
            "macro @identity: Item -> Item = item => item\n"
        ));
    }

    #[test]
    fn a_let_before_the_quotation_is_not_a_template() {
        assert!(!is_template(
            "macro lets = value: Expr => {\n    let copy = value\n    parse_quote { $copy }\n}\n"
        ));
    }

    #[test]
    fn a_splice_of_a_non_parameter_is_not_a_template() {
        assert!(!is_template(
            "macro stray = value: Expr => parse_quote { ($value, $other) }\n"
        ));
    }

    #[test]
    fn a_spaced_splice_of_a_non_parameter_is_not_a_template() {
        assert!(!is_template(
            "macro stray = value: Expr => parse_quote { ($value, $ other) }\n"
        ));
        assert!(is_template(
            "macro spaced = value: Expr => parse_quote { ($ value) }\n"
        ));
    }

    #[test]
    fn a_call_in_the_body_is_not_a_template() {
        assert!(!is_template("macro called = value: Expr => helper value\n"));
        assert!(!is_template("macro unrelated = value: Expr => other\n"));
    }

    #[test]
    fn the_flow_templates_are_detected_and_the_others_are_not() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../stdlib/std/flow.sta");
        let module = staple_syntax::parse(&std::fs::read_to_string(path).unwrap()).unwrap();
        let mut next_syntax_id = usize::MAX / 2;
        let mut classified = Vec::new();
        for item in &module.items {
            if let Item::MacroDeclaration(declaration) = traits::plain_item(item) {
                let declaration = with_curried_macro_value(declaration, &mut next_syntax_id);
                let template = declaration
                    .value
                    .as_ref()
                    .and_then(template_parts)
                    .is_some();
                classified.push((declaration.name.clone(), template));
            }
        }
        for name in ["while", "discard", "for"] {
            assert!(
                classified.contains(&(name.to_owned(), true)),
                "{name}: {classified:?}"
            );
        }
        // `if` fills a template for every complete form and reports the
        // incomplete ones with `compile_error`; `when` runs a helper.
        let count = |name: &str, template: bool| {
            classified
                .iter()
                .filter(|entry| **entry == (name.to_owned(), template))
                .count()
        };
        assert_eq!(
            (count("if", true), count("if", false)),
            (3, 5),
            "{classified:?}"
        );
        assert_eq!(
            (count("when", true), count("when", false)),
            (0, 1),
            "{classified:?}"
        );
    }
}
