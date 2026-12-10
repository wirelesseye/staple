use staple_syntax::{
    Accessor, BinaryOperator, BindingKind, Expression, Item, Pattern, StringInterpolationFormat,
    StringTemplatePart, TokenKind, Type, TypeBodyKind, TypeDeclarationKind, UseKind, Visibility,
    VisibilityKind, parse, parse_expression_prefix, parse_item_prefix, parse_modifier_prefix,
    parse_pattern_prefix, parse_type_body_prefix, parse_type_prefix,
};

#[test]
fn parses_string_templates_and_preserves_source() {
    let source = "let name = \"world\"\nlet message = \"hello $name: ${1 + 2}; ${name:?}; \\$5; ${\"nested\"}\"\n";
    let module = parse(source).expect("string templates should parse");
    assert_eq!(module.syntax.text(), source);
    let Item::Binding(binding) = &module.items[1] else {
        panic!("expected template binding")
    };
    let Some(Expression::StringTemplate(template)) = &binding.value else {
        panic!("expected string template")
    };
    assert_eq!(template.parts.len(), 8);
    assert!(matches!(
        &template.parts[1],
        StringTemplatePart::Interpolation(value)
            if value.format == StringInterpolationFormat::Display
                && matches!(value.expression.as_ref(), Expression::Name(name) if name.name == "name")
    ));
    assert!(matches!(
        &template.parts[5],
        StringTemplatePart::Interpolation(value)
            if value.format == StringInterpolationFormat::Debug
    ));
    // Literal parts keep their escapes as written.
    assert!(
        matches!(&template.parts[6], StringTemplatePart::Literal(value) if value == "; \\$5; ")
    );
    assert_eq!(
        staple_syntax::string_literal::decode_template_text("; \\$5; ").unwrap(),
        "; $5; "
    );
    assert!(matches!(
        &template.parts[7],
        StringTemplatePart::Interpolation(value)
            if matches!(value.expression.as_ref(), Expression::String(_))
    ));

    assert!(parse("let invalid = \"$\"\n").is_err());
    assert!(parse("let invalid = \"${}\"\n").is_err());
    assert!(parse("let invalid = \"${1\"\n").is_err());
}

#[test]
fn parses_typed_resource_sets_accesses_and_providers_losslessly() {
    let source = concat!(
        "type Clock wrap (now: () -> I32)\n",
        "def read: () ->{Clock} I32 = () => (resource Clock).now ()\n",
        "def nested: () ->{Clock} () ->{} I32 = () => () => 1\n",
        "with Clock = system_clock { read () }\n",
        "with mut Clock = system_clock { read () }\n",
        "macro request = () => quote { resource Clock }\n",
        "macro provide = value => quote { with Clock = $value { resource Clock } }\n",
    );
    let module = parse(source).expect("resource syntax should parse");
    assert_eq!(module.syntax.text(), source);
    let item = &module.items[1];
    let Item::Binding(binding) = item else {
        panic!("expected binding")
    };
    let Some(Type::Function(function)) = &binding.annotation else {
        panic!("expected function annotation")
    };
    assert_eq!(function.effects.resources.len(), 1);
    assert!(matches!(module.items[3], Item::Expression(_)));
    assert!(matches!(
        &module.items[4],
        Item::Expression(Expression::With(with)) if with.mutable
    ));
    assert!(matches!(module.items[5], Item::MacroDeclaration(_)));
    assert!(matches!(module.items[6], Item::MacroDeclaration(_)));

    assert!(parse("resource () ->\n").is_err());
    assert!(parse("with Clock = {}\n").is_err());
    assert!(parse("def bad: () ->{Clock I32 = () => 0\n").is_err());
}

#[test]
fn parses_signal_bindings_losslessly() {
    let source = "let signal count: I32 = 0\n";
    let module = parse(source).expect("signal binding should parse");
    assert_eq!(module.syntax.text(), source);
    assert!(matches!(&module.items[0], Item::Binding(binding)
        if binding.signal && !binding.mutable && binding.name == "count"));

    assert!(parse("let signal missing\n").is_err());
    assert!(parse("let mut signal duplicate = 0\n").is_err());
    assert!(parse("def signal invalid = 0\n").is_err());
}

#[test]
fn parses_effect_parameters_and_open_effect_rows() {
    let source = "def twice: <T, effect E> (T, () ->{E} ()) ->{E, IO} T = (value, f) => value\n";
    let module = parse(source).expect("effect parameters should parse");
    assert_eq!(module.syntax.text(), source);
    let Item::Binding(binding) = &module.items[0] else {
        panic!("expected binding")
    };
    assert!(
        matches!(binding.all_type_parameters().as_slice(), [staple_syntax::TypeParameterPattern::Binding(_), staple_syntax::TypeParameterPattern::Effect(value)] if value.name == "E")
    );
}

#[test]
fn parses_effect_parameters_on_type_declarations_and_applications() {
    let source = concat!(
        "type Callback{E} = () ->{E} ()\n",
        "type Handler{E}<T> = T ->{E} ()\n",
        "let pure: Callback = () => ()\n",
        "let io: Callback{IO} = () => ()\n",
        "let handler: Handler{state, IO}<I32> = value => ()\n",
    );
    let module = parse(source).expect("effect-parameterized types should parse");
    assert_eq!(module.syntax.text(), source);
    let Item::TypeDeclaration(callback) = &module.items[0] else {
        panic!("expected type declaration")
    };
    assert!(
        matches!(callback.type_parameters.as_slice(), [staple_syntax::TypeParameterPattern::Effect(binding)] if binding.name == "E")
    );
    let Item::Binding(io) = &module.items[3] else {
        panic!("expected binding")
    };
    assert!(matches!(
        io.annotation,
        Some(staple_syntax::Type::EffectApplication(_))
    ));

    assert!(parse("type Empty{} wrap I32\n").is_err());
    assert!(parse("type Many{E, F} wrap I32\n").is_err());
    assert!(parse("type Singleton{E}\n").is_err());
}

#[test]
fn parses_coroutine_and_await_expressions_losslessly() {
    let source = concat!(
        "let task = coro { work () }\n",
        "let value = await run ()\n",
        "let chained = await outer (await inner ())\n",
        "let grouped = await (compute a b)\n",
        "let sum = await first () + await second ()\n",
        "let block = coro {\n",
        "    let x = 1\n",
        "    x + 1\n",
        "}\n",
    );
    let module = parse(source).expect("coroutine syntax should parse");
    assert_eq!(module.syntax.text(), source);

    let Item::Binding(task) = &module.items[0] else {
        panic!("expected binding")
    };
    assert!(matches!(task.value, Some(Expression::Coro(_))));

    let Item::Binding(value) = &module.items[1] else {
        panic!("expected binding")
    };
    let Some(Expression::Await(await_)) = &value.value else {
        panic!("expected await expression")
    };
    assert!(matches!(await_.operand.as_ref(), Expression::Call(_)));

    // `await outer (await inner ())`: the outer await consumes the whole call,
    // whose argument is itself an await.
    let Item::Binding(chained) = &module.items[2] else {
        panic!("expected binding")
    };
    let Some(Expression::Await(outer)) = &chained.value else {
        panic!("expected await expression")
    };
    let Expression::Call(call) = outer.operand.as_ref() else {
        panic!("expected call operand")
    };
    // The argument keeps its source parentheses as a singleton product.
    let Expression::Product(argument) = call.argument.as_ref() else {
        panic!("expected parenthesized argument")
    };
    assert!(matches!(argument.elements[0].value, Expression::Await(_)));

    // `await first () + await second ()` parses as `(await first ()) + (await second ())`.
    let Item::Binding(sum) = &module.items[4] else {
        panic!("expected binding")
    };
    let Some(Expression::Binary(binary)) = &sum.value else {
        panic!("expected binary expression")
    };
    assert!(matches!(binary.left.as_ref(), Expression::Await(_)));
    assert!(matches!(binary.right.as_ref(), Expression::Await(_)));

    // `coro` and `await` remain usable as ordinary identifiers.
    let identifiers = "let coro = 1\nlet await = 2\nlet total = coro + await\n";
    let module = parse(identifiers).expect("coro/await stay valid identifiers");
    assert_eq!(module.syntax.text(), identifiers);

    // The formatter is stable on coroutine syntax.
    let formatted = staple_syntax::format_source(source).expect("coroutine syntax should format");
    assert_eq!(
        staple_syntax::format_source(&formatted).expect("formatting is idempotent"),
        formatted,
    );

    // `coro` without a block is an ordinary identifier reference, not a coroutine.
    let bare = "let handle = coro\n";
    let module = parse(bare).expect("bare `coro` is an identifier");
    assert_eq!(module.syntax.text(), bare);
    let Item::Binding(handle) = &module.items[0] else {
        panic!("expected binding")
    };
    assert!(matches!(handle.value, Some(Expression::Name(_))));
}

#[test]
fn parses_fully_qualified_quote_expressions_losslessly() {
    let source = concat!(
        "macro capture = value => std.syntax.quote { $value }\n",
        "macro parsed = value => std.syntax.parse_quote { $value }\n",
        "macro imported = value => syntax.parse_quote { $value }\n",
    );
    let module = parse(source).expect("qualified quotations should parse");
    assert_eq!(module.syntax.text(), source);
}

#[test]
fn parses_mutable_parameter_types_losslessly() {
    use staple_syntax::{MutationTarget, MutationTargetKind};

    fn mutations(annotation: &Option<Type>) -> Vec<MutationTarget> {
        let Some(Type::Function(function)) = annotation else {
            panic!("expected function annotation");
        };
        function.mutations()
    }

    let source = concat!(
        "def f1: mut A -> () = a => ()\n",
        "def f2: (mut A, B) -> () = (a, b) => ()\n",
        "def f3: (mut a: A, b: B) -> () = (a, b) => ()\n",
        "def f4: (mut a: A, b: B) ->{mut IO} () = (a, b) => ()\n",
        "let operation: mut A -> () = f1\n",
    );
    let module = parse(source).expect("mutable parameter types should parse");
    assert_eq!(module.text(), source);

    let Item::Binding(f1) = unmodified_item(&module.items[0]) else {
        panic!("expected binding");
    };
    assert!(matches!(
        mutations(&f1.annotation).as_slice(),
        [MutationTarget {
            target: MutationTargetKind::Whole,
            ..
        }]
    ));

    let Item::Binding(f2) = unmodified_item(&module.items[1]) else {
        panic!("expected binding");
    };
    assert!(matches!(
        mutations(&f2.annotation).as_slice(),
        [MutationTarget {
            target: MutationTargetKind::Element(0),
            ..
        }]
    ));

    let Item::Binding(f3) = unmodified_item(&module.items[2]) else {
        panic!("expected binding");
    };
    assert!(matches!(
        mutations(&f3.annotation).as_slice(),
        [MutationTarget {
            target: MutationTargetKind::Element(0),
            ..
        }]
    ));

    let Item::Binding(f4) = unmodified_item(&module.items[3]) else {
        panic!("expected binding");
    };
    let Some(Type::Function(function)) = &f4.annotation else {
        panic!("expected function annotation");
    };
    assert_eq!(function.mutations().len(), 1);
    assert_eq!(function.effects.resources.len(), 1);
    assert!(function.effects.resources[0].mutable);

    assert!(parse("def bad: A ->{mut} () = a => ()\n").is_err());
    assert!(parse("def bad: A ->{move IO} () = a => ()\n").is_err());
    assert!(parse("def bad: (a: mut A, b: B) -> () = (a, b) => ()\n").is_err());
    assert!(parse("def bad: ((mut A, B), C) -> () = (a, b) => ()\n").is_err());
    assert!(parse("def bad: mut (mut A, B) -> () = (a, b) => ()\n").is_err());
}

#[test]
fn parses_marked_function_types_inside_parentheses() {
    use staple_syntax::{FunctionType, MutationTargetKind};

    fn single_element(ty: &Type) -> &Type {
        match ty {
            Type::Product(product) if product.elements.len() == 1 => &product.elements[0].ty,
            other => other,
        }
    }

    fn whole_marked_function(ty: &Type, moved: bool) -> &FunctionType {
        let Type::Function(function) = single_element(ty) else {
            panic!("expected a function type, got {ty:?}");
        };
        let targets = if moved {
            &function.moves()
        } else {
            &function.mutations()
        };
        assert!(matches!(
            targets.as_slice(),
            [target] if matches!(target.target, MutationTargetKind::Whole)
        ));
        function
    }

    let source = concat!(
        "let f: (mut I32 -> ()) = mut n => { n = 1 }
",
        "def run: (I32; (mut I32 -> ())) -> () = (n; f) => ()
",
        "def call: (mut I32 -> ()) -> () = f => ()
",
        "def consume: (move A -> (), mut B) -> () = (f, b) => ()
",
        "def twice: <A> ((mut A -> ()); mut A) -> () = (f; a) => ()
",
    );
    let module = parse(source).expect("marked function types in parentheses should parse");
    assert_eq!(module.text(), source);

    let Item::Binding(f) = &module.items[0] else {
        panic!("expected binding");
    };
    whole_marked_function(f.annotation.as_ref().unwrap(), false);

    let Item::Binding(run) = &module.items[1] else {
        panic!("expected binding");
    };
    let Some(Type::Function(run)) = &run.annotation else {
        panic!("expected function annotation");
    };
    assert!(run.mutations().is_empty());
    let Type::Product(slots) = run.parameter.as_ref() else {
        panic!("expected slotted parameter");
    };
    assert!(slots.slotted);
    assert!(!slots.elements[1].mutable);
    whole_marked_function(&slots.elements[1].ty, false);

    let Item::Binding(call) = &module.items[2] else {
        panic!("expected binding");
    };
    let Some(Type::Function(call)) = &call.annotation else {
        panic!("expected function annotation");
    };
    assert!(call.mutations().is_empty());
    whole_marked_function(&call.parameter, false);

    let Item::Binding(consume) = &module.items[3] else {
        panic!("expected binding");
    };
    let Some(Type::Function(consume)) = &consume.annotation else {
        panic!("expected function annotation");
    };
    assert!(consume.moves().is_empty());
    assert!(matches!(
        consume.mutations().as_slice(),
        [target] if matches!(target.target, MutationTargetKind::Element(1))
    ));
    let Type::Product(elements) = consume.parameter.as_ref() else {
        panic!("expected product parameter");
    };
    whole_marked_function(&elements.elements[0].ty, true);

    let Item::Binding(twice) = &module.items[4] else {
        panic!("expected binding");
    };
    let Some(Type::Forall(twice)) = &twice.annotation else {
        panic!("expected generic annotation");
    };
    let Type::Function(twice) = twice.body.as_ref() else {
        panic!("expected function body");
    };
    assert!(matches!(
        twice.mutations().as_slice(),
        [target] if matches!(target.target, MutationTargetKind::Element(1))
    ));
    let Type::Product(slots) = twice.parameter.as_ref() else {
        panic!("expected slotted parameter");
    };
    whole_marked_function(&slots.elements[0].ty, false);

    // A marker with no following `->` still marks the slot element itself.
    assert!(parse("def bad: (mut I32) = 1\n").is_err());
    assert!(parse("let bad: (I32; (mut I32)) -> () = (n; m) => ()\n").is_err());
}

fn unmodified_item(item: &Item) -> &Item {
    item
}

#[test]
fn lexes_number_literals_radixes_separators_and_suffixes() {
    for (source, expected) in [
        ("0xFF", TokenKind::Integer),
        ("0xffu8", TokenKind::Integer),
        ("0b1010", TokenKind::Integer),
        ("0o755", TokenKind::Integer),
        ("1_000_000", TokenKind::Integer),
        ("1_000.5", TokenKind::Float),
        ("6.022_140_76e23", TokenKind::Float),
        (".5e-3", TokenKind::Float),
        ("1e1_0", TokenKind::Float),
        ("0x7F_i8", TokenKind::Integer),
        ("1_f32", TokenKind::Float),
        ("0b1010_u16", TokenKind::Integer),
        ("42u8", TokenKind::Integer),
        ("7f64", TokenKind::Float),
        ("1.5f32", TokenKind::Float),
        ("1e3f32", TokenKind::Float),
        ("0b1f32", TokenKind::Integer),
        ("42abc", TokenKind::Integer),
        ("0x", TokenKind::Integer),
    ] {
        let tokens = staple_syntax::lex(source);
        assert_eq!(tokens.len(), 1, "{source}: {tokens:?}");
        assert_eq!(tokens[0].kind, expected, "{source}");
        assert_eq!(tokens[0].text, source, "{source}");
        assert_eq!(tokens[0].span, 0..source.len(), "{source}");
    }

    for source in [
        "pair.0",
        "x.0.1",
        "1.field",
        "1._x",
        "pair.0\nx.0.1\n1.field\n1._x\n",
    ] {
        let text = staple_syntax::lex(source)
            .iter()
            .map(|token| token.text.as_str())
            .collect::<String>();
        assert_eq!(text, source);
    }
    assert!(matches!(
        parse("1._x\n").expect("member access").items[0],
        Item::Expression(Expression::Access(_))
    ));
}

#[test]
fn access_indexes_reject_non_decimal_spellings() {
    for source in ["pair.0x1\n", "pair.1_0\n", "pair.0u8\n"] {
        let error = parse(source).expect_err("a product index must be decimal");
        assert!(
            error.message.contains("plain decimal digits"),
            "{source}: {}",
            error.message
        );
    }
}

#[test]
fn parses_float_literals_losslessly_without_stealing_access_dots() {
    let source = "1.0\n1.\n.5\n1e3\n1.5e-2\n1.e2\n1.field\n(1, 2).0\n";
    let root = parse(source).expect("float literals should parse");
    assert_eq!(root.text(), source);
    for item in &root.items[..6] {
        assert!(matches!(
            unmodified_item(item),
            Item::Expression(Expression::Float(_))
        ));
    }
    assert!(matches!(
        unmodified_item(&root.items[6]),
        Item::Expression(Expression::Access(access))
            if matches!(access.value.as_ref(), Expression::Integer(_))
                && access.accessor == Accessor::Name("field".into())
    ));
    assert!(matches!(
        unmodified_item(&root.items[7]),
        Item::Expression(Expression::Access(access))
            if access.accessor == Accessor::Index("0".into())
    ));
    assert_eq!(
        staple_syntax::lex("1e+")[0].kind,
        TokenKind::Float,
        "an incomplete exponent should remain one diagnostic token"
    );
}

#[test]
fn lexes_only_the_fixed_operator_vocabulary() {
    let source = "|> ..= && || == != <= >= .. <: ? | < > ^ *^ *. ++ %";
    let tokens = staple_syntax::lex(source)
        .into_iter()
        .filter(|token| !token.kind.is_trivia())
        .map(|token| (token.kind, token.text))
        .collect::<Vec<_>>();
    assert_eq!(
        tokens,
        [
            (TokenKind::Operator, "|>"),
            (TokenKind::Operator, "..="),
            (TokenKind::Operator, "&&"),
            (TokenKind::Operator, "||"),
            (TokenKind::Operator, "=="),
            (TokenKind::Operator, "!="),
            (TokenKind::Operator, "<="),
            (TokenKind::Operator, ">="),
            (TokenKind::Operator, ".."),
            (TokenKind::Operator, "<:"),
            (TokenKind::Operator, "?"),
            (TokenKind::Operator, "|"),
            (TokenKind::Operator, "<"),
            (TokenKind::Operator, ">"),
            (TokenKind::Caret, "^"),
            (TokenKind::Star, "*"),
            (TokenKind::Caret, "^"),
            (TokenKind::Star, "*"),
            (TokenKind::Dot, "."),
            (TokenKind::Plus, "+"),
            (TokenKind::Plus, "+"),
            (TokenKind::Percent, "%"),
        ]
        .map(|(kind, text)| (kind, text.to_owned()))
    );
}

#[test]
fn parses_nominal_representation_access_losslessly() {
    let source = "user.*\nuser.*.name\nouter.*.*.0\nlist.* |> length\n";
    let root = parse(source).expect("representation access should parse");
    assert_eq!(root.text(), source);
    assert!(matches!(
        unmodified_item(&root.items[0]),
        Item::Expression(Expression::Access(access))
            if access.accessor == Accessor::Representation
    ));
    assert!(matches!(
        unmodified_item(&root.items[1]),
        Item::Expression(Expression::Access(access))
            if access.accessor == Accessor::Name("name".into())
                && matches!(access.value.as_ref(), Expression::Access(inner) if inner.accessor == Accessor::Representation)
    ));
    let Item::Expression(Expression::Access(index)) = unmodified_item(&root.items[2]) else {
        panic!("expected positional access after representation projections");
    };
    assert_eq!(index.accessor, Accessor::Index("0".into()));
    let Expression::Access(middle) = index.value.as_ref() else {
        panic!("expected second representation projection");
    };
    assert_eq!(middle.accessor, Accessor::Representation);
    let Expression::Access(inner) = middle.value.as_ref() else {
        panic!("expected first representation projection");
    };
    assert_eq!(inner.accessor, Accessor::Representation);
    let Item::Expression(Expression::Pipe(pipe)) = unmodified_item(&root.items[3]) else {
        panic!("expected a pipe after representation access");
    };
    assert!(matches!(pipe.stage.as_ref(), Expression::Name(name) if name.name == "length"));
    assert!(
        matches!(pipe.receiver.as_ref(), Expression::Access(representation)
        if representation.accessor == Accessor::Representation)
    );
    assert!(parse("user.+\n").is_err());
}

#[test]
fn parses_match_expressions_and_wildcards_losslessly() {
    let source = concat!(
        "def choose = result: Ok<I32> | IOError => match result {\n",
        "  Ok value => value,\n",
        "  IOError (message, _) => { message },\n",
        "}\n",
        "def discard: I32 -> () = _ => ()\n",
    );
    let root = parse(source).expect("match expression should parse");
    assert_eq!(root.text(), source);
    let Item::Binding(choose) = unmodified_item(&root.items[0]) else {
        panic!("expected choose binding");
    };
    let Some(Expression::Function(function)) = &choose.value else {
        panic!("expected choose function");
    };
    let Expression::Match(match_) = function.body.as_ref() else {
        panic!("expected match expression");
    };
    assert_eq!(match_.arms.len(), 2);
    assert!(matches!(match_.arms[0].pattern, Pattern::Nominal(_)));
    assert!(matches!(match_.arms[1].pattern, Pattern::Nominal(_)));

    let Item::Binding(discard) = unmodified_item(&root.items[1]) else {
        panic!("expected discard binding");
    };
    let Some(Expression::Function(function)) = &discard.value else {
        panic!("expected discard function");
    };
    assert!(matches!(function.pattern, Pattern::Wildcard(_)));
}

#[test]
fn parses_typed_wildcard_parameters_losslessly() {
    let source = "def discard = _: String => ()\n";
    let root = parse(source).expect("typed wildcard parameter should parse");
    assert_eq!(root.text(), source);
    let Item::Binding(discard) = unmodified_item(&root.items[0]) else {
        panic!("expected discard binding");
    };
    let Some(Expression::Function(function)) = &discard.value else {
        panic!("expected discard function");
    };
    assert!(matches!(
        function.pattern,
        Pattern::Wildcard(ref wildcard) if !matches!(wildcard.ty, Type::Inferred(_))
    ));
}

#[test]
fn rejects_malformed_match_expressions() {
    assert!(parse("match value {}\n").is_err());
    assert!(parse("match value { Ok x x, IOError y => y }\n").is_err());
    assert!(parse("match value { Ok x => 1 IOError y => y }\n").is_err());
    assert!(parse("match value { Ok x => x,\n").is_err());
}

#[test]
fn parses_string_literal_types_and_patterns_losslessly() {
    let source = concat!(
        "type Answer = \"yes\" | \"no\"\n",
        "def render: Answer -> String = value => match value {\n",
        "  \"yes\" => \"affirmative\",\n",
        "  \"no\" => \"negative\",\n",
        "}\n",
    );
    let root = parse(source).expect("string literal types and patterns should parse");
    assert_eq!(root.text(), source);
    let Item::TypeDeclaration(answer) = &root.items[0] else {
        panic!("expected Answer type alias");
    };
    assert!(matches!(answer.underlying(), Some(Type::Sum(_))));
    let Item::Binding(render) = unmodified_item(&root.items[1]) else {
        panic!("expected render binding");
    };
    let Some(Expression::Function(function)) = &render.value else {
        panic!("expected render function");
    };
    let Expression::Match(match_) = function.body.as_ref() else {
        panic!("expected match body");
    };
    assert!(
        match_
            .arms
            .iter()
            .all(|arm| matches!(arm.pattern, Pattern::StringLiteral(_)))
    );
}

#[test]
fn parses_byte_literals_and_character_patterns_losslessly() {
    let source = concat!(
        "let quote = b'\"'\n",
        "let escaped = (b'\\'', b'\\x7F', ab'c')\n",
        "def kind: Option<Char> -> I32 = value => match value {\n",
        "  Some '\"' => 1,\n",
        "  Some '\\\\' => 2,\n",
        "  _ => 3,\n",
        "}\n",
    );
    let root = parse(source).expect("byte literals and character patterns should parse");
    assert_eq!(root.text(), source);
    let Item::Binding(quote) = &root.items[0] else {
        panic!("expected quote binding");
    };
    let Some(Expression::Byte(byte)) = &quote.value else {
        panic!("expected byte literal");
    };
    assert_eq!(byte.literal, "b'\"'");
    let Item::Binding(escaped) = &root.items[1] else {
        panic!("expected escaped binding");
    };
    let Some(Expression::Product(product)) = &escaped.value else {
        panic!("expected product");
    };
    let elements = product
        .elements
        .iter()
        .map(|element| &element.value)
        .collect::<Vec<_>>();
    assert!(matches!(elements[0], Expression::Byte(_)));
    assert!(matches!(elements[1], Expression::Byte(_)));
    // `b` only prefixes a byte literal at the start of a token.
    assert!(matches!(elements[2], Expression::Call(_)));
    let Item::Binding(kind) = unmodified_item(&root.items[2]) else {
        panic!("expected kind binding");
    };
    let Some(Expression::Function(function)) = &kind.value else {
        panic!("expected kind function");
    };
    let Expression::Match(match_) = function.body.as_ref() else {
        panic!("expected match body");
    };
    for arm in &match_.arms[..2] {
        let Pattern::Nominal(nominal) = &arm.pattern else {
            panic!("expected nominal pattern");
        };
        assert!(matches!(nominal.argument.as_ref(), Pattern::CharLiteral(_)));
    }
}

#[test]
fn parses_number_literal_types_and_dependent_product_sizes_losslessly() {
    let source = concat!(
        "type Three = 3\n",
        "type Vector<T, N where Natural N> = (T ^ N)\n",
        "let values: Vector<I32, Three> = (1, 2, 3)\n",
    );
    let root = parse(source).expect("number literal types should parse");
    assert_eq!(root.text(), source);
    let Item::TypeDeclaration(three) = &root.items[0] else {
        panic!("expected type alias");
    };
    assert!(matches!(three.underlying(), Some(Type::NumberLiteral(_))));
}

#[test]
fn parses_repeated_product_values_losslessly() {
    let source = concat!(
        "let zeros = (0 ^ 3)\n",
        "let none = (unit ^ 0)\n",
        "let one = (value ^ 1)\n",
        "let named = (seed x ^ width)\n",
    );
    let root = parse(source).expect("repeated product values should parse");
    assert_eq!(root.text(), source);

    let Item::Binding(zeros) = &root.items[0] else {
        panic!("expected binding");
    };
    let Some(Expression::RepeatedProduct(repeated)) = &zeros.value else {
        panic!("expected repeated product");
    };
    assert!(matches!(repeated.value.as_ref(), Expression::Integer(_)));
    assert!(matches!(repeated.count.as_ref(), Type::NumberLiteral(_)));

    let Item::Binding(named) = &root.items[3] else {
        panic!("expected binding");
    };
    let Some(Expression::RepeatedProduct(repeated)) = &named.value else {
        panic!("expected repeated product");
    };
    assert!(matches!(repeated.value.as_ref(), Expression::Call(_)));
    assert!(matches!(
        repeated.count.as_ref(),
        Type::Named(named) if named.name == "width"
    ));
}

#[test]
fn rejects_malformed_repeated_products() {
    assert!(parse("let slots = (value; 3)\n").is_ok());
    assert!(parse("type Slots = (I32; 3)\n").is_ok());
    assert!(parse("let good: (I32^3) = (0^3)\n").is_ok());
    assert!(parse("let bad = (a, b ^ 3)\n").is_err());
    assert!(parse("let bad = (name: value ^ 3)\n").is_err());
    assert!(parse("let bad = (...xs ^ 3)\n").is_err());
    assert!(parse("let bad = (value ^ )\n").is_err());
    assert!(parse("let bad = (value ^ 2 ^ 3)\n").is_err());
    assert!(parse("let bad = (value ^ count + 1)\n").is_err());
}

#[test]
fn parses_traits_implementations_and_bounds_losslessly() {
    let source = concat!(
        "pub trait ToString T {\n",
        "  to_string: T -> String\n",
        "}\n",
        "impl ToString I32 {\n",
        "  to_string = number => \"number\"\n",
        "}\n",
        "def print: <T where ToString T> T -> () = value => ()\n",
    );
    let root = parse(source).expect("trait syntax should parse");
    assert_eq!(root.text(), source);
    assert!(matches!(
        &root.items[0],
        Item::TraitDeclaration(declaration)
            if declaration.visibility == Visibility::Public
                && declaration.name == "ToString"
                && declaration.type_parameters.len() == 1
                && declaration.type_parameters[0].names() == ["T"]
                && declaration.members.len() == 1
    ));
    assert!(matches!(
        &root.items[1],
        Item::TraitImplementation(implementation)
            if implementation.trait_name.name == "ToString"
                && implementation.members.len() == 1
    ));
    let Item::Binding(binding) = unmodified_item(&root.items[2]) else {
        panic!("expected bounded function binding")
    };
    assert_eq!(binding.all_type_parameters().len(), 1);
    assert_eq!(binding.all_trait_bounds().len(), 1);
    assert_eq!(binding.all_trait_bounds()[0].trait_name.name, "ToString");
}

#[test]
fn rejects_def_keyword_on_implementation_members() {
    let source = concat!(
        "trait Show T { show: T -> String }\n",
        "impl Show I32 { def show = value => \"\" }\n",
    );
    parse(source).expect_err("impl members are written without `def`");
}

#[test]
fn parses_negative_trait_implementations_losslessly() {
    let source = concat!("type Handle wrap I32\n", "impl !Copy Handle {}\n",);
    let root = parse(source).expect("negative impl syntax should parse");
    assert_eq!(root.text(), source);
    assert!(matches!(
        &root.items[1],
        Item::TraitImplementation(implementation)
            if implementation.negative
                && implementation.trait_name.name == "Copy"
                && implementation.members.is_empty()
    ));
}

#[test]
fn parses_generic_conditional_trait_implementations_losslessly() {
    let source = concat!(
        "trait Bound T { check: T -> Bool }\n",
        "trait Other T { verify: T -> Bool }\n",
        "trait Target T { act: T -> T }\n",
        "impl Target I32 {\n",
        "  act = value => value\n",
        "}\n",
        "impl <T where Bound T> Target T {\n",
        "  act = value => value\n",
        "}\n",
        "impl <T where Bound T, Other T> Target T {\n",
        "  act = value => value\n",
        "}\n",
    );
    let root = parse(source).expect("generic trait implementation syntax should parse");
    assert_eq!(root.text(), source);

    let Item::TraitImplementation(concrete) = &root.items[3] else {
        panic!("expected concrete trait implementation");
    };
    assert!(concrete.type_parameters.is_empty());
    assert!(concrete.trait_bounds.is_empty());
    assert_eq!(concrete.trait_name.name, "Target");

    let Item::TraitImplementation(single_bound) = &root.items[4] else {
        panic!("expected generic trait implementation with one bound");
    };
    assert_eq!(single_bound.type_parameters.len(), 1);
    assert_eq!(single_bound.type_parameters[0].names(), ["T"]);
    assert_eq!(single_bound.trait_bounds.len(), 1);
    assert_eq!(single_bound.trait_bounds[0].trait_name.name, "Bound");
    assert_eq!(single_bound.trait_name.name, "Target");

    let Item::TraitImplementation(multi_bound) = &root.items[5] else {
        panic!("expected generic trait implementation with multiple bounds");
    };
    assert_eq!(multi_bound.type_parameters.len(), 1);
    assert_eq!(multi_bound.trait_bounds.len(), 2);
    assert_eq!(multi_bound.trait_bounds[0].trait_name.name, "Bound");
    assert_eq!(multi_bound.trait_bounds[1].trait_name.name, "Other");
    assert_eq!(multi_bound.trait_name.name, "Target");
}

#[test]
fn parses_curried_and_product_trait_parameters_and_arguments() {
    let source = concat!(
        "trait Add Left Right Output { add: (Left, Right) -> Output }\n",
        "trait Convert (From, To) { convert: From -> To }\n",
        "impl Add I32 I32 I32 { add = (left, right) => left + right }\n",
        "impl Convert (I32, String) { convert = value => \"converted\" }\n",
        "def combine: <L, R, O where Add L R O> (L, R) -> O = pair => Add.add pair\n",
    );
    let root = parse(source).expect("multi-parameter trait syntax should parse");
    assert_eq!(root.text(), source);

    let Item::TraitDeclaration(add) = &root.items[0] else {
        panic!("expected Add trait");
    };
    assert_eq!(add.type_parameters.len(), 3);
    assert_eq!(add.type_parameters[0].names(), ["Left"]);
    assert_eq!(add.type_parameters[1].names(), ["Right"]);
    assert_eq!(add.type_parameters[2].names(), ["Output"]);

    let Item::TraitDeclaration(convert) = &root.items[1] else {
        panic!("expected Convert trait");
    };
    assert_eq!(convert.type_parameters.len(), 1);
    assert_eq!(convert.type_parameters[0].names(), ["From", "To"]);

    let Item::TraitImplementation(add_impl) = &root.items[2] else {
        panic!("expected Add implementation");
    };
    assert_eq!(add_impl.arguments.len(), 3);
    let Item::TraitImplementation(convert_impl) = &root.items[3] else {
        panic!("expected Convert implementation");
    };
    assert_eq!(convert_impl.arguments.len(), 1);

    let Item::Binding(combine) = unmodified_item(&root.items[4]) else {
        panic!("expected bounded function");
    };
    assert_eq!(combine.all_trait_bounds()[0].arguments.len(), 3);
}

#[test]
fn parses_trait_prerequisites_losslessly() {
    let source = concat!(
        "trait Ord T where Eq T { compare: T -> T -> I32 }\n",
        "trait Relation (Left, Right) where Eq Left, Eq Right { related: (Left, Right) -> Bool }\n",
    );
    let root = parse(source).expect("trait prerequisites should parse");
    assert_eq!(root.text(), source);

    let Item::TraitDeclaration(ord) = &root.items[0] else {
        panic!("expected Ord trait");
    };
    assert_eq!(ord.prerequisites.len(), 1);
    assert_eq!(ord.prerequisites[0].trait_name.name, "Eq");
    assert_eq!(ord.prerequisites[0].arguments.len(), 1);

    let Item::TraitDeclaration(relation) = &root.items[1] else {
        panic!("expected Relation trait");
    };
    assert_eq!(relation.prerequisites.len(), 2);
    assert!(
        relation
            .prerequisites
            .iter()
            .all(|prerequisite| prerequisite.trait_name.name == "Eq")
    );
}

#[test]
fn parses_trait_associated_types_losslessly() {
    let source = concat!(
        "trait Iterator Iter { type Item\n next: Iter -> Item }\n",
        "trait Add Left Right { type Output where Eq Output\n add: Left -> Right -> Output }\n",
        "impl Iterator Counter { type Item = Int\n next = value => value }\n",
        "def iterate: <Iter where Iterator Iter> Iter -> () = value => ()\n",
    );
    let root = parse(source).expect("associated type syntax should parse");
    assert_eq!(root.text(), source);

    let Item::TraitDeclaration(iterator) = &root.items[0] else {
        panic!("expected Iterator trait");
    };
    assert_eq!(iterator.associated_types.len(), 1);
    assert_eq!(iterator.associated_types[0].name, "Item");
    // Associated types stay members; desugaring adds their hidden parameters.
    assert_eq!(iterator.type_parameters.len(), 1);
    assert_eq!(iterator.explicit_type_parameters().len(), 1);
    assert_eq!(iterator.members.len(), 1);

    let Item::TraitDeclaration(add) = &root.items[1] else {
        panic!("expected Add trait");
    };
    assert_eq!(add.associated_types[0].name, "Output");
    assert_eq!(add.type_parameters.len(), 2);
    assert!(add.prerequisites.is_empty());
    assert_eq!(add.associated_types[0].trait_bounds.len(), 1);

    let Item::TraitImplementation(implementation) = &root.items[2] else {
        panic!("expected Iterator implementation");
    };
    assert_eq!(implementation.associated_types.len(), 1);
    assert_eq!(implementation.associated_types[0].name, "Item");
    assert_eq!(implementation.members.len(), 1);

    let Item::Binding(iterate) = unmodified_item(&root.items[3]) else {
        panic!("expected iterate binding");
    };
    assert_eq!(iterate.all_trait_bounds()[0].arguments.len(), 1);
}

#[test]
fn parses_default_trait_members_losslessly() {
    let source = concat!(
        "trait Increment T {\n",
        "  increment: T -> T\n",
        "  twice: T -> T = value => increment (increment value)\n",
        "  identity: T -> T = value => { value }\n",
        "}\n",
    );
    let root = parse(source).expect("default trait members should parse");
    assert_eq!(root.text(), source);
    let Item::TraitDeclaration(trait_) = &root.items[0] else {
        panic!("expected trait declaration");
    };
    assert!(trait_.members[0].default.is_none());
    assert!(trait_.members[1].default.is_some());
    assert!(trait_.members[2].default.is_some());
}

#[test]
fn parses_use_declarations_and_public_items_losslessly() {
    let source = concat!(
        "use path.to.another_module\n",
        "use path.to.another_module.*\n",
        "use path.to.another_module.(func, MyType)\n",
        "use path.to.another_module.(func as my_func, Foo as Bar)\n",
        "use path.to.another_module.func\n",
        "use path.to.another_module.func as my_func\n",
        "pub use path.to.another_module.PublicType\n",
        "pub type PublicType = I32\n",
        "pub def public_value = 1\n",
    );
    let root = parse(source).expect("module syntax should parse");

    assert_eq!(root.text(), source);
    assert!(
        matches!(root.items[0], Item::UseDeclaration(ref use_) if use_.kind == UseKind::Dotted)
    );
    assert!(matches!(root.items[1], Item::UseDeclaration(ref use_) if use_.kind == UseKind::Glob));
    assert!(
        matches!(root.items[2], Item::UseDeclaration(ref use_) if selected_entries(&use_.kind) == vec![("func", None), ("MyType", None)])
    );
    assert!(
        matches!(root.items[3], Item::UseDeclaration(ref use_) if selected_entries(&use_.kind) == vec![("func", Some("my_func")), ("Foo", Some("Bar"))])
    );
    assert!(
        matches!(root.items[4], Item::UseDeclaration(ref use_) if use_.kind == UseKind::Dotted)
    );
    assert!(
        matches!(root.items[5], Item::UseDeclaration(ref use_) if matches!(&use_.kind, UseKind::Renamed { item, alias } if item == "func" && alias == "my_func"))
    );
    assert!(
        matches!(root.items[6], Item::UseDeclaration(ref use_) if use_.visibility == Visibility::Public)
    );
    assert!(
        matches!(root.items[7], Item::TypeDeclaration(ref declaration) if declaration.visibility == Visibility::Public)
    );
    let Item::TypeDeclaration(declaration) = &root.items[7] else {
        panic!("expected type declaration")
    };
    assert!(
        declaration
            .syntax
            .text()
            .ends_with("pub type PublicType = I32")
    );
    let Item::Binding(binding) = unmodified_item(&root.items[8]) else {
        panic!("expected binding")
    };
    assert_eq!(binding.visibility, Visibility::Public);
    assert!(binding.syntax.text().ends_with("pub def public_value = 1"));
}

/// Flattens a `UseKind::Selected` into `(name, alias)` pairs for assertions.
fn selected_entries(kind: &UseKind) -> Vec<(&str, Option<&str>)> {
    match kind {
        UseKind::Selected(names) => names
            .iter()
            .map(|import| (import.name.as_str(), import.alias.as_deref()))
            .collect(),
        other => panic!("expected a selected import, got {other:?}"),
    }
}

#[test]
fn rejects_space_separated_single_item_imports() {
    let error = parse("use path.to.module item\n")
        .expect_err("space-separated item imports should be rejected");
    assert!(error.message.contains("item imports use `.`"));
}

#[test]
fn parses_recursive_inline_submodules_losslessly() {
    let source = concat!(
        "pub mod outer {\n",
        "    use super.parent\n",
        "    mod inner { pub def value = 42 }\n",
        "}\n",
    );
    let root = parse(source).expect("submodules should parse");
    assert_eq!(root.text(), source);
    let Item::Submodule(outer) = &root.items[0] else {
        panic!("expected outer submodule");
    };
    assert_eq!(outer.name, "outer");
    assert_eq!(outer.visibility, Visibility::Public);
    assert!(matches!(outer.module.items[0], Item::UseDeclaration(_)));
    let Item::Submodule(inner) = &outer.module.items[1] else {
        panic!("expected nested submodule");
    };
    assert_eq!(inner.name, "inner");
    assert_eq!(inner.visibility, Visibility::Private);
}

#[test]
fn parses_current_module_declarations_losslessly() {
    let private = parse("mod\npub let answer = 42\n").expect("private module should parse");
    assert_eq!(private.visibility, Visibility::Private);
    assert!(private.declaration_syntax.is_some());
    assert_eq!(private.text(), "mod\npub let answer = 42\n");

    let public = parse("@doc(\"API\")\npub mod\npub let answer = 42\n")
        .expect("modified public module should parse");
    assert_eq!(public.visibility, Visibility::Public);
    assert_eq!(public.modifiers.len(), 1);
    assert_eq!(public.modifiers[0].name, "doc");

    assert!(parse("let answer = 42\npub mod\n").is_err());
    assert!(parse("pub mod\nmod\n").is_err());
    assert!(parse("mod {}\n").is_err());

    let inline =
        parse("pub mod api {\n    @doc(\"API module\")\n    mod\n    pub let answer = 42\n}\n")
            .expect("an inline module may declare its current-module metadata");
    let Item::Submodule(api) = &inline.items[0] else {
        panic!("expected inline module")
    };
    assert_eq!(api.module.modifiers.len(), 1);
}

#[test]
fn parses_package_visibility_losslessly() {
    let source = concat!(
        "pub(package) mod internal { pub(package) def value = 1 }\n",
        "pub(package) use internal.value\n",
        "pub(package) type Hidden wrap I32\n",
        "pub type Shared wrap pub(package) I32\n",
    );
    let root = parse(source).expect("package visibility should parse");
    assert_eq!(root.text(), source);
    assert!(
        matches!(&root.items[0], Item::Submodule(module) if module.visibility == Visibility::Package)
    );
    assert!(
        matches!(&root.items[1], Item::UseDeclaration(use_) if use_.visibility == Visibility::Package)
    );
    assert!(
        matches!(&root.items[2], Item::TypeDeclaration(declaration) if declaration.visibility == Visibility::Package)
    );
    assert!(matches!(&root.items[3], Item::TypeDeclaration(declaration)
        if declaration.visibility == Visibility::Public
            && declaration.representation_visibility() == Visibility::Package));

    assert!(parse("pub(repr(package)) def invalid = 1\n").is_err());
    assert!(parse("pub(package(repr)) type Invalid wrap I32\n").is_err());
}

#[test]
fn parses_block_scoped_submodules_losslessly() {
    let source = "let x = {\n    mod foo { pub def value = 42 }\n    0\n}\n";
    let root = parse(source).expect("block-scoped submodules should parse");
    assert_eq!(root.text(), source);
    let Item::Binding(binding) = unmodified_item(&root.items[0]) else {
        panic!("expected binding")
    };
    let Some(Expression::Block(block)) = &binding.value else {
        panic!("expected block value")
    };
    let Item::Submodule(submodule) = &block.items[0] else {
        panic!("expected block-scoped submodule");
    };
    assert_eq!(submodule.name, "foo");
    assert_eq!(submodule.visibility, Visibility::Private);
    assert!(matches!(submodule.module.items[0], Item::Binding(_)));
    assert!(matches!(block.items[1], Item::Expression(_)));

    assert!(parse("{ pub mod foo {} }\n").is_err());
}

#[test]
fn parses_block_scoped_type_declarations_losslessly() {
    let source = "let x = {\n    type Wrapped wrap I32\n    0\n}\n";
    let root = parse(source).expect("block-scoped type declarations should parse");
    assert_eq!(root.text(), source);
    let Item::Binding(binding) = unmodified_item(&root.items[0]) else {
        panic!("expected binding")
    };
    let Some(Expression::Block(block)) = &binding.value else {
        panic!("expected block value")
    };
    let Item::TypeDeclaration(declaration) = &block.items[0] else {
        panic!("expected block-scoped type declaration");
    };
    assert_eq!(declaration.name, "Wrapped");
    assert_eq!(declaration.kind(), TypeDeclarationKind::Wrapper);
    assert_eq!(declaration.visibility, Visibility::Private);
    assert!(matches!(block.items[1], Item::Expression(_)));

    assert!(parse("{ pub type Foo wrap I32 }\n").is_err());
}

#[test]
fn parses_block_scoped_use_declarations_losslessly() {
    let source = concat!(
        "let x = {\n",
        "    use path.to.another_module\n",
        "    use path.to.another_module.*\n",
        "    use path.to.another_module.(func, MyType)\n",
        "    use path.to.another_module.func as my_func\n",
        "    0\n",
        "}\n",
    );
    let root = parse(source).expect("block-scoped use declarations should parse");
    assert_eq!(root.text(), source);
    let Item::Binding(binding) = unmodified_item(&root.items[0]) else {
        panic!("expected binding")
    };
    let Some(Expression::Block(block)) = &binding.value else {
        panic!("expected block value")
    };
    assert!(matches!(
        &block.items[0],
        Item::UseDeclaration(use_) if use_.kind == UseKind::Dotted
    ));
    assert!(matches!(
        &block.items[1],
        Item::UseDeclaration(use_) if use_.kind == UseKind::Glob
    ));
    assert!(matches!(
        &block.items[2],
        Item::UseDeclaration(use_)
            if selected_entries(&use_.kind) == vec![("func", None), ("MyType", None)]
    ));
    assert!(matches!(
        &block.items[3],
        Item::UseDeclaration(use_)
            if matches!(&use_.kind, UseKind::Renamed { item, alias } if item == "func" && alias == "my_func")
    ));
    let Item::UseDeclaration(use_) = &block.items[0] else {
        panic!("expected use declaration")
    };
    assert_eq!(use_.visibility, Visibility::Private);
    assert!(matches!(block.items[4], Item::Expression(_)));

    assert!(parse("{ pub use path.to.another_module }\n").is_err());
}

#[test]
fn parses_namespace_qualified_types() {
    let root = parse("let value: types.Number = 1\n").expect("qualified type should parse");
    let Item::Binding(binding) = unmodified_item(&root.items[0]) else {
        panic!("expected binding")
    };
    let Some(Type::Named(named)) = &binding.annotation else {
        panic!("expected named type")
    };
    assert_eq!(named.namespace.as_deref(), Some("types"));
    assert_eq!(named.name, "Number");
}

#[test]
fn parses_opaque_type_declarations() {
    let root = parse("pub type I32 opaque\n").expect("opaque type should parse");
    assert!(matches!(
        root.items[0],
        Item::TypeDeclaration(ref declaration)
            if declaration.kind() == TypeDeclarationKind::Opaque
                && declaration.underlying().is_none()
    ));
}

#[test]
fn parses_type_declaration_bodies_into_structured_type_bodies() {
    let source = concat!(
        "type A = B\n",
        "type C wrap D\n",
        "pub type E wrap pub F\n",
        "pub type G wrap pub(package) H\n",
        "pub type I opaque\n",
        "pub type J\n",
    );
    let root = parse(source).expect("type bodies should parse");
    assert_eq!(root.text(), source);

    let bodies = root
        .items
        .iter()
        .map(|item| match item {
            Item::TypeDeclaration(declaration) => declaration.body.clone(),
            _ => panic!("expected type declaration"),
        })
        .collect::<Vec<_>>();

    let alias = bodies[0].as_ref().expect("alias body");
    assert_eq!(alias.kind, TypeBodyKind::Alias);
    assert_eq!(alias.representation.kind, VisibilityKind::Private);
    assert_eq!(alias.marker_syntax.text().trim(), "=");
    assert!(matches!(alias.underlying, Some(Type::Named(_))));

    let nominal = bodies[1].as_ref().expect("constructor body");
    assert_eq!(nominal.kind, TypeBodyKind::Wrapper);
    assert_eq!(nominal.representation.kind, VisibilityKind::Private);
    assert_eq!(nominal.marker_syntax.text().trim(), "wrap");

    let public = bodies[2].as_ref().expect("public constructor body");
    assert_eq!(public.kind, TypeBodyKind::Wrapper);
    assert_eq!(public.representation.kind, VisibilityKind::Public);
    assert_eq!(public.representation.syntax.text().trim(), "pub");
    assert_eq!(public.marker_syntax.text().trim(), "wrap");

    let package = bodies[3].as_ref().expect("package constructor body");
    assert_eq!(package.kind, TypeBodyKind::Wrapper);
    assert_eq!(package.representation.kind, VisibilityKind::Package);
    assert_eq!(package.representation.syntax.text().trim(), "pub(package)");

    let opaque = bodies[4].as_ref().expect("opaque body");
    assert_eq!(opaque.kind, TypeBodyKind::Opaque);
    assert_eq!(opaque.marker_syntax.text().trim(), "opaque");
    assert!(opaque.underlying.is_none());

    assert!(bodies[5].is_none());
}

#[test]
fn parses_from_type_bodies_with_representation_visibility() {
    let source = concat!(
        "type Meters from F64\n",
        "pub type Name from pub String\n",
        "pub type Id from pub(package) I64\n",
        "type Wrapped<T> from (value: T)\n",
    );
    let root = parse(source).expect("from bodies should parse");
    assert_eq!(root.text(), source);
    let declarations = root
        .items
        .iter()
        .map(|item| match item {
            Item::TypeDeclaration(declaration) => declaration,
            _ => panic!("expected type declaration"),
        })
        .collect::<Vec<_>>();
    for declaration in &declarations {
        assert_eq!(declaration.kind(), TypeDeclarationKind::From);
        assert!(declaration.kind().is_wrapper());
        let body = declaration.body.as_ref().expect("from body");
        assert_eq!(body.kind, TypeBodyKind::From);
        assert_eq!(body.marker_syntax.text().trim(), "from");
        assert!(body.underlying.is_some());
    }
    assert_eq!(
        declarations[0].representation_visibility(),
        Visibility::Private
    );
    assert_eq!(
        declarations[1].representation_visibility(),
        Visibility::Public
    );
    assert_eq!(
        declarations[2].representation_visibility(),
        Visibility::Package
    );
    assert_eq!(declarations[3].type_parameters.len(), 1);

    assert!(parse("type Bad from pub\n").is_err());
    assert!(parse("type Bad = pub(package) I32\n").is_err());
}

#[test]
fn treats_from_as_a_contextual_marker() {
    let source = "type from from I32\nlet from = 1\n";
    let root = parse(source).expect("`from` should remain an identifier");
    assert_eq!(root.text(), source);
    let Item::TypeDeclaration(declaration) = &root.items[0] else {
        panic!("expected type declaration");
    };
    assert_eq!(declaration.name, "from");
    assert_eq!(declaration.kind(), TypeDeclarationKind::From);
}

#[test]
fn parses_bodyless_types_as_singletons() {
    let root = parse("pub type Foo\n").expect("singleton type should parse");
    assert!(matches!(
        root.items[0],
        Item::TypeDeclaration(ref declaration)
            if declaration.kind() == TypeDeclarationKind::Singleton
                && declaration.underlying().is_none()
    ));
}

#[test]
fn parses_generic_opaque_type_declarations() {
    let root =
        parse("pub type RawPtr<Pointee> opaque\n").expect("generic opaque type should parse");
    assert!(matches!(
        root.items[0],
        Item::TypeDeclaration(ref declaration)
            if declaration.kind() == TypeDeclarationKind::Opaque
                && declaration.type_parameters.len() == 1
                && declaration.underlying().is_none()
    ));
}

#[test]
fn rejects_removed_pointer_type_syntax() {
    assert!(parse("let pointer: *I32\n").is_err());
    assert!(parse("let pointer: *const I32\n").is_err());
}

#[test]
fn parses_opaque_macro_declarations() {
    let root = parse("pub macro c_string: Expr -> Expr\n").expect("macro declaration should parse");
    assert!(matches!(
        root.items[0],
        Item::MacroDeclaration(ref declaration)
            if declaration.visibility == Visibility::Public
                && declaration.name == "c_string"
                && declaration.annotation.is_some()
                && declaration.value.is_none()
    ));
}

#[test]
fn parses_the_opaque_parse_quote_signature() {
    let source = "pub macro parse_quote: Braced<Syntax> -> Syntax\n";
    let root = parse(source).expect("primitive macro signature should parse");
    assert_eq!(root.text(), source);
    assert!(matches!(
        root.items[0],
        Item::MacroDeclaration(ref declaration)
            if declaration.name == "parse_quote"
                && declaration.type_parameters.is_empty()
                && declaration.trait_bounds.is_empty()
                && declaration.annotation.is_some()
    ));
}

#[test]
fn parses_macro_bodies_quotes_and_splices_losslessly() {
    let source = concat!(
        "macro choose = (condition; then; else) => quote {\n",
        "    match $condition { True() => $then, False() => $else, }\n",
        "}\n",
    );
    let root = parse(source).expect("user macro should parse");
    assert_eq!(root.text(), source);
    assert!(matches!(
        root.items[0],
        Item::MacroDeclaration(ref declaration)
            if declaration.annotation.is_none() && declaration.value.is_some()
    ));
}

#[test]
fn parses_typed_macro_parameters_and_literal_identifiers() {
    let source = concat!(
        "macro conditional = (condition: Expr; then_branch: Expr; ",
        "_: Ident<\"else\">; else_branch: Expr) => quote { $else_branch }\n",
    );
    let root = parse(source).expect("typed macro parameters should parse");
    assert_eq!(root.text(), source);
    let Item::MacroDeclaration(declaration) = &root.items[0] else {
        panic!("expected macro declaration");
    };
    // The value is recorded as written: one function over a slotted product,
    // not a curried chain.
    let Some(Expression::Function(function)) = &declaration.value else {
        panic!("expected a function value");
    };
    let Pattern::Product(parameters) = &function.pattern else {
        panic!("expected slotted parameters");
    };
    assert!(parameters.slotted);
    assert_eq!(parameters.elements.len(), 4);
    assert!(matches!(
        parameters.elements[2],
        Pattern::Wildcard(ref pattern) if !matches!(pattern.ty, Type::Inferred(_))
    ));
    assert!(matches!(function.body.as_ref(), Expression::Quote(_)));
}

#[test]
fn rejects_curried_macro_parameter_chains() {
    let error = parse("macro choose = condition => when_true => quote { $when_true }\n")
        .expect_err("a curried macro parameter chain should be rejected");
    assert!(
        error.message.contains("write `(a; b) => body`"),
        "unexpected error: {error:?}"
    );
}

#[test]
fn plain_item_splices_follow_line_boundaries() {
    let root = parse(concat!(
        "macro many = values => quote { companion Example {\n",
        "$items\n",
        "$visibility type Visible\n",
        "$last } }\n",
    ))
    .expect("plain item splices should parse");
    let Item::MacroDeclaration(declaration) = &root.items[0] else {
        panic!("expected macro declaration");
    };
    let Some(Expression::Function(function)) = &declaration.value else {
        panic!("expected macro function");
    };
    let Expression::Quote(quote) = function.body.as_ref() else {
        panic!("expected quote");
    };
    let staple_syntax::QuoteTemplate::Item(item) = &quote.template else {
        panic!("expected item template");
    };
    let Item::Submodule(module) = item.as_ref() else {
        panic!("expected companion");
    };
    assert!(matches!(module.module.items[0], Item::ItemSplice(_)));
    assert!(matches!(module.module.items[1], Item::VisibilitySplice(_)));
    assert!(matches!(module.module.items[2], Item::ItemSplice(_)));
}

#[test]
fn parses_expression_and_single_item_quotations_losslessly() {
    let source = concat!(
        "macro expression = value => quote { $value }\n",
        "macro definition = value => quote { def generated = () => $value; }\n",
        "macro singleton = value => quote { type Generated }\n",
    );
    let root = parse(source).expect("expression and item quotations should parse");
    assert_eq!(root.text(), source);

    let templates = root
        .items
        .iter()
        .map(|item| {
            let Item::MacroDeclaration(declaration) = item else {
                panic!("expected macro declaration");
            };
            let Some(Expression::Function(function)) = &declaration.value else {
                panic!("expected macro function");
            };
            let Expression::Quote(quote) = function.body.as_ref() else {
                panic!("expected quotation");
            };
            &quote.template
        })
        .collect::<Vec<_>>();
    assert!(matches!(
        templates[0],
        staple_syntax::QuoteTemplate::Expression(_)
    ));
    assert!(matches!(
        templates[1],
        staple_syntax::QuoteTemplate::Item(item)
            if matches!(item.as_ref(), item
                if matches!(item, Item::Binding(_)))
    ));
    assert!(matches!(
        templates[2],
        staple_syntax::QuoteTemplate::Item(item)
            if matches!(item.as_ref(), Item::TypeDeclaration(_))
    ));

    let module = parse("macro many = _ => quote { def first = 1; def second = 2 }\n")
        .expect("multi-item quotation should parse");
    let Item::MacroDeclaration(declaration) = &module.items[0] else {
        panic!("expected macro declaration");
    };
    let Some(Expression::Function(function)) = &declaration.value else {
        panic!("expected macro function");
    };
    assert!(matches!(
        function.body.as_ref(),
        Expression::Quote(quote) if matches!(&quote.template, staple_syntax::QuoteTemplate::Items(items) if items.len() == 2)
    ));
}

#[test]
fn parses_modifier_macro_definitions_and_item_modifiers_losslessly() {
    let source = concat!(
        "macro @identity: Item -> Item = item => item\n",
        "macro @replace: (Parenthesized<Expr>; Item) -> Item = (value; item) => quote { let generated = $value }\n",
        "@identity\n",
        "@replace(42)\n",
        "def original = () => 0\n",
    );
    let root = parse(source).expect("modifier macros should parse");
    assert_eq!(root.text(), source);
    let Item::MacroDeclaration(identity) = &root.items[0] else {
        panic!("expected modifier declaration");
    };
    assert!(identity.modifier);
    let Item::Modified(modified) = &root.items[2] else {
        panic!("expected modified item");
    };
    assert_eq!(modified.modifiers.len(), 2);
    assert_eq!(modified.modifiers[0].name, "identity");
    assert!(modified.modifiers[0].argument.is_none());
    assert_eq!(modified.modifiers[1].name, "replace");
    assert!(
        modified.modifiers[1]
            .argument
            .as_ref()
            .is_some_and(|argument| argument.expression.is_some())
    );
    assert!(matches!(modified.item.as_ref(), Item::Binding(_)));
}

#[test]
fn parses_triple_slash_docs_on_named_declarations_and_members() {
    let source = concat!(
        "/// Type line 1\r\n",
        "/// Type line 2\r\n",
        "pub type Documented wrap I32\r\n",
        "trait Example T {\r\n",
        "  /// Member docs\r\n",
        "  member: T -> T\r\n",
        "}\r\n",
        "//// ordinary comment\r\n",
        "def plain = 0\r\n",
    );
    let module = parse(source).expect("doc comments should parse");
    assert_eq!(module.text(), source);
    let Item::TypeDeclaration(documented) = &module.items[0] else {
        panic!("expected documented type declaration");
    };
    assert_eq!(documented.docs, [" Type line 1", " Type line 2"]);
    let Item::TraitDeclaration(declaration) = &module.items[1] else {
        panic!("expected trait declaration");
    };
    assert_eq!(declaration.members[0].docs, [" Member docs"]);
    let Item::Binding(binding) = &module.items[2] else {
        panic!("expected binding");
    };
    assert!(binding.docs.is_empty());
}

#[test]
fn parses_metadata_aware_macro_calls_losslessly() {
    let source = concat!(
        "macro define = (metadata: MacroCallMetadata; ty: Type) => quote { type Generated = $ty }\n",
        "pub define I32\n",
        "pub(package) define I32\n",
        "configure value pub I32\n",
        "configure value pub(package) I32\n",
    );
    let root = parse(source).expect("visibility syntax should parse");
    assert_eq!(root.text(), source);
    let Item::MacroDeclaration(declaration) = &root.items[0] else {
        panic!("expected macro declaration");
    };
    let Some(Expression::Function(function)) = &declaration.value else {
        panic!("expected macro body");
    };
    assert!(matches!(&function.pattern, Pattern::Product(p) if p.slotted && p.elements.len() == 2));
    let Expression::Quote(quote) = function.body.as_ref() else {
        panic!("expected item quotation");
    };
    assert!(matches!(
        &quote.template,
        staple_syntax::QuoteTemplate::Item(item)
            if matches!(item.as_ref(), Item::TypeDeclaration(_))
    ));
    assert!(matches!(
        &root.items[1],
        Item::VisibilityMacroInvocation(invocation)
            if invocation.visibility.kind == staple_syntax::VisibilityKind::Public
    ));
    assert!(matches!(
        &root.items[2],
        Item::VisibilityMacroInvocation(invocation)
            if invocation.visibility.kind == staple_syntax::VisibilityKind::Package
    ));
}

#[test]
fn parses_modifier_sequences_in_structural_macro_products() {
    let source = "macro collect = body: Braced<Separated<(Sequence<Modifier>, Ident<String>, Option<Type>), Comma>> => quote {}\n";
    let root = parse(source).expect("modifier-prefixed structural products should parse");
    assert_eq!(root.text(), source);
}

#[test]
fn parses_modifier_prefixes_as_macro_call_metadata() {
    let source = concat!(
        "macro define = MacroCallMetadata => quote { let generated: I32 = 42 }\n",
        "/// generated documentation\n",
        "@outer\n",
        "@inner\n",
        "pub define\n",
    );
    let root = parse(source).expect("metadata prefixes should parse");
    assert_eq!(root.text(), source);
    let Item::VisibilityMacroInvocation(invocation) = &root.items[1] else {
        panic!("expected metadata macro invocation");
    };
    assert_eq!(
        invocation.visibility.kind,
        staple_syntax::VisibilityKind::Public
    );
    assert_eq!(invocation.modifiers.len(), 3);
    assert_eq!(invocation.modifiers[0].name, "doc");
    assert_eq!(invocation.modifiers[1].name, "outer");
    assert_eq!(invocation.modifiers[2].name, "inner");
}

#[test]
fn parses_doc_comments_before_metadata_calls() {
    let source = concat!(
        "macro define = MacroCallMetadata => quote { let generated: I32 = 42 }\n",
        "/// generated documentation\n",
        "pub define\n",
    );
    let root = parse(source).expect("documentation should become metadata");
    let Item::VisibilityMacroInvocation(invocation) = &root.items[1] else {
        panic!("expected metadata macro invocation");
    };
    assert_eq!(invocation.modifiers.len(), 1);
    assert_eq!(invocation.modifiers[0].name, "doc");
    assert_eq!(
        invocation.modifiers[0].doc.as_deref(),
        Some(" generated documentation")
    );
}

#[test]
fn preserves_doc_comments_interleaved_with_metadata_modifiers() {
    let source = concat!(
        "macro define = MacroCallMetadata => quote { let generated: I32 = 42 }\n",
        "@outer\n",
        "/// generated documentation\n",
        "@inner\n",
        "pub define\n",
    );
    let root = parse(source).expect("interleaved metadata prefixes should parse");
    let Item::VisibilityMacroInvocation(invocation) = &root.items[1] else {
        panic!("expected metadata macro invocation");
    };
    assert_eq!(
        invocation
            .modifiers
            .iter()
            .map(|modifier| modifier.name.as_str())
            .collect::<Vec<_>>(),
        ["outer", "doc", "inner"]
    );
}

#[test]
fn parses_declaration_style_item_macro_punctuation_losslessly() {
    let source = concat!(
        "typegroup Local { Unit, }\n",
        "pub typegroup Result<T, E> { Ok wrap pub T, Err wrap pub E, }\n",
        "value = 1\n",
        "identity = argument => argument\n",
    );
    let root = parse(source).expect("declaration-style macro calls should parse");
    assert_eq!(root.text(), source);
    assert!(matches!(
        &root.items[0],
        item
            if matches!(item, Item::Expression(Expression::Call(_)))
    ));
    assert!(matches!(
        &root.items[1],
        Item::VisibilityMacroInvocation(invocation)
            if invocation.visibility.kind == staple_syntax::VisibilityKind::Public
    ));
    assert!(matches!(
        unmodified_item(&root.items[2]),
        Item::Assignment(_)
    ));
    assert!(matches!(
        unmodified_item(&root.items[3]),
        Item::Assignment(_)
    ));
}

#[test]
fn parses_type_companion_blocks_losslessly() {
    let source = concat!(
        "companion Animal { pub def move_to = animal => animal }\n",
        "companion<T where Bound T> Box<T> { def value = () => 1 }\n",
    );
    let root = parse(source).expect("companion blocks should parse");
    assert_eq!(root.text(), source);
    assert!(
        matches!(&root.items[0], Item::Submodule(module) if module.companion && module.name == "Animal")
    );
    assert!(
        matches!(&root.items[1], Item::Submodule(module) if module.companion && module.name == "Box")
    );
    assert!(parse("pub companion Animal {}\n").is_err());
    // A structural target is named by its written form.
    let structural = parse("companion (I32, I32) {}\n").expect("structural targets should parse");
    assert!(
        matches!(&structural.items[0], Item::Submodule(module) if module.companion && module.name == "(I32, I32)")
    );
}

#[test]
fn recognizes_blanket_companion_targets() {
    let source = "companion<T where Iterator T> T { pub def size = iter: T => 0 }\n";
    let root = parse(source).expect("a blanket companion should parse");
    assert_eq!(root.text(), source);
    let Item::Submodule(blanket) = &root.items[0] else {
        panic!("companion")
    };
    assert_eq!(blanket.blanket_parameter(), Some("T"));
    let Item::Submodule(generic) = &parse("companion<T> Box<T> {}\n").unwrap().items[0] else {
        panic!("companion")
    };
    assert_eq!(generic.blanket_parameter(), None);
    assert!(parse("companion<F, A> F<A> {}\n").is_err());
}

#[test]
fn parses_pipe_method_calls_below_application_precedence() {
    let source = "animal |> move_to (1.0, 1.0)\n";
    let root = parse(source).expect("companion method call should parse");
    assert_eq!(root.text(), source);
    let Item::Expression(Expression::Pipe(pipe)) = &root.items[0] else {
        panic!("expected a pipe");
    };
    let Expression::Call(stage) = pipe.stage.as_ref() else {
        panic!("expected the stage to be the call as written");
    };
    assert!(matches!(stage.callee.as_ref(), Expression::Name(name) if name.name == "move_to"));
    assert!(matches!(stage.argument.as_ref(), Expression::Product(_)));
    assert!(parse("animal^ 1\n").is_err());
}

#[test]
fn parses_grouped_type_and_pattern_macro_arguments_losslessly() {
    let source = concat!(
        "inspect_type (I32 -> I32)\n",
        "inspect_type (Result I32 Error)\n",
        "inspect_pattern (Some value)\n",
        "inspect_pattern ((left, right)) (40, 2)\n",
    );
    let root = parse(source).expect("grouped category arguments should parse");
    assert_eq!(root.text(), source);
    let item = &root.items[0];
    let Item::Expression(Expression::Call(call)) = item else {
        panic!("expected macro call");
    };
    assert!(matches!(
        call.argument.as_ref(),
        Expression::SyntaxArgument(_)
    ));
}

#[test]
fn parses_hello_world_losslessly() {
    let source = include_str!("../../staple-compiler/examples/hello_world.sta");
    let root = parse(source).expect("hello_world should parse");

    assert_eq!(root.text(), source);
    assert_eq!(root.items.len(), 2);
    assert!(matches!(root.items[0], Item::UseDeclaration(_)));
    assert!(matches!(
        root.items[1],
        ref item
            if matches!(item, Item::Expression(Expression::Call(_)))
    ));
}

#[test]
fn parses_product_parameter_and_expression_body() {
    let source = "def add: _ -> I32 = (a: I32, b: I32) => a + b\n";
    let root = parse(source).expect("function should parse");
    assert_eq!(root.text(), source);
    let Item::Binding(binding) = unmodified_item(&root.items[0]) else {
        panic!("expected binding");
    };
    let Expression::Function(function) = binding.value.as_ref().expect("function value") else {
        panic!("expected function");
    };
    assert!(
        matches!(function.pattern, Pattern::Product(ref product) if !product.slotted && product.elements.len() == 2)
    );
    let Expression::Binary(binary) = function.body.as_ref() else {
        panic!("expected surface `+` expression");
    };
    assert_eq!(binary.operator, BinaryOperator::Add);
    assert_eq!(binary.operator_syntax.text().trim(), "+");
    assert!(matches!(binary.left.as_ref(), Expression::Name(name) if name.name == "a"));
    assert!(matches!(binary.right.as_ref(), Expression::Name(name) if name.name == "b"));
}

#[test]
fn conversion_syntax_parses_to_a_conversion_expression() {
    for (source, target) in [
        ("value as I64", "I64"),
        ("value as Slice<U8>", "Slice<U8>"),
        ("value as RawPtr<I32>", "RawPtr<I32>"),
        ("value as (I32, String)", "(I32, String)"),
        ("value as I32 -> I32", "I32 -> I32"),
        ("value as I32 | String", "I32 | String"),
        ("value as _", "_"),
    ] {
        let module = parse(source).expect("conversion should parse");
        let Item::Expression(Expression::Conversion(conversion)) = &module.items[0] else {
            panic!("expected a conversion for {source}");
        };
        assert_eq!(conversion.syntax.text(), source);
        assert_eq!(conversion.operator_syntax.text().trim(), "as");
        assert_eq!(conversion.ty.syntax().text().trim(), target);
        assert!(
            matches!(conversion.value.as_ref(), Expression::Name(name) if name.name == "value")
        );
    }
}

#[test]
fn conversions_bind_between_prefix_operators_and_arithmetic_and_chain_left() {
    let module = parse("-f x as I64 as F64 * y + z == result").unwrap();
    let Item::Expression(Expression::Binary(comparison)) = &module.items[0] else {
        panic!("expected comparison");
    };
    assert_eq!(comparison.operator, BinaryOperator::Equal);
    let Expression::Binary(sum) = comparison.left.as_ref() else {
        panic!("expected sum")
    };
    assert_eq!(sum.operator, BinaryOperator::Add);
    let Expression::Binary(product) = sum.left.as_ref() else {
        panic!("expected product")
    };
    assert_eq!(product.operator, BinaryOperator::Multiply);
    let Expression::Conversion(outer) = product.left.as_ref() else {
        panic!("expected outer conversion")
    };
    assert_eq!(outer.ty.syntax().text().trim(), "F64");
    let Expression::Conversion(inner) = outer.value.as_ref() else {
        panic!("expected inner conversion")
    };
    assert_eq!(inner.ty.syntax().text().trim(), "I64");
    let Expression::Call(call) = inner.value.as_ref() else {
        panic!("expected a call")
    };
    assert!(matches!(call.callee.as_ref(), Expression::Unary(_)));
}

/// `expression` with every prefix operator, call and `?` parenthesized.
fn grouped(expression: &Expression) -> String {
    match expression {
        Expression::Unary(unary) => {
            format!("({}{})", unary.operator.text(), grouped(&unary.operand))
        }
        Expression::Call(call) => {
            format!("({} {})", grouped(&call.callee), grouped(&call.argument))
        }
        Expression::Try(try_) => format!("({}?)", grouped(&try_.operand)),
        Expression::Await(await_) => format!("(await {})", grouped(&await_.operand)),
        Expression::Access(access) if matches!(access.value.as_ref(), Expression::Try(_)) => {
            panic!("access after `?` is not rendered")
        }
        Expression::Binary(binary) => format!(
            "({} {} {})",
            grouped(&binary.left),
            binary.operator_syntax.text().trim(),
            grouped(&binary.right)
        ),
        other => other.syntax().text().trim().to_owned(),
    }
}

#[test]
fn prefix_operators_bind_tighter_than_application() {
    for (source, expected) in [
        ("-f x", "((-f) x)"),
        ("!is_empty list", "((!is_empty) list)"),
        ("!List.is_empty list", "((!List.is_empty) list)"),
        ("-a.b", "(-a.b)"),
        ("- -x", "(-(-x))"),
        ("!!x", "(!(!x))"),
        ("!-x", "(!(-x))"),
        ("-!x", "(-(!x))"),
        ("-a * b", "((-a) * b)"),
        ("!x?", "(!(x?))"),
        ("-a.b?", "(-(a.b?))"),
        ("!x ?", "(!(x?))"),
        ("!f x ?", "(((!f) x)?)"),
        ("!await run ()", "(!(await (run ())))"),
    ] {
        assert_eq!(grouped(&parsed_expression(source)), expected, "{source}");
    }
    // Parentheses negate the call.
    let Expression::Unary(negation) = parsed_expression("-(f x)") else {
        panic!("expected negation");
    };
    assert_eq!(negation.operand.syntax().text().trim(), "(f x)");
}

#[test]
fn a_not_operator_begins_an_argument_and_a_negation_does_not() {
    for (source, expected) in [
        ("f !x", "(f (!x))"),
        ("f ! x", "(f (!x))"),
        ("f !!x", "(f (!(!x)))"),
        ("f !-x", "(f (!(-x)))"),
        ("f !a.b c", "((f (!a.b)) c)"),
        ("f !(g x) y", "((f (!(g x))) y)"),
        ("f !x ?", "((f (!x))?)"),
        (
            "check !flag \"flag is set\"",
            "((check (!flag)) \"flag is set\")",
        ),
        ("f -x", "(f - x)"),
        ("f !-x - y", "((f (!(-x))) - y)"),
        ("a != b", "(a != b)"),
        ("a !=b", "(a != b)"),
    ] {
        assert_eq!(grouped(&parsed_expression(source)), expected, "{source}");
    }
    for (source, condition) in [
        ("if !ready { run () }", "(!ready)"),
        ("if !list.is_empty { run () }", "(!list.is_empty)"),
        (
            "if !(List.is_empty items) { run () }",
            "(!(List.is_empty items))",
        ),
        ("while !done { run () }", "(!done)"),
    ] {
        let Expression::Call(body) = parsed_expression(source) else {
            panic!("expected a call for {source}");
        };
        let Expression::Call(head) = body.callee.as_ref() else {
            panic!("expected two arguments for {source}");
        };
        assert_eq!(grouped(&head.argument), condition, "{source}");
    }
    // A `!` on the next line starts a statement of its own.
    let root = parse("def f = () => {\n    run\n    !x\n}\n").unwrap();
    assert_eq!(root.syntax.text(), "def f = () => {\n    run\n    !x\n}\n");
    assert!(parse("impl !Copy T {}\n").is_ok());
    assert!(parse("f x ? !y\n").is_err());
}

#[test]
fn conversion_types_stop_at_newlines_and_require_a_target() {
    let source =
        "use std.convert.Convert as Convert\nlet first = value as I64\nlet second = value as F64\n";
    let module = parse(source).unwrap();
    assert_eq!(module.items.len(), 3);
    assert_eq!(module.syntax.text(), source);
    for invalid in [
        "value as",
        "value as + other",
        "as I64",
        "value as\nlet other = 1",
    ] {
        assert!(parse(invalid).is_err(), "should reject {invalid}");
    }
}

#[test]
fn parses_low_precedence_type_ascription_expression() {
    let source = "let add = (a: I32, b: I32) => I32 :: a + b\n";
    let root = parse(source).expect("function should parse");
    let Item::Binding(binding) = unmodified_item(&root.items[0]) else {
        panic!("expected binding");
    };
    let Some(Expression::Function(function)) = &binding.value else {
        panic!("expected function");
    };

    let Expression::TypeAscription(ascription) = function.body.as_ref() else {
        panic!("expected type ascription expression");
    };
    assert!(matches!(ascription.ty, Type::Named(ref named) if named.name == "I32"));
    assert!(
        matches!(ascription.value.as_ref(), Expression::Binary(binary) if binary.operator == BinaryOperator::Add)
    );
    assert_eq!(root.text(), source);
}

#[test]
fn parses_type_ascriptions_with_full_types_and_expressions() {
    for (source, expected_type, expected_value) in [
        ("I32 :: a + b", "I32", "a + b"),
        ("I32 :: f a + b", "I32", "f a + b"),
        (
            "I32 -> I32 :: value => value",
            "I32 -> I32",
            "value => value",
        ),
        ("I32 | String :: value", "I32 | String", "value"),
        ("List<I32> :: values", "List<I32>", "values"),
        ("(I32, I32) :: (1, 2)", "(I32, I32)", "(1, 2)"),
        ("I32 :: I8 :: 42", "I32", "I8 :: 42"),
        ("I32 ::\n    a + b", "I32", "a + b"),
    ] {
        let module = parse(source).expect("type ascription should parse");
        let Item::Expression(Expression::TypeAscription(annotation)) = &module.items[0] else {
            panic!("expected type ascription for {source}");
        };
        assert_eq!(annotation.ty.syntax().text().trim(), expected_type);
        assert_eq!(annotation.value.syntax().text().trim(), expected_value);
        assert_eq!(annotation.syntax.text(), source);
    }

    let module = parse("(I32 :: a) + b").expect("grouped ascription should parse");
    let Item::Expression(Expression::Binary(binary)) = &module.items[0] else {
        panic!("expected sum outside the ascription");
    };
    let Expression::Product(group) = binary.left.as_ref() else {
        panic!("expected grouped ascription");
    };
    assert!(matches!(
        group.elements[0].value,
        Expression::TypeAscription(_)
    ));

    assert!(parse("let value = I32 ::").is_err());
    assert!(parse("let value = :: 42").is_err());
    assert!(parse("let value = I32 : : 42").is_err());
}

#[test]
fn type_ascription_does_not_consume_the_next_binding() {
    let source = "let first = I32 :: 1\nlet second = U8 :: 2\n";
    let module = parse(source).expect("separate annotated bindings should parse");
    assert_eq!(module.items.len(), 2);
    assert_eq!(module.syntax.text(), source);
    assert_eq!(
        staple_syntax::lex("satisfies")[0].kind,
        TokenKind::Identifier
    );
    assert_eq!(staple_syntax::lex("::")[0].kind, TokenKind::DoubleColon);
}

#[test]
fn rejects_removed_inline_function_result_annotation() {
    assert!(parse("let add = (a: I32, b: I32) -> I32 => a + b\n").is_err());
}

#[test]
fn parses_contextually_typed_curried_parameters() {
    let source = "def add: I32 -> I32 -> I32 = a => b => a + b\n";
    let root = parse(source).expect("curried function should parse");
    let Item::Binding(binding) = unmodified_item(&root.items[0]) else {
        panic!("expected binding");
    };
    let Some(Expression::Function(outer)) = &binding.value else {
        panic!("expected outer function");
    };

    assert!(matches!(outer.pattern.ty(), Type::Inferred(_)));
    assert!(matches!(outer.body.as_ref(), Expression::Function(_)));
    assert_eq!(root.text(), source);
}

#[test]
fn parses_juxtaposed_function_parameters_and_types() {
    let root = parse("let add: (x: I32; y: I32) -> I32 = (x: I32; y: I32) => x + y\n")
        .expect("juxtaposed function should parse");
    let staple_syntax::Item::Binding(binding) = &root.items[0] else {
        panic!("expected binding");
    };
    let Some(staple_syntax::Type::Function(annotation)) = &binding.annotation else {
        panic!("expected function annotation");
    };
    assert!(matches!(
        annotation.parameter.as_ref(),
        staple_syntax::Type::Product(product) if product.slotted && product.elements.len() == 2
    ));
    let Some(staple_syntax::Expression::Function(function)) = &binding.value else {
        panic!("expected function expression");
    };
    assert!(matches!(
        function.pattern,
        staple_syntax::Pattern::Product(ref product) if product.slotted && product.elements.len() == 2
    ));
}

#[test]
fn rejects_defaults_on_juxtaposed_parameter_slots() {
    let error =
        parse("def render: (width: I32 = 800; body: (() -> ())) -> () = (width; body) => ()\n")
            .expect_err("juxtaposed slots must have exact arity");
    assert!(
        error
            .message
            .contains("slotted product slots cannot declare defaults"),
        "{}",
        error.message
    );

    parse("def render: (((width: I32 = 800)); body: (() -> ())) -> () = (width; body) => ()\n")
        .expect("a nested product parameter may retain its own field defaults");
}

#[test]
fn parses_mixed_precedence_builtin_operator_expression() {
    let source = "1 + 2 * 3\n";
    let root = parse(source).expect("builtin operator expression should parse");
    let Item::Expression(Expression::Binary(add)) = unmodified_item(&root.items[0]) else {
        panic!("expected surface `+` expression");
    };
    assert_eq!(add.operator, BinaryOperator::Add);
    assert!(matches!(add.left.as_ref(), Expression::Integer(int) if int.literal == "1"));
    let Expression::Binary(multiply) = add.right.as_ref() else {
        panic!("expected `2 * 3` nested under `+`");
    };
    assert_eq!(multiply.operator, BinaryOperator::Multiply);
    assert!(matches!(multiply.left.as_ref(), Expression::Integer(int) if int.literal == "2"));
    assert!(matches!(multiply.right.as_ref(), Expression::Integer(int) if int.literal == "3"));
    assert_eq!(root.text(), source);
}

#[test]
fn parses_logical_and_or_as_surface_binary_nodes() {
    let source = "a && b || c\n";
    let root = parse(source).expect("logical operator expression should parse");
    let Item::Expression(Expression::Binary(or)) = unmodified_item(&root.items[0]) else {
        panic!("expected top-level surface `||`");
    };
    assert_eq!(or.operator, BinaryOperator::Or);
    let Expression::Binary(and) = or.left.as_ref() else {
        panic!("expected `&&` to bind tighter than `||`");
    };
    assert_eq!(and.operator, BinaryOperator::And);
    assert!(matches!(and.left.as_ref(), Expression::Name(name) if name.name == "a"));
    assert!(matches!(and.right.as_ref(), Expression::Name(name) if name.name == "b"));
    assert!(matches!(or.right.as_ref(), Expression::Name(name) if name.name == "c"));
    assert_eq!(root.text(), source);
}

#[test]
fn parses_left_associative_logical_and_chains() {
    let source = "a && b && c\n";
    let root = parse(source).expect("chained `&&` should parse");
    let Item::Expression(Expression::Binary(outer)) = unmodified_item(&root.items[0]) else {
        panic!("expected `&&` chain to parse as surface binary nodes");
    };
    assert_eq!(outer.operator, BinaryOperator::And);
    assert!(matches!(outer.right.as_ref(), Expression::Name(name) if name.name == "c"));
    let Expression::Binary(inner) = outer.left.as_ref() else {
        panic!("expected `a && b` nested under the outer `&&`, confirming left-associativity");
    };
    assert_eq!(inner.operator, BinaryOperator::And);
    assert!(matches!(inner.left.as_ref(), Expression::Name(name) if name.name == "a"));
    assert!(matches!(inner.right.as_ref(), Expression::Name(name) if name.name == "b"));
}

#[test]
fn logical_operators_bind_looser_than_comparisons() {
    let source = "1 == 1 && 2 == 2\n";
    let root = parse(source).expect("`&&` mixed with comparisons should parse");
    let Item::Expression(Expression::Binary(and)) = unmodified_item(&root.items[0]) else {
        panic!("expected `&&` at the top, binding looser than `==`");
    };
    assert_eq!(and.operator, BinaryOperator::And);
    assert!(
        matches!(and.left.as_ref(), Expression::Binary(value) if value.operator == BinaryOperator::Equal)
    );
    assert!(
        matches!(and.right.as_ref(), Expression::Binary(value) if value.operator == BinaryOperator::Equal)
    );
}

#[test]
fn allows_chaining_logical_operators_unlike_comparisons() {
    parse("a && b && c || d\n").expect("`&&`/`||` are associative and may be chained freely");
}

#[test]
fn rejects_chained_comparison_operators() {
    let error = parse("1 == 2 == 3\n").expect_err("chained comparisons should be rejected");
    assert!(error.message.contains("cannot be chained"));
}

#[test]
fn rejects_chained_range_operators() {
    let error = parse("0 .. 1 .. 2\n").expect_err("chained ranges should be rejected");
    assert!(error.message.contains("cannot be chained"));
}

#[test]
fn rejects_dot_as_a_binding_name() {
    let error = parse("def .: I32 -> I32 = x => x\n")
        .expect_err("dot should remain punctuation rather than a binding name");

    assert_eq!(error.message, "expected binding name");
}

#[test]
fn rejects_the_old_function_body_arrow() {
    let error = parse("let answer = () -> 42\n").expect_err("old syntax should not parse");

    assert!(error.message.contains("expected `=>`"));
}

#[test]
fn parse_errors_report_one_based_line_and_character_column() {
    let error =
        parse("let first = 1\nlet café = ").expect_err("missing expression should not parse");

    assert_eq!(
        error.to_string(),
        "expected expression at line 2, column 12"
    );
}

#[test]
fn parses_single_parameter_and_application() {
    let source = "def identity: _ -> String = (s: String) => consume (s)\n";
    let root = parse(source).expect("function should parse");
    assert_eq!(root.text(), source);
    let Item::Binding(binding) = unmodified_item(&root.items[0]) else {
        panic!("expected binding");
    };
    let Expression::Function(function) = binding.value.as_ref().expect("function value") else {
        panic!("expected function");
    };
    assert!(matches!(
        function.pattern,
        Pattern::Product(ref product)
            if matches!(
                product.elements.first(),
                Some(Pattern::Binding(binding)) if binding.name == "s"
            )
    ));
    let Expression::Call(call) = function.body.as_ref() else {
        panic!("expected call");
    };
    assert!(matches!(*call.argument, Expression::Product(_)));
}

#[test]
fn parses_nested_product_patterns_losslessly() {
    let source = "let first = (x: I32, (y: I32, z: I32)) => x + y\n";
    let root = parse(source).expect("nested product pattern should parse");
    let Item::Binding(binding) = unmodified_item(&root.items[0]) else {
        panic!("expected binding");
    };
    let Some(Expression::Function(function)) = &binding.value else {
        panic!("expected function");
    };
    let Pattern::Product(pattern) = &function.pattern else {
        panic!("expected product pattern");
    };

    assert!(matches!(pattern.elements[1], Pattern::Product(_)));
    assert_eq!(root.text(), source);
}

#[test]
fn parses_at_patterns_losslessly_and_right_associatively() {
    let source = concat!(
        "let point@(x, y) = (1, 2)\n",
        "let mut outer: (I32, I32)@inner@(left, right) = (1, 2)\n",
        "def copy = outer@(left, right) => outer\n",
    );
    let root = parse(source).expect("at-patterns should parse");
    assert_eq!(root.text(), source);

    let Item::PatternBinding(point) = unmodified_item(&root.items[0]) else {
        panic!("expected destructuring binding");
    };
    assert!(matches!(point.pattern, Pattern::At(_)));

    let Item::PatternBinding(outer_let) = unmodified_item(&root.items[1]) else {
        panic!("expected destructuring binding");
    };
    let Pattern::At(outer) = &outer_let.pattern else {
        panic!("expected outer at-pattern");
    };
    assert!(outer.binding.mutable);
    assert!(matches!(outer.pattern.as_ref(), Pattern::At(_)));

    let Item::Binding(copy) = unmodified_item(&root.items[2]) else {
        panic!("expected function binding");
    };
    let Some(Expression::Function(function)) = &copy.value else {
        panic!("expected function");
    };
    let Pattern::At(parameter) = &function.pattern else {
        panic!("expected parameter at-pattern");
    };
    assert_eq!(parameter.binding.name, "outer");

    assert!(parse("let _@(x, y) = (1, 2)\n").is_err());
    assert!(parse("let (x, y)@point = (1, 2)\n").is_err());
    assert!(parse("let point@ = (1, 2)\n").is_err());
    let marked = parse("def marked = mut outer@(left, right) => outer\n")
        .expect("a top-level at-pattern alias may declare whole-parameter mutation");
    let Item::Binding(marked) = unmodified_item(&marked.items[0]) else {
        panic!("expected function binding");
    };
    let Some(Expression::Function(function)) = &marked.value else {
        panic!("expected function");
    };
    assert!(matches!(&function.pattern, Pattern::At(at) if at.binding.mutable));
}

#[test]
fn comments_and_crlf_are_preserved() {
    let source = "// entry\r\ndef main: _ -> String = () => {\r\n  \"ok\"\r\n}\r\n";
    let root = parse(source).expect("source should parse");
    assert_eq!(root.text(), source);
    assert!(
        root.syntax
            .tokens()
            .iter()
            .any(|token| token.kind == TokenKind::LineComment)
    );
    assert!(
        root.syntax
            .tokens()
            .iter()
            .any(|token| token.text == "\r\n")
    );
}

#[test]
fn lexes_block_comments_including_nesting_and_unterminated() {
    let single = staple_syntax::lex("/* comment */");
    assert_eq!(single.len(), 1);
    assert_eq!(single[0].kind, TokenKind::BlockComment);
    assert_eq!(single[0].text, "/* comment */");

    let nested = staple_syntax::lex("/* outer /* inner */ still outer */rest");
    assert_eq!(nested[0].kind, TokenKind::BlockComment);
    assert_eq!(nested[0].text, "/* outer /* inner */ still outer */");
    assert_eq!(nested[1].text, "rest");

    let unterminated = staple_syntax::lex("/* never closed");
    assert_eq!(unterminated.len(), 1);
    assert_eq!(unterminated[0].kind, TokenKind::BlockComment);
    assert_eq!(unterminated[0].text, "/* never closed");

    assert!(TokenKind::BlockComment.is_trivia());
}

#[test]
fn block_comments_are_trivia_and_preserved() {
    let source =
        "def main/* inline */: _ -> String =\n/* leading */() => {\n  \"ok\" /* trailing */\n}\n";
    let root = parse(source).expect("block comments should parse");
    assert_eq!(root.syntax.text(), source);
    assert_eq!(
        root.syntax
            .tokens()
            .iter()
            .filter(|token| token.kind == TokenKind::BlockComment)
            .count(),
        3
    );
}

#[test]
fn parses_named_product_types_values_and_access() {
    let source = concat!(
        "def args: (name: String, int)\n",
        "type user_id wrap int\n",
        "def value = (name: \"staple\", 1)\n",
        "def by_name = args.name\n",
        "def by_index = args.1\n",
    );
    let root = parse(source).expect("named product syntax should parse");

    assert_eq!(root.text(), source);
    let Item::Binding(args) = unmodified_item(&root.items[0]) else {
        panic!("expected args binding");
    };
    let Type::Product(args_type) = args.annotation.as_ref().expect("args type") else {
        panic!("expected product type");
    };
    assert_eq!(args_type.elements[0].name.as_deref(), Some("name"));
    assert_eq!(args_type.elements[1].name, None);

    assert!(matches!(
        root.items[1],
        Item::TypeDeclaration(ref declaration)
            if declaration.kind() == TypeDeclarationKind::Wrapper
    ));

    let Item::Binding(value) = unmodified_item(&root.items[2]) else {
        panic!("expected value binding");
    };
    let Expression::Product(value) = value.value.as_ref().expect("product value") else {
        panic!("expected product value");
    };
    assert_eq!(value.elements[0].name.as_deref(), Some("name"));

    let Item::Binding(by_name) = unmodified_item(&root.items[3]) else {
        panic!("expected name access binding");
    };
    assert!(matches!(
        by_name.value,
        Some(Expression::Access(ref access)) if access.accessor == Accessor::Name("name".into())
    ));

    let Item::Binding(by_index) = unmodified_item(&root.items[4]) else {
        panic!("expected index access binding");
    };
    assert!(matches!(
        by_index.value,
        Some(Expression::Access(ref access)) if access.accessor == Accessor::Index("1".into())
    ));
}

#[test]
fn parses_anonymous_product_field_defaults() {
    let root = parse("def text: (String, x: I32 = 0, y: I32 = 0) -> () = (text, x, y) => ()\n")
        .expect("product field defaults should parse");
    let Item::Binding(text) = unmodified_item(&root.items[0]) else {
        panic!("expected binding");
    };
    let Type::Function(function) = text.annotation.as_ref().expect("function type") else {
        panic!("expected function type");
    };
    let Type::Product(parameters) = function.parameter.as_ref() else {
        panic!("expected product parameter");
    };
    assert!(parameters.elements[0].default.is_none());
    assert!(parameters.elements[1].default.is_some());
    assert!(parameters.elements[2].default.is_some());
}

#[test]
fn parses_contextual_named_product_initializers_losslessly() {
    let source = "let value: (I32, a: I32, b: I32) = (1, .b: 3, .a: 2)\n";
    let root = parse(source).expect("designated product syntax should parse");
    assert_eq!(root.text(), source);
    let Item::Binding(value) = unmodified_item(&root.items[0]) else {
        panic!("expected binding");
    };
    let Some(Expression::Product(product)) = &value.value else {
        panic!("expected product expression");
    };
    assert!(!product.elements[0].designated);
    assert!(product.elements[1].designated);
    assert_eq!(product.elements[1].name.as_deref(), Some("b"));
    assert!(product.elements[2].designated);
    assert_eq!(product.elements[2].name.as_deref(), Some("a"));
}

#[test]
fn rejects_positional_elements_after_a_designated_initializer() {
    let error = parse("let value: (a: I32, I32) = (.a: 1, 2)\n")
        .expect_err("positional suffix should be rejected");
    assert!(
        error
            .message
            .contains("must precede designated initializers")
    );
}

#[test]
fn type_declaration_underlying_type_stops_at_newline() {
    let source = concat!(
        "type Test wrap ()\n",
        "\n",
        "std.io.println \"Hello, world!\"\n",
    );
    let root = parse(source).expect("item after a type alias should parse");
    assert_eq!(root.text(), source);
    assert_eq!(root.items.len(), 2);

    assert!(matches!(
        root.items[0],
        Item::TypeDeclaration(ref declaration)
            if matches!(
                declaration.underlying(),
                Some(Type::Product(product)) if product.elements.is_empty()
            )
    ));

    let item = &root.items[1];
    let Item::Expression(Expression::Call(call)) = item else {
        panic!("expected a call expression, not a continued type application");
    };
    let Expression::Access(println) = call.callee.as_ref() else {
        panic!("expected `std.io.println` access chain as callee");
    };
    assert_eq!(println.accessor, Accessor::Name("println".into()));
}

#[test]
fn parses_compile_time_parameters_and_type_application() {
    let source = concat!(
        "type Pair<A, B> = (A, B)\n",
        "type Box<T> wrap (value: T)\n",
        "def identity: <T> T -> T = x => x\n",
        "def pair: Pair<String, I32>\n",
    );
    let root = parse(source).expect("generic syntax should parse");
    assert_eq!(root.text(), source);
    let Item::TypeDeclaration(pair) = &root.items[0] else {
        panic!("expected type declaration");
    };
    assert_eq!(pair.type_parameters.len(), 2);
    let Item::Binding(identity) = unmodified_item(&root.items[2]) else {
        panic!("expected generic function binding");
    };
    assert_eq!(identity.all_type_parameters().len(), 1);
    let Item::Binding(value) = unmodified_item(&root.items[3]) else {
        panic!("expected annotated binding");
    };
    assert!(matches!(value.annotation, Some(Type::Application(_))));
}

#[test]
fn parses_default_type_bounds_losslessly() {
    let source = concat!(
        "type Box<T = String> wrap (value: T)\n",
        "type Pair<A, B = A> = (A, B)\n",
        "trait Increment (T = I32) { increment: T -> T }\n",
    );
    let root = parse(source).expect("default type bounds should parse");
    assert_eq!(root.text(), source);

    let Item::TypeDeclaration(boxed) = &root.items[0] else {
        panic!("expected type declaration");
    };
    assert_eq!(boxed.default_bounds.len(), 1);
    assert_eq!(boxed.default_bounds[0].parameter.name, "T");
    assert!(matches!(boxed.default_bounds[0].default, Type::Named(_)));

    let Item::TypeDeclaration(pair) = &root.items[1] else {
        panic!("expected type alias declaration");
    };
    assert_eq!(pair.default_bounds.len(), 1);
    assert_eq!(pair.default_bounds[0].parameter.name, "B");

    let Item::TraitDeclaration(increment) = &root.items[2] else {
        panic!("expected trait declaration");
    };
    assert_eq!(increment.default_bounds.len(), 1);
    assert_eq!(increment.default_bounds[0].parameter.name, "T");
}

#[test]
fn parses_inline_default_type_bounds_losslessly() {
    let source = concat!(
        "pub type Ident<Spelling = String where Spelling <: String> wrap pub Spelling\n",
        "type Pair<A, B = A> = (A, B)\n",
        "trait Converts From (To = String) { convert: From -> To }\n",
    );
    let root = parse(source).expect("inline default type bounds should parse");
    assert_eq!(root.text(), source);

    let Item::TypeDeclaration(ident) = &root.items[0] else {
        panic!("expected type declaration");
    };
    assert_eq!(ident.type_parameters.len(), 1);
    assert_eq!(ident.default_bounds.len(), 1);
    assert_eq!(ident.default_bounds[0].parameter.name, "Spelling");
    assert_eq!(ident.subtype_bounds.len(), 1);
    assert_eq!(ident.subtype_bounds[0].parameter.name, "Spelling");

    let Item::TypeDeclaration(pair) = &root.items[1] else {
        panic!("expected type alias declaration");
    };
    assert_eq!(pair.type_parameters.len(), 2);
    assert_eq!(pair.default_bounds.len(), 1);
    assert_eq!(pair.default_bounds[0].parameter.name, "B");

    let Item::TraitDeclaration(converts) = &root.items[2] else {
        panic!("expected trait declaration");
    };
    assert_eq!(converts.type_parameters.len(), 2);
    assert_eq!(converts.default_bounds.len(), 1);
    assert_eq!(converts.default_bounds[0].parameter.name, "To");
}

#[test]
fn rejects_inline_default_on_a_product_type_parameter() {
    assert!(parse("type Bad = (A, B) ?= (I32, I32) => (A, B)\n").is_err());
}

#[test]
fn combines_inline_and_trailing_default_type_bounds() {
    let source = concat!(
        "type Triple<A = I32, B, C = B> = (A, B, C)\n",
        "type Triple<A = I32, B = A> = (A, B)\n",
    );
    let root = parse(source).expect("mixed inline and trailing defaults should parse");
    assert_eq!(root.text(), source);

    let Item::TypeDeclaration(triple) = &root.items[0] else {
        panic!("expected type declaration");
    };
    assert_eq!(triple.type_parameters.len(), 3);
    assert_eq!(triple.default_bounds.len(), 2);
    assert_eq!(triple.default_bounds[0].parameter.name, "A");
    assert_eq!(triple.default_bounds[1].parameter.name, "C");
}

#[test]
fn parses_sized_relaxations_losslessly() {
    let source = concat!(
        "pub type SharedLike<T where ?Sized T> wrap pub T\n",
        "def preserve: <T where ?Sized T> Shared<T> -> Shared<T> = value => value\n",
        "def ordinary: <T> T -> T = value => value\n",
    );
    let root = parse(source).expect("`?Sized` clauses should parse");
    assert_eq!(root.text(), source);

    // `?Sized` clauses are recorded as written; name resolution applies them.
    let Item::TypeDeclaration(reference) = &root.items[0] else {
        panic!("expected type declaration");
    };
    assert!(matches!(
        reference.sized_relaxations.as_slice(),
        [relaxation] if relaxation.parameter.name == "T"
    ));

    let Item::Binding(preserve) = unmodified_item(&root.items[1]) else {
        panic!("expected generic binding");
    };
    let Some(Expression::Function(function)) = &preserve.value else {
        panic!("expected function value");
    };
    let Some(Type::Forall(annotation)) = &preserve.annotation else {
        panic!("expected generic annotation");
    };
    assert!(function.generics.is_none());
    assert!(matches!(
        annotation.generics.sized_relaxations.as_slice(),
        [relaxation] if relaxation.parameter.name == "T"
    ));

    let Item::Binding(ordinary) = unmodified_item(&root.items[2]) else {
        panic!("expected generic binding");
    };
    let Some(Type::Forall(annotation)) = &ordinary.annotation else {
        panic!("expected generic annotation");
    };
    assert!(annotation.generics.sized_relaxations.is_empty());

    assert!(parse("type Bad<T where ?Other T> = T\n").is_err());
    // Whether the clause names a parameter of this header is checked during
    // name resolution, not parsing.
    assert!(parse("type Bad<T where ?Sized U> = T\n").is_ok());
}

#[test]
fn parses_public_representations_and_nominal_patterns() {
    let source = concat!(
        "pub type Box<T> wrap pub (value: T)\n",
        "let Box (value) = Box (value: 42)\n",
        "def unbox: Box<I32> -> I32 = Box value => value\n",
    );
    let root = parse(source).expect("nominal patterns should parse");
    let Item::TypeDeclaration(declaration) = &root.items[0] else {
        panic!("expected type declaration");
    };
    assert_eq!(declaration.representation_visibility(), Visibility::Public);
    assert!(matches!(
        unmodified_item(&root.items[1]),
        Item::PatternBinding(binding)
            if matches!(binding.pattern, Pattern::Nominal(_))
    ));
    let Item::Binding(binding) = unmodified_item(&root.items[2]) else {
        panic!("expected function binding");
    };
    let Some(Expression::Function(function)) = &binding.value else {
        panic!("expected function expression");
    };
    assert!(matches!(function.pattern, Pattern::Nominal(_)));
}

#[test]
fn parses_moved_nominal_destructure_patterns() {
    let source = concat!(
        "pub type Box<T> wrap pub (value: T)\n",
        "def unbox: <T> move Box<T> -> T = move Box (value) => value\n",
        "def pair: (move Box<I32>, I32) -> I32 = (move Box (value), other) => value\n",
    );
    let root = parse(source).expect("moved nominal patterns should parse");

    let Item::Binding(binding) = unmodified_item(&root.items[1]) else {
        panic!("expected function binding");
    };
    let Some(Expression::Function(function)) = &binding.value else {
        panic!("expected function expression");
    };
    let Pattern::Nominal(nominal) = &function.pattern else {
        panic!("expected a nominal pattern");
    };
    assert!(nominal.moved);

    let Item::Binding(binding) = unmodified_item(&root.items[2]) else {
        panic!("expected function binding");
    };
    let Some(Expression::Function(function)) = &binding.value else {
        panic!("expected function expression");
    };
    let Pattern::Product(product) = &function.pattern else {
        panic!("expected a product pattern");
    };
    assert!(matches!(
        &product.elements[0],
        Pattern::Nominal(nominal) if nominal.moved
    ));
}

#[test]
fn rejects_move_outside_function_parameter_position() {
    assert!(
        parse("pub type Box<T> wrap pub (value: T)\nlet move Box (value) = Box (value: 1)\n")
            .is_err()
    );
    assert!(
        parse(concat!(
            "pub type Box<T> wrap pub (value: T)\n",
            "def f = value => match value { move Box (inner) => inner }\n",
        ))
        .is_err()
    );
}

#[test]
fn rejects_invalid_representation_and_pattern_visibility_syntax() {
    assert!(parse("pub(repr) type Number wrap I32\n").is_err());
    assert!(parse("pub(repr(package)) type Number wrap I32\n").is_err());
    assert!(parse("type Number = alias I32\n").is_err());
    assert!(parse("type Number = pub I32\n").is_err());
    assert!(parse("pub let (a, b) = (1, 2)\n").is_err());
    assert!(parse("pub(repr) def value = 1\n").is_err());

    // Representation visibility that exceeds the type's visibility is a
    // resolution diagnostic, not a parse error, so macro-generated
    // declarations can be validated after visibility splices are applied.
    assert!(parse("type Number wrap pub I32\n").is_ok());
    assert!(parse("pub(package) type Number wrap pub I32\n").is_ok());
    assert!(parse("pub(package) type Number wrap pub(package) I32\n").is_ok());
}

#[test]
fn treats_alias_wrap_and_opaque_as_contextual_markers() {
    let source = concat!(
        "type alias wrap I32\n",
        "type wrap = I32\n",
        "type opaque opaque\n",
        "let alias = 1\n",
        "let wrap = 2\n",
        "let opaque = 3\n",
    );
    let root = parse(source).expect("contextual markers should remain identifiers");
    assert_eq!(root.text(), source);
    let Item::TypeDeclaration(alias) = &root.items[0] else {
        panic!("expected type declaration");
    };
    assert_eq!(alias.name, "alias");
    assert_eq!(alias.kind(), TypeDeclarationKind::Wrapper);
    let Item::TypeDeclaration(wrap) = &root.items[1] else {
        panic!("expected type declaration");
    };
    assert_eq!(wrap.name, "wrap");
    assert_eq!(wrap.kind(), TypeDeclarationKind::Alias);
    let Item::TypeDeclaration(opaque) = &root.items[2] else {
        panic!("expected type declaration");
    };
    assert_eq!(opaque.name, "opaque");
    assert_eq!(opaque.kind(), TypeDeclarationKind::Opaque);
    for item in &root.items[3..] {
        assert!(matches!(unmodified_item(item), Item::Binding(_)));
    }

    assert!(parse("type Alias = alias\n").is_err());
    assert!(parse("type Wrap wrap\n").is_err());
    assert!(parse("type Legacy = wrap I32\n").is_err());
    assert!(parse("type Legacy = pub from I32\n").is_err());
    assert!(parse("type Legacy = opaque\n").is_err());
}

#[test]
fn block_items_are_typed() {
    let source = "def answer = () => { let x = 40 }\n";
    let root = parse(source).expect("block should parse");
    let Item::Binding(binding) = unmodified_item(&root.items[0]) else {
        panic!("expected binding");
    };
    let Some(Expression::Function(function)) = &binding.value else {
        panic!("expected function");
    };
    let Expression::Block(block) = function.body.as_ref() else {
        panic!("expected block");
    };
    assert!(matches!(block.items[0], Item::Binding(_)));
}

#[test]
fn rejects_unsupported_items_in_blocks() {
    for source in [
        "{ extern \"c\" {} }\n",
        "{ macro generated = () }\n",
        "{ trait Generated {} }\n",
        "{ impl Generated I32 {} }\n",
    ] {
        assert!(
            parse(source).is_err(),
            "unsupported block item parsed: {source}"
        );
    }
}

#[test]
fn parses_modifiers_on_block_items() {
    let source = "{ @outer @inner(42) let value = 1 }\n";
    let root = parse(source).expect("block item modifiers should parse");
    let Item::Expression(Expression::Block(block)) = &root.items[0] else {
        panic!("expected block expression");
    };
    let Item::Modified(modified) = &block.items[0] else {
        panic!("expected modified block item");
    };
    assert_eq!(modified.modifiers.len(), 2);
    assert!(matches!(modified.item.as_ref(), Item::Binding(_)));
}

#[test]
fn parses_multiple_top_level_items() {
    let source = "let greeting = \"hello\"\nprintln greeting\nprintln \"second\"\n";
    let root = parse(source).expect("top-level items should parse");

    assert_eq!(root.text(), source);
    assert_eq!(root.items.len(), 3);
    assert!(matches!(
        root.items[0],
        ref item if matches!(item, Item::Binding(_))
    ));
    assert!(matches!(root.items[1], Item::Expression(_)));
    assert!(matches!(root.items[2], Item::Expression(_)));
}

#[test]
fn parses_returns_and_semicolon_separated_items_losslessly() {
    let source = concat!(
        "use std.core.*;",
        "type Number = I32;",
        "extern \"c\" { exit: I32 -> (); };",
        "def answer = () => { let value = 42; return value; };",
        "answer ();",
    );
    let root = parse(source).expect("semicolon-separated source should parse");

    assert_eq!(root.text(), source);
    assert_eq!(root.items.len(), 5);
    let Item::Binding(answer) = unmodified_item(&root.items[3]) else {
        panic!("expected answer binding");
    };
    let Some(Expression::Function(function)) = &answer.value else {
        panic!("expected function");
    };
    let Expression::Block(block) = function.body.as_ref() else {
        panic!("expected function block");
    };
    assert!(matches!(block.items[1], Item::Return(_)));
    assert!(
        root.syntax
            .tokens()
            .iter()
            .any(|token| token.kind == TokenKind::Return)
    );
    assert!(
        root.syntax
            .tokens()
            .iter()
            .any(|token| token.kind == TokenKind::Semicolon)
    );
}

#[test]
fn rejects_missing_return_values_and_empty_separators() {
    assert!(parse("def invalid = () => { return; }\n").is_err());
    assert!(parse("def invalid = () => { return\n42 }\n").is_err());
    assert!(parse("let value = 1;; value\n").is_err());
}

#[test]
fn parses_sum_types_and_propagating_patterns_losslessly() {
    let source = concat!(
        "def read: String -> Ok<String> | IOError = path => Ok(path)\n",
        "def parse = (path: String) => { let ?Ok(file) = read(path); Ok(file) }\n",
    );
    let root = parse(source).expect("sum and propagation syntax should parse");
    assert_eq!(root.text(), source);
    let Item::Binding(read) = unmodified_item(&root.items[0]) else {
        panic!("expected read binding");
    };
    assert!(
        matches!(read.annotation, Some(Type::Function(ref function)) if matches!(function.result.as_ref(), Type::Sum(_)))
    );
    let Item::Binding(parse_binding) = unmodified_item(&root.items[1]) else {
        panic!("expected parse binding");
    };
    let Some(Expression::Function(function)) = &parse_binding.value else {
        panic!("expected function");
    };
    let Expression::Block(block) = function.body.as_ref() else {
        panic!("expected block");
    };
    assert!(matches!(
        block.items[0],
        Item::PatternBinding(ref binding)
            if binding.kind == staple_syntax::PatternBindingKind::Propagating
    ));
}

#[test]
fn parses_array_spread_and_variable_index_syntax() {
    let source = concat!(
        "def fixed: Shared<(I32 ^ 3)>\n",
        "def slices: Slice<I32>\n",
        "def mixed: (String, ...(I32 ^ 3), ...(I32, I32))\n",
        "let expanded = (prefix: \"value\", ...mixed, suffix: 1)\n",
        "let value = slices[index].0\n",
    );
    let module = parse(source).expect("product extensions should parse");
    assert_eq!(module.text(), source);

    let Item::Binding(fixed) = unmodified_item(&module.items[0]) else {
        panic!("expected fixed binding");
    };
    assert!(matches!(fixed.annotation, Some(Type::Application(_))));

    let Item::Binding(expanded) = unmodified_item(&module.items[3]) else {
        panic!("expected expanded binding");
    };
    let Some(Expression::Product(expanded)) = &expanded.value else {
        panic!("expected expanded product value");
    };
    assert!(expanded.elements[1].spread);

    let Item::Binding(value) = unmodified_item(&module.items[4]) else {
        panic!("expected indexed binding");
    };
    assert!(matches!(value.value, Some(Expression::Access(_))));
}

#[test]
fn parses_named_product_value_spread_syntax() {
    let source = concat!(
        "let dimensions = (height: 600, width: 800)\n",
        "let config: (width: I32, height: I32, title: String) = (\n",
        "    ...=dimensions,\n",
        "    title: \"Staple\",\n",
        ")\n",
    );
    let module = parse(source).expect("named product spreads should parse");
    assert_eq!(module.text(), source);

    let Item::Binding(config) = unmodified_item(&module.items[1]) else {
        panic!("expected config binding");
    };
    let Some(Expression::Product(config)) = &config.value else {
        panic!("expected config product value");
    };
    assert!(config.elements[0].spread);
    assert!(config.elements[0].named_spread);
    assert!(config.elements[0].name.is_none());
    assert!(!config.elements[1].spread);
    assert!(!config.elements[1].named_spread);
}

#[test]
fn rejects_a_named_element_before_a_named_product_spread() {
    let source = "let value = (name: ...=other)\n";
    let error = parse(source).expect_err("a named element before a spread should be rejected");
    assert!(error.message.contains("cannot be named"));
}

#[test]
fn parses_mutable_patterns_and_assignment_items_losslessly() {
    let source = concat!(
        "let mut value = 1\n",
        "let (mut left, right) = (2, 3)\n",
        "def update = (parameter: I32) => { let mut parameter = parameter; parameter = 4; parameter }\n",
        "value = left\n",
    );
    let module = parse(source).expect("mutable bindings and assignments should parse");
    assert_eq!(module.text(), source);
    let Item::Binding(value) = unmodified_item(&module.items[0]) else {
        panic!("expected mutable binding");
    };
    assert!(value.mutable);
    let Item::PatternBinding(pair) = unmodified_item(&module.items[1]) else {
        panic!("expected pattern binding");
    };
    let Pattern::Product(pattern) = &pair.pattern else {
        panic!("expected product pattern");
    };
    assert!(matches!(&pattern.elements[0], Pattern::Binding(binding) if binding.mutable));
    assert!(matches!(
        unmodified_item(&module.items[3]),
        Item::Assignment(_)
    ));
    assert!(parse("extern \"c\" { mut value: I32 }\n").is_err());
    let parameter = parse("def update = (mut parameter: I32) => { parameter = 4 }\n")
        .expect("a direct parameter binding may declare mutation permission");
    let Item::Binding(update) = unmodified_item(&parameter.items[0]) else {
        panic!("expected function binding");
    };
    let Some(Expression::Function(function)) = &update.value else {
        panic!("expected function expression");
    };
    let Pattern::Product(parameters) = &function.pattern else {
        panic!("expected product parameter");
    };
    assert!(matches!(&parameters.elements[0], Pattern::Binding(binding) if binding.mutable));
    assert!(parse("def bad = ((mut nested: I32, other: I32), last: I32) => nested\n").is_err());
}

#[test]
fn parses_per_name_mut_pattern_forms_losslessly() {
    let source = concat!(
        "let (mut alpha, mut beta) = (5, 6)\n",
        "def update = (parameter: I32) => { let mut parameter = parameter; parameter = 7; parameter }\n",
        "match update 0 { Box (mut inner) => inner, _ => 0 }\n",
    );
    let module = parse(source).expect("mut pattern forms should parse");
    assert_eq!(module.text(), source);

    let Item::PatternBinding(pair) = unmodified_item(&module.items[0]) else {
        panic!("expected per-name pattern binding");
    };
    let Pattern::Product(pattern) = &pair.pattern else {
        panic!("expected product pattern");
    };
    assert!(pattern.elements.iter().all(|element| matches!(
        element,
        Pattern::Binding(binding) if binding.mutable
    )));

    let Item::Binding(update) = unmodified_item(&module.items[1]) else {
        panic!("expected function binding");
    };
    let Some(Expression::Function(function)) = &update.value else {
        panic!("expected function value");
    };
    let Pattern::Product(parameters) = &function.pattern else {
        panic!("expected product pattern");
    };
    assert!(matches!(&parameters.elements[0], Pattern::Binding(binding) if !binding.mutable));

    // `var` is no longer a keyword; the whole-pattern propagation it used to
    // provide over a destructuring `let` has no `mut` equivalent.
    assert!(parse("let mut (a, b) = pair\n").is_err());
    assert!(parse("let (mut Box inner, extra) = pair\n").is_err());
}

#[test]
fn parses_loop_break_and_continue_losslessly() {
    let source = concat!(
        "def choose = () => loop {\n",
        "  loop { break }\n",
        "  break 42\n",
        "  continue;\n",
        "}\n",
    );
    let module = parse(source).expect("loop control should parse");
    assert_eq!(module.text(), source);
    let Item::Binding(binding) = unmodified_item(&module.items[0]) else {
        panic!("expected function binding");
    };
    let Some(Expression::Function(function)) = &binding.value else {
        panic!("expected function expression");
    };
    let Expression::Loop(loop_) = function.body.as_ref() else {
        panic!("expected loop expression");
    };
    assert!(matches!(
        loop_.body.items[0],
        Item::Expression(Expression::Loop(_))
    ));
    assert!(matches!(
        loop_.body.items[1],
        Item::Break(ref break_) if break_.value.is_some()
    ));
    assert!(matches!(loop_.body.items[2], Item::Continue(_)));
    assert!(
        module
            .syntax
            .tokens()
            .iter()
            .any(|token| token.kind == TokenKind::Loop)
    );
    assert!(
        module
            .syntax
            .tokens()
            .iter()
            .any(|token| token.kind == TokenKind::Break)
    );
    assert!(
        module
            .syntax
            .tokens()
            .iter()
            .any(|token| token.kind == TokenKind::Continue)
    );
}

#[test]
fn uses_newline_as_the_unit_break_boundary() {
    let module = parse("def value = () => loop { break\n42 }\n")
        .expect("newline should terminate a unit break");
    let Item::Binding(binding) = unmodified_item(&module.items[0]) else {
        panic!("expected binding");
    };
    let Some(Expression::Function(function)) = &binding.value else {
        panic!("expected function");
    };
    let Expression::Loop(loop_) = function.body.as_ref() else {
        panic!("expected loop");
    };
    assert!(matches!(
        loop_.body.items[0],
        Item::Break(ref break_) if break_.value.is_none()
    ));
    assert!(matches!(loop_.body.items[1], Item::Expression(_)));
    assert!(parse("def invalid = () => loop { continue 42 }\n").is_err());
}

#[test]
fn parses_const_bindings_losslessly_at_top_level_and_in_blocks() {
    let source = concat!(
        "const x: I32 = 1 + 3\n",
        "def wrapper = () => {\n",
        "  const y = x + 1\n",
        "  y\n",
        "}\n",
    );
    let module = parse(source).expect("const bindings should parse");
    assert_eq!(module.syntax.text(), source);

    let Item::Binding(x) = unmodified_item(&module.items[0]) else {
        panic!("expected const binding");
    };
    assert_eq!(x.kind, BindingKind::Const);
    assert_eq!(x.name, "x");
    assert!(x.value.is_some());

    let Item::Binding(wrapper) = unmodified_item(&module.items[1]) else {
        panic!("expected wrapper binding");
    };
    let Some(Expression::Function(function)) = &wrapper.value else {
        panic!("expected wrapper function");
    };
    let Expression::Block(block) = function.body.as_ref() else {
        panic!("expected block body");
    };
    let Item::Binding(y) = &block.items[0] else {
        panic!("expected local const binding");
    };
    assert_eq!(y.kind, BindingKind::Const);
}

#[test]
fn rejects_malformed_const_bindings() {
    assert!(parse("const x: I32\n").is_err());
    assert!(parse("const mut x = 1\n").is_err());
    assert!(parse("const x<T> = 1\n").is_err());
}

#[test]
fn reserves_package_while_allowing_package_qualified_paths() {
    let source = "use package.utils.add\nlet value: package.models.Value = package.utils.add 1\n";
    let module = parse(source).expect("package-qualified paths should parse");
    assert_eq!(module.syntax.text(), source);
    assert!(
        module
            .syntax
            .tokens()
            .iter()
            .any(|token| token.kind == TokenKind::Package)
    );
    assert!(parse("let package = 1\n").is_err());
}

#[test]
fn negative_implementations_accept_effect_parameters() {
    let module = parse("impl<T, effect E> !Copy Coroutine{E}<T> {}\n")
        .expect("negative implementations can quantify effect rows");
    let Item::TraitImplementation(implementation) = &module.items[0] else {
        panic!("expected trait implementation");
    };
    assert!(implementation.negative);
    assert!(
        matches!(&implementation.type_parameters[1], staple_syntax::TypeParameterPattern::Effect(binding) if binding.name == "E")
    );
    assert!(parse("impl<effect E> Trait (Coroutine{E} I32) {}\n").is_err());
}

#[test]
fn parses_parameter_product_type_atoms_and_single_slots() {
    for source in [
        "def f: (I32; I32) -> I32 = (x; y) => x + y\n",
        "def f: <T> (Shared<T>; T) -> ()\n",
        "def f: (mut x: I32; move y: I32;) -> () = (mut x; move y) => ()\n",
        "def f: ((I32, I32); I32) -> I32 = ((a, b); c) => a\n",
        "type Inputs = (...Pair; String)\n",
        "type Add = Callable<(I32; I32), I32>\n",
        "def f: I32 -> I32 = x: I32 => x\n",
        "def f: (mut I32) -> () = (mut x) => ()\n",
        "def f: <A> (A -> ()) -> () = f => ()\n",
        "m [a b]\n",
        "m [one, two]\n",
    ] {
        parse(source).unwrap_or_else(|error| panic!("{source}: {error}"));
    }
}

#[test]
fn rejects_invalid_parameter_product_syntax_with_migration_hints() {
    for (source, hint) in [
        ("def f: I32 * I32 -> I32\n", "`(A; B) -> R`"),
        ("def f = x * y => x\n", "`(a; b) => body`"),
        ("macro f = x * y => x\n", "`(a; b) => body`"),
        (
            "def f: [I32, I32] -> I32\n",
            "parameter products are written `(A; B)`",
        ),
        (
            "def f = [a, b] => a\n",
            "parameter products are written `(a; b)`",
        ),
        (
            "macro f = [a, b] => quote {}\n",
            "parameter products are written `(a; b)`",
        ),
        (
            "type Empty = []\n",
            "parameter products are written `(A; B)`",
        ),
        (
            "def f = [] => ()\n",
            "parameter products are written `(a; b)`",
        ),
        (
            "def f: [x: I32 = 1, I32] -> I32\n",
            "parameter products are written `(A; B)`",
        ),
        (
            "def f: [I32, ...] -> I32\n",
            "parameter products are written `(A; B)`",
        ),
        (
            "def f: mut [I32, I32] -> ()\n",
            "parameter products are written `(A; B)`",
        ),
        ("type Invalid = I32[2]\n", "array types"),
        (
            "def f = [[a, b], c] => a\n",
            "parameter products are written `(a; b)`",
        ),
        (
            "def f = [a, [b, c]] => a\n",
            "parameter products are written `(a; b)`",
        ),
        (
            "def identity<T> = value: T => value\n",
            "belong to the function value",
        ),
        (
            "def keep<A>: (A -> ()) -> () = f => ()\n",
            "belong to the function value",
        ),
    ] {
        let error = parse(source).expect_err("invalid parameter product");
        assert!(error.message.contains(hint), "{source}: {error}");
    }
}

#[test]
fn unspaced_comparisons_are_not_type_arguments() {
    let program = parse("let ok = (a<b, c>a)\n").expect("comparisons parse");
    let text = format!("{program:?}");
    assert!(!text.contains("TypeAscription"), "{text}");
}

#[test]
fn generic_extern_bindings_and_companions_round_trip() {
    let source = concat!(
        "pub extern \"staple-intrinsic\" {\n",
        "  identity: <T> T -> T\n",
        "  clone: <T where Clone T> T -> T\n",
        "  run: <effect E> (() ->{E} ()) ->{E} ()\n",
        "}\n",
        "companion<T where Clone T> Box<T> {\n",
        "  pub extern \"staple-intrinsic\" { first: Box<T> -> T; second: <U> (Box<T>, U) -> T }\n",
        "}\n",
    );
    let module = parse(source).expect("generic extern bindings parse");
    let Item::ExternBlock(block) = &module.items[0] else {
        panic!("extern block")
    };
    assert_eq!(block.bindings[0].all_type_parameters().len(), 1);
    assert_eq!(block.bindings[1].all_trait_bounds().len(), 1);
    assert!(matches!(
        block.bindings[2].all_type_parameters()[0],
        staple_syntax::TypeParameterPattern::Effect(_)
    ));
    let Item::Submodule(companion) = &module.items[1] else {
        panic!("companion")
    };
    let Item::ExternBlock(members) = &companion.module.items[0] else {
        panic!("extern members")
    };
    // The companion header stays on the companion; loading gives each member
    // its own copy.
    assert_eq!(companion.type_parameters.len(), 1);
    assert_eq!(companion.trait_bounds.len(), 1);
    assert_eq!(members.bindings[0].all_type_parameters().len(), 0);
    assert_eq!(members.bindings[1].all_type_parameters().len(), 1);
    assert!(
        members
            .bindings
            .iter()
            .all(|binding| binding.companion_target.is_none())
    );
    let formatted = staple_syntax::format_source(source).expect("format generic externs");
    assert_eq!(staple_syntax::format_source(&formatted).unwrap(), formatted);
    let reparsed = parse(&formatted).unwrap();
    let Item::ExternBlock(block) = &reparsed.items[0] else {
        panic!("extern block")
    };
    assert_eq!(block.bindings[1].all_trait_bounds().len(), 1);
    assert!(parse("extern \"c\" { identity: <T> T -> T }\n").is_ok());
}

#[test]
fn extern_bindings_can_export_individual_members() {
    let source = "extern \"staple-intrinsic\" { private: () -> (); pub public: () -> (); pub(package) package_value: () -> () }\n";
    let module = parse(source).unwrap();
    let Item::ExternBlock(block) = &module.items[0] else {
        panic!("extern block")
    };
    assert_eq!(block.visibility, staple_syntax::Visibility::Private);
    assert_eq!(
        block.bindings[0].visibility,
        staple_syntax::Visibility::Private
    );
    assert_eq!(
        block.bindings[1].visibility,
        staple_syntax::Visibility::Public
    );
    assert_eq!(
        block.bindings[2].visibility,
        staple_syntax::Visibility::Package
    );
    let formatted = staple_syntax::format_source(source).unwrap();
    assert_eq!(staple_syntax::format_source(&formatted).unwrap(), formatted);
}

#[test]
fn parses_call_site_type_arguments_losslessly() {
    let source = "let list = List.new.<I32> ()\nlet f = select.<List<I32>, (I32, String) -> Bool>\nlet answer = identity.<I32> 1 < 2\n";
    let module = parse(source).expect("call-site type arguments should parse");
    assert_eq!(module.syntax.text(), source);
    let Item::Binding(binding) = &module.items[0] else {
        panic!("expected binding")
    };
    let Some(Expression::Call(call)) = &binding.value else {
        panic!("expected call")
    };
    let Expression::TypeApplication(application) = call.callee.as_ref() else {
        panic!("expected type application")
    };
    assert_eq!(application.arguments.len(), 1);
    assert!(matches!(&application.arguments[0], Type::Named(ty) if ty.name == "I32"));
    assert!(
        matches!(application.value.as_ref(), Expression::Access(access) if matches!(&access.accessor, Accessor::Name(name) if name == "new"))
    );
    let formatted = staple_syntax::format_source(source).expect("format explicit arguments");
    assert_eq!(staple_syntax::format_source(&formatted).unwrap(), formatted);
    assert_eq!(parse(&formatted).unwrap().items.len(), 3);
}

#[test]
fn rejects_malformed_call_site_type_arguments() {
    for source in [
        "let x = f.<> ()\n",
        "let x = f.<I32,> ()\n",
        "let x = f.<I32<()>\n",
        "let x = f.<I32, , String> ()\n",
    ] {
        assert!(parse(source).is_err(), "unexpectedly parsed {source}");
    }
}

#[test]
fn forall_annotations_own_parameters_and_constraints() {
    let source = "def run: <T, effect E where ?Sized T, Clone T, T <: I32> (Shared<T>, () ->{E} ()) ->{E} Shared<T> = x => x\nextern \"staple-intrinsic\" { identity: <U> U -> U }\n";
    let module = parse(source).unwrap();
    let Item::Binding(binding) = unmodified_item(&module.items[0]) else {
        panic!("binding")
    };
    let Some(Type::Forall(ty)) = &binding.annotation else {
        panic!("forall annotation")
    };
    assert_eq!(ty.generics.parameters.len(), 2);
    assert!(
        matches!(&ty.generics.parameters[0], staple_syntax::TypeParameterPattern::Binding(p) if p.name == "T")
    );
    assert!(matches!(
        ty.generics.sized_relaxations.as_slice(),
        [relaxation] if relaxation.parameter.name == "T"
    ));
    assert!(
        matches!(&ty.generics.parameters[1], staple_syntax::TypeParameterPattern::Effect(p) if p.name == "E")
    );
    assert_eq!(ty.generics.trait_bounds.len(), 1);
    assert_eq!(ty.generics.subtype_bounds.len(), 1);
    assert_eq!(
        ty.generics.syntax.text().trim(),
        "<T, effect E where ?Sized T, Clone T, T <: I32>"
    );
    assert!(matches!(binding.annotation_body(), Some(Type::Function(_))));
    assert!(binding.companion_generics.is_none());
    let rendered = ty.generics.to_string();
    assert_eq!(rendered, "<T, effect E where ?Sized T, Clone T, T <: I32>");
    parse(&format!(
        "def run: {}\n",
        binding.annotation.as_ref().unwrap()
    ))
    .unwrap();
    let Item::ExternBlock(block) = &module.items[1] else {
        panic!("extern")
    };
    assert!(
        matches!(&block.bindings[0].annotation, Some(Type::Forall(ty)) if ty.generics.parameters[0].names() == ["U"])
    );
}

#[test]
fn companion_headers_stay_on_the_companion() {
    let source = "companion<T where Clone T> Box<T> { def first: <U> (Box<T>, U) -> T = x => x; def second: Box<T> -> T = x => x }\n";
    let module = parse(source).unwrap();
    let Item::Submodule(companion) = &module.items[0] else {
        panic!("companion")
    };
    assert_eq!(companion.type_parameters[0].names(), ["T"]);
    assert_eq!(companion.trait_bounds.len(), 1);
    assert_eq!(
        companion.generics_syntax.as_ref().unwrap().text().trim(),
        "<T where Clone T>"
    );
    assert_eq!(
        companion.companion_target.as_ref().unwrap().to_string(),
        "Box<T>"
    );
    let Item::Binding(first) = &companion.module.items[0] else {
        panic!("first")
    };
    let Item::Binding(second) = &companion.module.items[1] else {
        panic!("second")
    };
    assert_eq!(first.generics().unwrap().parameters[0].names(), ["U"]);
    assert!(second.generics().is_none());
    assert!(first.companion_generics.is_none() && second.companion_generics.is_none());
}

#[test]
fn forall_parses_in_nested_type_positions_and_display_round_trips() {
    for source in [
        "def f: (<T> move T -> T) -> I32\n",
        "def f: I32 -> (<T> T -> T)\n",
        "def f: (a: <T> T -> T, b: I32)\n",
        "def f: Box<<T> T -> T>\n",
        "def f: ((<T> T -> T) ^ 2)\n",
        "def f: (<T> T -> T) | I32\n",
    ] {
        let module = parse(source).unwrap_or_else(|e| panic!("{source}: {e:?}"));
        let Item::Binding(binding) = &module.items[0] else {
            panic!("binding")
        };
        let annotation = binding.annotation.as_ref().unwrap().to_string();
        let reparsed = parse(&format!("def f: {annotation}\n")).unwrap();
        let Item::Binding(binding) = &reparsed.items[0] else {
            panic!("binding")
        };
        assert_eq!(binding.annotation.as_ref().unwrap().to_string(), annotation);
    }
    let module = parse("def f: (a: <T> T -> T, b: I32)\n").unwrap();
    let Item::Binding(binding) = &module.items[0] else {
        panic!("binding")
    };
    let Some(Type::Product(product)) = &binding.annotation else {
        panic!("product")
    };
    assert_eq!(product.elements.len(), 2);
    assert!(
        matches!(&product.elements[0].ty, Type::Forall(ty) if matches!(ty.body.as_ref(), Type::Function(_)))
    );
}

#[test]
fn forall_does_not_change_expression_or_explicit_argument_parsing() {
    for source in [
        "let value = I32 :: 1\n",
        "let value = f.<I32> 1\n",
        "let value = f.<(<T> T -> T)>\n",
        "let value = (<T> T -> T) :: x\n",
    ] {
        parse(source).unwrap_or_else(|e| panic!("{source}: {e:?}"));
    }
    assert!(parse("let value = f.<<T> T -> T>\n").is_err());
    parse("let identity: <T> T -> T = x => x\n").unwrap();
    {
        let keyword = "const";
        let error = parse(&format!("{keyword} identity: <T> T -> T = x => x\n")).unwrap_err();
        assert_eq!(
            error.message,
            "compile-time parameters are only allowed on `def` bindings"
        );
    }
}

#[test]
fn forall_is_rejected_in_conversion_targets() {
    for source in [
        "let x = value as (<T> T -> T)\n",
        "let x = value as Box<<T> T -> T>\n",
    ] {
        let error = parse(source).unwrap_err();
        assert_eq!(
            error.message,
            "generic function types are not allowed in `as` targets"
        );
    }
}

#[test]
fn forall_annotations_are_storage_types_only_on_ordinary_lets() {
    for prefix in ["let", "let mut"] {
        let module = parse(&format!("{prefix} id: <T> move T -> T = move x => x\n")).unwrap();
        let staple_syntax::Item::Binding(binding) = &module.items[0] else {
            panic!("binding")
        };
        assert!(!binding.is_generic());
        assert!(matches!(
            binding.annotation_body(),
            Some(staple_syntax::Type::Forall(_))
        ));
    }
    let error = parse("let signal id: <T> move T -> T = move x => x\n").unwrap_err();
    assert_eq!(
        error.message,
        "generic function types are not supported in signal bindings"
    );
}

#[test]
fn pipe_stages_group_calls_and_bind_below_binary_operators() {
    let source = "value |> method_a 1 |> method_b 2\n";
    let module = parse(source).unwrap();
    assert_eq!(module.text(), source);
    fn unique_ids(
        expression: &Expression,
        ids: &mut std::collections::HashSet<staple_syntax::SyntaxId>,
    ) {
        assert!(
            ids.insert(expression.syntax().id),
            "duplicate expression syntax ID"
        );
        match expression {
            Expression::Call(call) => {
                unique_ids(&call.callee, ids);
                unique_ids(&call.argument, ids);
            }
            Expression::Access(access) => unique_ids(&access.value, ids),
            Expression::Pipe(pipe) => {
                unique_ids(&pipe.receiver, ids);
                unique_ids(&pipe.stage, ids);
            }
            Expression::Product(product) => {
                for element in &product.elements {
                    unique_ids(&element.value, ids);
                }
            }
            _ => {}
        }
    }
    let Item::Expression(expression) = &module.items[0] else {
        panic!()
    };
    unique_ids(expression, &mut std::collections::HashSet::new());
    // Pipes are recorded as written: the outer stage's receiver is the inner
    // pipe, and each stage is the method call exactly as it appears.
    let Expression::Pipe(second) = expression else {
        panic!("expected a pipe, got {expression:?}")
    };
    assert_eq!(second.operator_syntax.text().trim(), "|>");
    assert_eq!(second.stage.syntax().text().trim(), "method_b 2");
    let Expression::Call(second_stage) = second.stage.as_ref() else {
        panic!()
    };
    assert!(
        matches!(second_stage.callee.as_ref(), Expression::Name(name) if name.name == "method_b")
    );
    let Expression::Pipe(first) = second.receiver.as_ref() else {
        panic!()
    };
    assert!(matches!(first.receiver.as_ref(), Expression::Name(name) if name.name == "value"));
    assert_eq!(first.stage.syntax().text().trim(), "method_a 1");
    assert_eq!(first.stage_arguments().len(), 1);
    for source in [
        "a + b |> method\n",
        "a || b |> method\n",
        "value |> (method 1) |> Trait.other 2\n",
        "value|>method (1 + 2)\n",
        "value |> method.<I32> 1\n",
    ] {
        assert!(parse(source).is_ok(), "{source}");
    }
    for source in [
        "value^method\n",
        "value |> 1\n",
        "value |> method 1 + 2\n",
        "value |>\n",
        "value |>\nmethod\n",
    ] {
        assert!(parse(source).is_err(), "{source}");
    }
}

#[test]
fn parses_slotted_types_with_comma_groups_and_names() {
    let source = "let p: (a: I32; b: I32, c: I32; d: I32;) = (1; 2, 3; 4)\n";
    let module = parse(source).unwrap();
    assert_eq!(module.syntax.text(), source);
    let Item::Binding(binding) = &module.items[0] else {
        panic!("expected binding")
    };
    let Some(Type::Product(product)) = &binding.annotation else {
        panic!("expected product")
    };
    assert!(product.slotted);
    assert_eq!(product.elements.len(), 3);
    assert_eq!(product.elements[0].name.as_deref(), Some("a"));
    assert_eq!(product.elements[1].name, None);
    assert_eq!(product.elements[2].name.as_deref(), Some("d"));
    let Type::Product(group) = &product.elements[1].ty else {
        panic!("expected comma group")
    };
    assert!(!group.slotted);
    assert_eq!(group.elements.len(), 2);
    assert_eq!(group.elements[0].name.as_deref(), Some("b"));
    assert_eq!(group.elements[1].name.as_deref(), Some("c"));
    assert_eq!(group.syntax.text().trim(), "b: I32, c: I32");
    assert_eq!(
        binding.annotation.as_ref().unwrap().to_string(),
        "(a: I32; (b: I32, c: I32); d: I32)"
    );

    let module = parse("let p: (a: I32; pair: (b: I32, c: I32); d: I32) = p\n").unwrap();
    let Item::Binding(binding) = &module.items[0] else {
        panic!("expected binding")
    };
    let Some(Type::Product(product)) = &binding.annotation else {
        panic!("expected product")
    };
    assert_eq!(product.elements[1].name.as_deref(), Some("pair"));
}

#[test]
fn parses_slotted_values_and_patterns_as_nested_products() {
    let module = parse("let (a; b, c; d) = (1; 2, 3; 4)\n").unwrap();
    let Item::PatternBinding(binding) = &module.items[0] else {
        panic!("expected binding")
    };
    let Pattern::Product(pattern) = &binding.pattern else {
        panic!("expected pattern")
    };
    assert!(pattern.slotted);
    assert_eq!(pattern.elements.len(), 3);
    let Pattern::Product(group) = &pattern.elements[1] else {
        panic!("expected comma group")
    };
    assert!(!group.slotted);
    assert_eq!(group.elements.len(), 2);
    assert_eq!(group.syntax.text().trim(), "b, c");
    assert!(matches!(binding.pattern.ty(), Type::Product(p) if p.slotted));
    let Expression::Product(product) = &binding.value else {
        panic!("expected value")
    };
    assert!(product.slotted);
    assert_eq!(product.elements.len(), 3);
    let Expression::Product(group) = &product.elements[1].value else {
        panic!("expected comma group")
    };
    assert!(!group.slotted);
    assert_eq!(group.elements.len(), 2);
    assert_eq!(group.syntax.text().trim(), "2, 3");
}

#[test]
fn preserves_singleton_slots_and_nested_slotted_products() {
    let module = parse("let p: (I32;) = (1;)\nlet q: (I32; (I32; I32)) = q\n").unwrap();
    let Item::Binding(binding) = &module.items[0] else {
        panic!("expected binding")
    };
    assert!(
        matches!(&binding.annotation, Some(Type::Product(p)) if p.slotted && p.elements.len() == 1)
    );
    assert!(
        matches!(&binding.value, Some(Expression::Product(p)) if p.slotted && p.elements.len() == 1)
    );
    assert_eq!(binding.annotation.as_ref().unwrap().to_string(), "(I32;)");
    let Item::Binding(binding) = &module.items[1] else {
        panic!("expected binding")
    };
    let Some(Type::Product(product)) = &binding.annotation else {
        panic!("expected product")
    };
    assert!(matches!(&product.elements[1].ty, Type::Product(p) if p.slotted));
    let module = parse("let unit = ()\n").unwrap();
    let Item::Binding(binding) = &module.items[0] else {
        panic!("expected binding")
    };
    assert!(
        matches!(&binding.value, Some(Expression::Product(p)) if !p.slotted && p.elements.is_empty())
    );
}

#[test]
fn parses_slotted_function_patterns_and_slot_markers() {
    let module =
        parse("def f: (mut I32; move I32) -> I32 = (mut x; move y) => x\ndef one = (x;) => x\n")
            .unwrap();
    let Item::Binding(binding) = &module.items[0] else {
        panic!("expected binding")
    };
    let Some(Type::Function(ty)) = &binding.annotation else {
        panic!("expected function type")
    };
    assert_eq!(ty.mutations().len(), 1);
    assert_eq!(ty.moves().len(), 1);
    let Some(Expression::Function(f)) = &binding.value else {
        panic!("expected function")
    };
    assert!(matches!(&f.pattern, Pattern::Product(p) if p.slotted));
    let Item::Binding(binding) = &module.items[1] else {
        panic!("expected binding")
    };
    let Some(Expression::Function(f)) = &binding.value else {
        panic!("expected function")
    };
    assert!(matches!(&f.pattern, Pattern::Product(p) if p.slotted && p.elements.len() == 1));
    assert!(parse("let p: (mut I32; I32) = p\n").is_err());
    assert!(parse("let p: (I32; ...) = p\n").is_err());
    assert!(parse("def f: mut (I32; I32) -> I32 = (x; y) => x\n").is_err());
    assert!(parse("def f: (x: I32 = 1; I32) -> I32 = (x; y) => x\n").is_err());
}

#[test]
fn parses_atomic_call_spreads_and_preserves_them_in_pipelines() {
    let module = parse("f 1 ...(g x) 4\np |> f ...q\n").unwrap();
    let Item::Expression(Expression::Call(last)) = &module.items[0] else {
        panic!("expected call")
    };
    assert!(!last.spread);
    let Expression::Call(spread) = last.callee.as_ref() else {
        panic!("expected spread call")
    };
    assert!(spread.spread);
    assert!(
        matches!(spread.argument.as_ref(), Expression::Product(p) if !p.slotted && p.elements.len() == 1)
    );
    let Expression::Call(first) = spread.callee.as_ref() else {
        panic!("expected first call")
    };
    assert!(!first.spread);
    let Item::Expression(Expression::Pipe(pipe)) = &module.items[1] else {
        panic!("expected pipeline")
    };
    let Expression::Call(stage) = pipe.stage.as_ref() else {
        panic!("expected stage call")
    };
    assert!(stage.spread);
    let module = parse("f ...g x\n").unwrap();
    let Item::Expression(Expression::Call(last)) = &module.items[0] else {
        panic!("expected call")
    };
    assert!(!last.spread);
    assert!(
        matches!(last.callee.as_ref(), Expression::Call(c) if c.spread && matches!(c.argument.as_ref(), Expression::Name(_)))
    );
    for source in [
        "f ...=p\n",
        "f ...\n",
        "let p = (1;; 2)\n",
        "let p: (; I32)\n",
        "let (x;; y) = p\n",
    ] {
        assert!(parse(source).is_err(), "accepted invalid syntax: {source}");
    }
}

fn try_operand_text(expression: &Expression) -> Option<String> {
    let Expression::Try(try_) = expression else {
        return None;
    };
    Some(try_.operand.syntax().text().trim().to_owned())
}

fn parsed_expression(source: &str) -> Expression {
    let root = parse(&format!("def f = () => {source}\n")).expect("source should parse");
    let Item::Binding(binding) = unmodified_item(&root.items[0]) else {
        panic!("expected binding");
    };
    let Some(Expression::Function(function)) = &binding.value else {
        panic!("expected function");
    };
    function.body.as_ref().clone()
}

#[test]
fn postfix_try_applies_to_the_whole_call_on_its_left() {
    assert_eq!(
        try_operand_text(&parsed_expression("read path ?")).as_deref(),
        Some("read path")
    );
    assert_eq!(
        try_operand_text(&parsed_expression("await fetch url ?")).as_deref(),
        Some("await fetch url")
    );
    // Each `|>` stage is a call, so `?` applies to the pipeline so far.
    let Expression::Try(outer) = parsed_expression("x |> parse ? |> validate ?") else {
        panic!("expected a trailing `?`");
    };
    assert!(outer.operand.syntax().text().contains("validate"));
    // Binary operators bind looser than `?`.
    let Expression::Binary(binary) = parsed_expression("a + f x ? * 2") else {
        panic!("expected a binary expression");
    };
    let Expression::Binary(product) = binary.right.as_ref() else {
        panic!("expected a product");
    };
    assert_eq!(try_operand_text(&product.left).as_deref(), Some("f x"));
    // A prefix operator applies to the function being called.
    assert_eq!(
        try_operand_text(&parsed_expression("-f x ?")).as_deref(),
        Some("-f x")
    );
    // `?` can stack and be followed by access.
    let Expression::Try(stacked) = parsed_expression("f x ? ?") else {
        panic!("expected stacked `?`");
    };
    assert!(matches!(stacked.operand.as_ref(), Expression::Try(_)));
    let Expression::Access(access) = parsed_expression("load path ?.port") else {
        panic!("expected access after `?`");
    };
    assert!(matches!(access.value.as_ref(), Expression::Try(_)));
}

#[test]
fn postfix_try_ends_the_application_on_its_left() {
    for source in [
        "def f = () => g x ? y\n",
        "def f = () => {\n    g x\n    ?\n}\n",
    ] {
        assert!(parse(source).is_err(), "accepted invalid syntax: {source}");
    }
    assert!(parse("def f = () => g (x ?) y\n").is_ok());
    assert!(parse("def f = () => (g x ?) y\n").is_ok());
}

#[test]
fn propagating_bindings_accept_any_spacing_after_let_and_reject_let_bang() {
    for source in [
        "def f = () => { let ?Ok(x) = e; x }\n",
        "def f = () => { let? Ok(x) = e; x }\n",
        "def f = () => { let ? Ok(x) = e; x }\n",
    ] {
        assert!(parse(source).is_ok(), "rejected: {source}");
    }
    let error = parse("def f = () => { let! Ok(x) = e; x }\n").unwrap_err();
    assert!(error.to_string().contains("`let!` was removed"), "{error}");
}

#[test]
fn formats_prefix_and_postfix_question_marks() {
    for (source, expected) in [
        ("let? Ok(x)=e\n", "let ?Ok(x) = e\n"),
        ("let ? Ok(x)=e\n", "let ?Ok(x) = e\n"),
        ("let a = f x?\n", "let a = f x ?\n"),
        ("let a = x |> f? |> g?\n", "let a = x |> f ? |> g ?\n"),
        ("let a = load p?.port\n", "let a = load p ?.port\n"),
        ("let a = (f x?, g y?)\n", "let a = (f x ?, g y ?)\n"),
        (
            "def f: <T where ? Sized T> T -> T = <T where ? Sized T> x => x\n",
            "def f: <T where ?Sized T> T -> T = <T where ?Sized T> x => x\n",
        ),
    ] {
        let formatted = staple_syntax::format_source(source).unwrap();
        assert_eq!(formatted, expected);
        assert_eq!(staple_syntax::format_source(&formatted).unwrap(), formatted);
    }
}

#[test]
fn formats_slotted_products_and_call_spreads_idempotently() {
    for source in [
        "def add:(I32;I32)->I32=(x;y)=>x+y\nadd ...(1;2)\n",
        "let p = (1; 2, 3; 4;)\nlet (a; b,c;d) = p\n",
        "let p: (...Inputs; String) = p\nlet p = (...q;)\n",
        "let p = (\n // first slot\n 1;\n // second slot\n 2;\n)\n",
    ] {
        let formatted = staple_syntax::format_source(source).unwrap();
        assert!(!formatted.contains("< "));
        assert_eq!(staple_syntax::format_source(&formatted).unwrap(), formatted);
        assert_eq!(
            staple_syntax::lex(source)
                .into_iter()
                .filter(|t| !t.kind.is_trivia())
                .map(|t| (t.kind, t.text))
                .collect::<Vec<_>>(),
            staple_syntax::lex(&formatted)
                .into_iter()
                .filter(|t| !t.kind.is_trivia())
                .map(|t| (t.kind, t.text))
                .collect::<Vec<_>>()
        );
    }
}

#[test]
fn parses_function_value_effect_lower_bounds() {
    let source = concat!(
        "def empty = () =>{} ()\n",
        "def resourceful = () =>{IO, mut Clock, state.read} { () }\n",
        "def nested = () =>{IO} () =>{state.write} ()\n",
        "def generic: <effect E> (() ->{E} ()) ->{E} () = callback =>{E} callback ()\n",
        "def spaced = () => { () }\n",
        "def commented = () => /* block */ { () }\n",
    );
    let module = parse(source).unwrap();
    assert_eq!(module.syntax.text(), source);
    let function = |index| {
        let Item::Binding(binding) = &module.items[index] else {
            panic!("binding")
        };
        let Some(Expression::Function(function)) = &binding.value else {
            panic!("function")
        };
        function
    };
    assert!(function(0).effect_lower_bound.as_ref().unwrap().is_empty());
    let effects = function(1).effect_lower_bound.as_ref().unwrap();
    assert_eq!(effects.resources.len(), 2);
    assert!(effects.resources[1].mutable);
    assert_eq!(effects.state, [staple_syntax::StateEffect::Read]);
    let Expression::Function(inner) = function(2).body.as_ref() else {
        panic!("nested function")
    };
    assert_eq!(
        inner.effect_lower_bound.as_ref().unwrap().state,
        [staple_syntax::StateEffect::Write]
    );
    assert_eq!(
        function(3)
            .effect_lower_bound
            .as_ref()
            .unwrap()
            .resources
            .len(),
        1
    );
    for index in [4, 5] {
        assert!(function(index).effect_lower_bound.is_none());
        assert!(matches!(
            function(index).body.as_ref(),
            Expression::Block(_)
        ));
    }
    for invalid in [
        "def f = () =>{}",
        "def f = () =>{IO}",
        "def f = () =>{state.bad} ()",
        "def f = () =>{IO ()",
    ] {
        assert!(parse(invalid).is_err(), "{invalid}");
    }
}

#[test]
fn function_type_effect_sets_require_arrow_adjacency() {
    for separator in [" ", "\n", "/* comment */", " /* comment */ "] {
        let source = format!("def f: () ->{separator}{{IO}} () = () => ()\n");
        let error = parse(&source).unwrap_err();
        assert!(
            error.message.contains("immediately follow `->`"),
            "{error:?}"
        );
    }
    assert!(parse("def f: () ->{IO} () = () => ()\n").is_ok());
    assert!(parse("def f: () -> () = () => ()\n").is_ok());
    assert!(parse("def f: () ->\n () = () => ()\n").is_ok());
}

#[test]
fn function_value_compile_time_parameters() {
    for source in [
        "def identity = <T> move x: T => T :: x",
        "def copy = <T where Copy T> x: T => x",
        "def apply = <effect E> f: (() ->{E} ()) =>{E} f ()",
        "def first = <T, U> x: T => y: U => T :: x",
    ] {
        let parsed = staple_syntax::parse(source).unwrap();
        assert_eq!(parsed.syntax.text(), source);
        let formatted = staple_syntax::format_source(source).unwrap();
        assert!(!formatted.contains("< "));
        assert_eq!(staple_syntax::format_source(&formatted).unwrap(), formatted);
    }
    let error = staple_syntax::parse("def bad = x => <T> y: T => y").unwrap_err();
    assert!(error.message.contains("outermost function value"));
}

#[test]
fn parenthesized_nominal_patterns_take_type_annotations() {
    let source = concat!(
        "def first = ((Box inner): Box<I32>; index: USize) => inner\n",
        "def moved = move (Box inner): Box<String> => inner\n",
        "def inner = (Box inner: I32) => inner\n",
        "let (Box local): Box<I32> = Box 7\n",
    );
    let module = staple_syntax::parse(source).unwrap();
    assert_eq!(module.syntax.text(), source);
    let function = |index: usize| {
        let Item::Binding(binding) = &module.items[index] else {
            panic!("binding")
        };
        let Some(Expression::Function(function)) = &binding.value else {
            panic!("function")
        };
        function.pattern.clone()
    };
    // The parentheses stay in the tree, carrying the annotation; desugaring
    // moves it onto the nominal pattern.
    let Pattern::Product(product) = function(0) else {
        panic!("slotted product")
    };
    let Pattern::Product(first) = &product.elements[0] else {
        panic!("annotated parenthesized slot: {:?}", product.elements[0])
    };
    assert_eq!(first.annotation.as_ref().unwrap().to_string(), "Box<I32>");
    assert!(
        matches!(first.elements.as_slice(), [Pattern::Nominal(nominal)] if nominal.annotation.is_none())
    );
    let Pattern::Product(moved) = function(1) else {
        panic!("annotated parenthesized parameter")
    };
    assert!(moved.moved);
    assert_eq!(
        moved.annotation.as_ref().unwrap().to_string(),
        "Box<String>"
    );
    // Without parentheses the annotation still belongs to the inner binding.
    let Pattern::Product(grouped) = function(2) else {
        panic!("grouped nominal")
    };
    let Pattern::Nominal(inner) = &grouped.elements[0] else {
        panic!("nominal")
    };
    assert!(inner.annotation.is_none());
    assert!(
        matches!(inner.argument.as_ref(), Pattern::Binding(binding) if binding.ty.to_string() == "I32")
    );
    let formatted = staple_syntax::format_source(source).unwrap();
    assert_eq!(formatted, source);
    for invalid in [
        "def f = (x): I32 => x",
        "def f = ((Box a), (Box b)): Box I32 => a",
        "def f = ((Box a),): Box I32 => a",
        "def f = ((Box a); index: USize): Box I32 => a",
        "let (x): I32 = 1",
    ] {
        let error = staple_syntax::parse(invalid).unwrap_err();
        assert!(
            error.message.contains("can be annotated"),
            "{invalid}: {error:?}"
        );
    }
    // `mut` modifies only bindings, so a whole annotated nominal cannot be `mut`.
    assert!(staple_syntax::parse("def f = mut (Box a): Box I32 => a").is_err());
}

#[test]
fn companion_members_wrapped_in_modifiers_keep_companion_context() {
    let source = "companion<T> Box<T> {\n    /// Documented.\n    @track_caller\n    pub def first = (b: Box<T>) => b\n}\n";
    let module = parse(source).expect("modified companion member should parse");
    let Item::Submodule(companion) = &module.items[0] else {
        panic!("companion")
    };
    let Item::Modified(modified) = &companion.module.items[0] else {
        panic!("expected a modified member")
    };
    let Item::Binding(binding) = modified.item.as_ref() else {
        panic!("expected a binding")
    };
    assert!(binding.companion_target.is_none());
    assert!(binding.companion_generics.is_none());
}

#[test]
fn marks_parser_supplied_nodes_as_implied() {
    let module = parse("def f = (x, _, y: I32) => x\nlet ns.Unit = value\n").unwrap();
    let Item::Binding(binding) = &module.items[0] else {
        panic!("binding")
    };
    let Some(Expression::Function(function)) = &binding.value else {
        panic!("function")
    };
    let Pattern::Product(parameters) = &function.pattern else {
        panic!("product")
    };
    let [
        Pattern::Binding(x),
        Pattern::Wildcard(wildcard),
        Pattern::Binding(y),
    ] = parameters.elements.as_slice()
    else {
        panic!("parameters")
    };
    assert!(matches!(&x.ty, Type::Inferred(ty) if ty.syntax.implied));
    assert!(matches!(&wildcard.ty, Type::Inferred(ty) if ty.syntax.implied));
    assert!(!y.ty.syntax().implied);
    assert!(!parameters.syntax.implied);

    let explicit = parse("def g = (x: _) => x\n").unwrap();
    let Item::Binding(binding) = &explicit.items[0] else {
        panic!("binding")
    };
    let Some(Expression::Function(function)) = &binding.value else {
        panic!("function")
    };
    let Pattern::Product(parameters) = &function.pattern else {
        panic!("product")
    };
    let [Pattern::Binding(x)] = parameters.elements.as_slice() else {
        panic!("parameter")
    };
    assert!(matches!(&x.ty, Type::Inferred(ty) if !ty.syntax.implied));

    let Item::PatternBinding(binding) = &module.items[1] else {
        panic!("pattern binding")
    };
    let Pattern::Nominal(unit) = &binding.pattern else {
        panic!("nominal")
    };
    assert!(
        matches!(unit.argument.as_ref(), Pattern::Product(argument) if argument.syntax.implied)
    );
}

#[test]
fn reserves_resource_and_with_as_keywords() {
    assert!(parse("let resource = 1\n").is_err());
    assert!(parse("let with = 1\n").is_err());
    assert!(parse("def f = (with: I32) => with\n").is_err());
    let source = "def read: () ->{Clock} Clock = () => resource Clock\n";
    let module = parse(source).expect("a type annotation stops before a resource expression");
    assert_eq!(module.syntax.text(), source);
}

#[test]
fn indented_lines_continue_the_current_statement() {
    let source = concat!(
        "let total = 1\n",
        "    + 2\n",
        "    + 3\n",
        "let call = f a\n",
        "    b\n",
        "let piped = value\n",
        "    |> show\n",
        "let block = {\n",
        "    1\n",
        "}\n",
        "    + 2\n",
        "def body = () => {\n",
        "    let a = g\n",
        "        x\n",
        "    a\n",
        "}\n",
        "def same_line = () => { let a = 1\n",
        "                        a }\n",
        "trait Show T {\n",
        "    show: T\n",
        "        -> String\n",
        "    debug: T -> String\n",
        "}\n",
        "let separate = f\n",
        "b\n",
    );
    let module = parse(source).expect("indented continuations should parse");
    assert_eq!(module.syntax.text(), source);
    assert_eq!(module.items.len(), 9);
    let value = |index: usize| {
        let Item::Binding(binding) = &module.items[index] else {
            panic!("expected binding {index}")
        };
        binding.value.as_ref().expect("binding value")
    };
    let Expression::Binary(total) = value(0) else {
        panic!("expected a binary continuation")
    };
    assert!(matches!(total.left.as_ref(), Expression::Binary(_)));
    let Expression::Call(call) = value(1) else {
        panic!("expected a call continuation")
    };
    assert!(matches!(call.callee.as_ref(), Expression::Call(_)));
    assert!(!matches!(value(2), Expression::Name(_)));
    let Expression::Binary(block) = value(3) else {
        panic!("a continuation after a block returns to the outer statement")
    };
    assert!(matches!(block.left.as_ref(), Expression::Block(_)));
    for index in [4, 5] {
        let Expression::Function(function) = value(index) else {
            panic!("expected function {index}")
        };
        let Expression::Block(body) = function.body.as_ref() else {
            panic!("expected block body {index}")
        };
        assert_eq!(
            body.items.len(),
            2,
            "block statements stay separate in {index}"
        );
    }
    let Item::TraitDeclaration(show) = &module.items[6] else {
        panic!("expected trait")
    };
    assert_eq!(show.members.len(), 2);
    assert!(matches!(value(7), Expression::Name(_)));
    assert!(matches!(
        &module.items[8],
        Item::Expression(Expression::Name(_))
    ));
}

#[test]
fn rejects_tab_indentation_where_it_decides_continuation() {
    let error = parse("let total = 1\n\t+ 2\n").expect_err("a tab-indented continuation");
    assert!(error.message.contains("tabs"), "{}", error.message);
    assert_eq!(error.location.line, 2);
    let error =
        parse("def f = () => {\n\tlet a = g\n\ta\n}\n").expect_err("tab-indented statements");
    assert!(error.message.contains("tabs"), "{}", error.message);
    assert!(parse("let a = \"\tquoted\"\n\n").is_ok());
}

#[test]
fn an_indented_postfix_question_continues_the_statement() {
    let source = "let value = lookup key\n    ?\n";
    let module = parse(source).expect("an indented `?` should continue the statement");
    let Item::Binding(binding) = &module.items[0] else {
        panic!("expected binding")
    };
    assert!(matches!(binding.value, Some(Expression::Try(_))));
    assert!(parse("let value = lookup key\n?\n").is_err());
}

/// The tokens between the delimiters of the initializer in `let x = <open>...<close>`,
/// as the fragment a prefix parse starts from.
fn delimited_fragment(source: &str, skip: usize) -> staple_syntax::Syntax {
    let module = parse(source).expect("source should parse");
    let Item::Binding(binding) = &module.items[0] else {
        panic!("expected a binding");
    };
    let mut syntax = binding.value.as_ref().expect("a value").syntax().clone();
    let tokens = syntax.tokens();
    let open = tokens
        .iter()
        .position(|token| !token.kind.is_trivia())
        .expect("an opening delimiter");
    let close = tokens
        .iter()
        .rposition(|token| !token.kind.is_trivia())
        .expect("a closing delimiter");
    let start = syntax.token_range.start;
    syntax.token_range = start + open + 1 + skip..start + close;
    syntax
}

/// The rendered source covered by the first `consumed` tokens of `syntax`.
fn consumed_text(syntax: &staple_syntax::Syntax, consumed: usize) -> String {
    syntax.tokens()[..consumed]
        .iter()
        .map(|token| token.text.as_str())
        .collect()
}

#[test]
fn prefix_parses_stop_where_the_grammar_stops() {
    let mut ids = 1_000_000;

    let syntax = delimited_fragment("let x = (a + b, c)\n", 0);
    let (expression, consumed) = parse_expression_prefix(&syntax, &mut ids).unwrap();
    assert!(matches!(expression, Expression::Binary(_)));
    assert_eq!(consumed_text(&syntax, consumed), "a + b");

    // A closing delimiter ends the prefix just as a comma does.
    let syntax = delimited_fragment("let x = {f (a) b}\n", 0);
    let (_, consumed) = parse_expression_prefix(&syntax, &mut ids).unwrap();
    assert_eq!(consumed_text(&syntax, consumed), "f (a) b");

    let syntax = delimited_fragment("let x = (I32, Bool)\n", 0);
    let (ty, consumed) = parse_type_prefix(&syntax, &mut ids).unwrap();
    assert!(matches!(ty, Type::Named(_)));
    assert_eq!(consumed_text(&syntax, consumed), "I32");

    let syntax = delimited_fragment("let x = (Some value, other)\n", 0);
    let (pattern, consumed) = parse_pattern_prefix(&syntax, &mut ids).unwrap();
    assert!(matches!(pattern, Pattern::Nominal(_)));
    assert_eq!(consumed_text(&syntax, consumed), "Some value");

    let syntax = delimited_fragment("let x = {let first = 1\n    let second = 2\n}\n", 0);
    let (item, consumed) = parse_item_prefix(&syntax, &mut ids).unwrap();
    assert!(matches!(item, Item::Binding(_)));
    assert_eq!(consumed_text(&syntax, consumed).trim_end(), "let first = 1");

    let syntax = delimited_fragment("let x = {@doc(\"one\")\n    let y = 1\n}\n", 0);
    let (modifier, consumed) = parse_modifier_prefix(&syntax, &mut ids).unwrap();
    assert_eq!(modifier.name, "doc");
    assert_eq!(consumed_text(&syntax, consumed), "@doc(\"one\")");

    let syntax = delimited_fragment("let x = (wrap I32, rest)\n", 0);
    let (body, consumed) = parse_type_body_prefix(&syntax, &mut ids).unwrap();
    assert_eq!(body.kind, TypeBodyKind::Wrapper);
    assert_eq!(consumed_text(&syntax, consumed), "wrap I32");
}

#[test]
fn a_fragment_of_only_a_doc_comment_is_a_doc_modifier() {
    // A doc comment is trivia, so a fragment holding one has no tokens to
    // read; it is still a modifier, and its line break stays with it.
    let mut ids = 1_000_000;
    let syntax = delimited_fragment("let x = (\n/// One line.\n//// Not a doc.\n)\n", 0);
    let (modifier, consumed) = parse_modifier_prefix(&syntax, &mut ids).unwrap();
    assert_eq!(modifier.name, "doc");
    assert_eq!(modifier.doc.as_deref(), Some(" One line."));
    assert_eq!(consumed_text(&syntax, consumed), "\n/// One line.\n");

    let syntax = delimited_fragment("let x = (\n//// Not a doc.\n)\n", 0);
    assert!(parse_modifier_prefix(&syntax, &mut ids).is_err());
}

#[test]
fn prefix_parsed_blocks_end_statements_at_line_breaks() {
    // A macro argument fragment starts without the source file's statement
    // context; a block inside it still ends a statement at a line break.
    let mut ids = 1_000_000;
    let syntax = delimited_fragment("let x = ({\n    f a\n    g b\n}, rest)\n", 0);
    let (expression, _) = parse_expression_prefix(&syntax, &mut ids).unwrap();
    let Expression::Block(block) = expression else {
        panic!("expected a block");
    };
    assert_eq!(block.items.len(), 2);
}

#[test]
fn prefix_parses_reject_input_that_does_not_start_the_construct() {
    let mut ids = 1_000_000;
    let syntax = delimited_fragment("let x = (b, a)\n", 1);
    assert!(parse_expression_prefix(&syntax, &mut ids).is_err());
    let syntax = delimited_fragment("let x = ()\n", 0);
    assert!(parse_expression_prefix(&syntax, &mut ids).is_err());
}

#[test]
fn parses_associated_type_equality_constraints() {
    let source = "def join = <L, R where Iterator.Item L == Iterator.Item R, Iterator L, Iterator R> (move l: L; move r: R) => l\n";
    let module = parse(source).expect("associated equality should parse");
    assert_eq!(module.syntax.text(), source);
    let Item::Binding(binding) = &module.items[0] else {
        panic!("binding")
    };
    let generics = binding.generics().unwrap();
    assert_eq!(generics.trait_bounds.len(), 2);
    assert_eq!(generics.equality_bounds.len(), 1);
    assert_eq!(
        generics.equality_bounds[0].left.to_string(),
        "Iterator.Item L"
    );
    assert_eq!(
        generics.equality_bounds[0].right.to_string(),
        "Iterator.Item R"
    );
    assert!(
        generics
            .to_string()
            .contains("Iterator.Item L == Iterator.Item R")
    );
    let formatted = staple_syntax::format_source(source).unwrap();
    assert!(formatted.contains("Iterator.Item L == Iterator.Item R"));
    assert_eq!(staple_syntax::format_source(&formatted).unwrap(), formatted);
}

#[test]
fn parses_equalities_in_every_where_clause() {
    for source in [
        "type Box<T where Iterator T, Iterator.Item T == I32> wrap T",
        "trait Ints T where Iterator T, Iterator.Item T == I32 { get: T -> I32 }",
        "trait Source T { type Iter where Iterator Iter, Iterator.Item Iter == I32; get: T -> Iter }",
        "impl<T where Iterator T, Iterator.Item T == I32> Ints Box<T> { get = x => 0 }",
        "companion<T where Iterator T, Iterator.Item T == I32> Box<T> { def get = x => 0 }",
        "def get: <T where Iterator T, Iterator.Item T == I32> T -> I32 = x => 0",
        "def get = <T where Iterator T, Iterator.Item T == (I32 -> I32)> x: T => 0",
    ] {
        parse(source).unwrap_or_else(|error| panic!("{source}: {error:?}"));
    }
    assert!(
        parse("def f = <T where Iterator T, Iterator.Item T == I32 == String> x: T => x").is_err()
    );
}

#[test]
fn parses_the_documented_type_declaration_forms() {
    let source = concat!(
        "pub type Singleton\n",
        "pub type Hidden opaque\n",
        "pub type Implicit<T> from pub T\n",
        "pub type Explicit<T> wrap pub T\n",
        "pub type Transparent<T> = T\n",
        "type Defaulted<A, B = A where A <: String> = (A, B)\n",
        "type Effectful{E}<T> wrap (value: T)\n",
    );
    let root = parse(source).expect("documented declaration forms should parse");
    assert_eq!(root.text(), source);
    let kinds = root
        .items
        .iter()
        .map(|item| match item {
            Item::TypeDeclaration(declaration) => (
                declaration.type_parameters.len(),
                declaration.body.as_ref().map(|body| body.kind),
            ),
            _ => panic!("expected type declaration"),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        kinds,
        [
            (0, None),
            (0, Some(TypeBodyKind::Opaque)),
            (1, Some(TypeBodyKind::From)),
            (1, Some(TypeBodyKind::Wrapper)),
            (1, Some(TypeBodyKind::Alias)),
            (2, Some(TypeBodyKind::Alias)),
            (2, Some(TypeBodyKind::Wrapper)),
        ]
    );
    let Item::TypeDeclaration(implicit) = &root.items[2] else {
        unreachable!()
    };
    assert_eq!(implicit.representation_visibility(), Visibility::Public);
    let Item::TypeDeclaration(defaulted) = &root.items[5] else {
        unreachable!()
    };
    assert_eq!(defaulted.default_bounds.len(), 1);
    assert_eq!(defaulted.subtype_bounds.len(), 1);
}

#[test]
fn rejects_removed_type_declaration_forms() {
    for (source, hint) in [
        ("type Box T = wrap T\n", "expected `<` for type parameters"),
        ("type Box<T> = wrap T\n", "without `=`"),
        ("type Box<T> = pub from T\n", "without `=`"),
        ("type Number = alias I32\n", "`alias` was removed"),
        ("type Hidden = opaque\n", "without `=`"),
        ("type Pair<(A, B)> = (A, B)\n", "product type parameters"),
        (
            "type Box<T>\n",
            "singleton types cannot have compile-time parameters",
        ),
    ] {
        let error = parse(source).expect_err("removed form should be rejected");
        assert!(error.message.contains(hint), "{source}: {error}");
    }
}

#[test]
fn bracketed_type_applications_nest_and_stay_atomic_in_trait_arguments() {
    let module = parse("def f: Result<Option<I32>, (String, I32)> -> I32 = x => 1\n").unwrap();
    let Item::Binding(binding) = &module.items[0] else {
        panic!("binding")
    };
    assert_eq!(
        binding.annotation.as_ref().unwrap().to_string(),
        "Result<Option<I32>, (String, I32)> -> I32"
    );

    // Traits stay juxtaposed; a bracketed type is a single trait argument.
    let module = parse("impl Convert Option<I32> String { convert = x => \"\" }\n").unwrap();
    let Item::TraitImplementation(implementation) = &module.items[0] else {
        panic!("implementation")
    };
    assert_eq!(implementation.arguments.len(), 2);
    assert_eq!(implementation.arguments[0].to_string(), "Option<I32>");
}

#[test]
fn a_function_body_error_is_not_masked_by_a_generic_parameter_annotation() {
    let source = "def f = (value: Result<I32, String>) => I32 :: {\n    value |>\n    0\n}\n";
    let error = parse(source).expect_err("the pipe stage is incomplete");
    assert_eq!(error.location.line, 3, "{error}");
}

#[test]
fn declaration_parameter_nodes_share_the_type_header_grammar() {
    let source = "type Example<T = Map<I32, String>, U = T where U <: T> wrap U\n";
    let module = parse(source).unwrap();
    let Item::TypeDeclaration(declaration) = &module.items[0] else {
        panic!("type declaration");
    };
    let mut header = declaration.syntax.clone();
    header.token_range.start += header
        .tokens()
        .iter()
        .position(|token| token.text == "<")
        .unwrap();
    let (parameters, consumed) =
        staple_syntax::parse_type_parameters_prefix(&header, &mut 0).unwrap();
    assert_eq!(parameters.parameters.len(), 2);
    assert_eq!(parameters.parameters[0].pattern.names(), ["T"]);
    assert_eq!(
        parameters.parameters[0]
            .default
            .as_ref()
            .unwrap()
            .to_string(),
        "Map<I32, String>"
    );
    assert_eq!(
        parameters.parameters[1]
            .default
            .as_ref()
            .unwrap()
            .to_string(),
        "T"
    );
    assert_eq!(
        parameters
            .bounds
            .tokens()
            .iter()
            .map(|t| t.text.as_str())
            .collect::<String>()
            .trim(),
        "where U <: T"
    );
    assert_eq!(
        header.tokens()[consumed..]
            .iter()
            .find(|t| !t.kind.is_trivia())
            .unwrap()
            .text,
        "wrap"
    );
    let (parameter, _) =
        staple_syntax::parse_type_parameter_prefix(&parameters.parameters[0].syntax, &mut 0)
            .unwrap();
    assert_eq!(
        parameter.default.unwrap().to_string(),
        parameters.parameters[0]
            .default
            .as_ref()
            .unwrap()
            .to_string()
    );
}

#[test]
fn angle_macro_headers_do_not_change_comparisons() {
    for source in [
        "typegroup Generic<T> { Value wrap T, }\n",
        "pub typegroup Generic<T, E> { Left wrap T, Right wrap E, }\n",
        "let result = inspect<T = I32>\n",
        "let comparison = 1<2\n",
        "let comparison = 1 < 2 > 0\n",
        "let comparison = f 1<2\n",
        "typegroup Defaults<T = (List<Result<I32, String>>, I32)> { Value wrap T, }\n",
        "first<Result<I32, String>, List<String>>\n",
    ] {
        assert_eq!(
            parse(source)
                .unwrap_or_else(|error| panic!("{source}: {error}"))
                .text(),
            source
        );
        staple_syntax::format_source(source)
            .unwrap_or_else(|error| panic!("formatting {source}: {error}"));
    }
}

#[test]
fn parses_named_function_resources() {
    let module = parse("def f = () =>{mut logger: Logger, clock: Clock, IO} logger\n").unwrap();
    let Item::Binding(binding) = &module.items[0] else {
        panic!("binding")
    };
    let Some(Expression::Function(function)) = &binding.value else {
        panic!("function")
    };
    let resources = &function.effect_lower_bound.as_ref().unwrap().resources;
    assert!(resources[0].mutable);
    assert_eq!(resources[0].binding.as_ref().unwrap().name, "logger");
    assert_eq!(resources[1].binding.as_ref().unwrap().name, "clock");
    assert!(resources[2].binding.is_none());
    assert_eq!(resources[0].to_string(), "mut logger: Logger");
    for source in [
        "def f: () ->{logger: Logger} () = () => ()\n",
        "def f: Coroutine{logger: Logger}<()> = ()\n",
        "def f = () =>{logger:} ()\n",
    ] {
        assert!(parse(source).is_err(), "{source}");
    }
}

#[test]
fn parses_resource_dependencies_before_every_type_body_form() {
    let source = concat!(
        "type Logger wrap ()\n",
        "type Plain with {Logger}\n",
        "type Generic<T where Clone T> with {Logger, mut T} = T\n",
        "type Handler{E} with {Logger} = () ->{E} ()\n",
        "type Alias with {Logger} = Logger\n",
        "type Wrapped with {Logger} wrap ()\n",
        "type Derived with {Logger} from I32\n",
        "type Opaque with {Logger} opaque\n",
        "type Empty with {} wrap ()\n",
    );
    let module = parse(source).expect("resource dependency clauses should parse");
    assert_eq!(module.syntax.text(), source);
    let declarations = module
        .items
        .iter()
        .filter_map(|item| match item {
            Item::TypeDeclaration(declaration) => Some(declaration),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(declarations.len(), 9);
    for declaration in declarations.iter().skip(1) {
        assert!(
            declaration.resource_dependencies.is_some(),
            "{} should keep its clause",
            declaration.name
        );
    }
    let plain = &declarations[1].resource_dependencies.as_ref().unwrap();
    assert_eq!(plain.resources.len(), 1);
    assert!(!plain.resources[0].mutable);
    assert!(matches!(&plain.resources[0].value_type, Type::Named(named) if named.name == "Logger"));
    let generic = &declarations[2].resource_dependencies.as_ref().unwrap();
    assert_eq!(generic.resources.len(), 2);
    assert!(generic.resources[1].mutable);
    assert!(matches!(&generic.resources[1].value_type, Type::Named(named) if named.name == "T"));
    assert_eq!(declarations[3].kind(), TypeDeclarationKind::Alias);
    assert_eq!(declarations[4].kind(), TypeDeclarationKind::Alias);
    assert_eq!(declarations[5].kind(), TypeDeclarationKind::Wrapper);
    assert_eq!(declarations[6].kind(), TypeDeclarationKind::From);
    assert_eq!(declarations[7].kind(), TypeDeclarationKind::Opaque);
    assert_eq!(declarations[8].kind(), TypeDeclarationKind::Wrapper);
    assert!(
        declarations[8]
            .resource_dependencies
            .as_ref()
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        declarations[3].type_parameters.as_slice(),
        [staple_syntax::TypeParameterPattern::Effect(binding)] if binding.name == "E"
    ));
}

#[test]
fn rejects_doc_comments_on_extern_blocks() {
    for source in [
        "/// docs\npub extern \"c\" {}\n",
        "/// docs\npub(package) extern \"c\" {}\n",
    ] {
        assert!(parse(source).is_err(), "{source}");
    }
}

#[test]
fn parses_macro_modifier_vocabulary() {
    let source = "macro emit modifiers (@traced, @all(Separated<Modifier, Comma>),): (MacroCallMetadata; Expr) -> Item = (_; _) => value\n";
    let module = parse(source).unwrap();
    let Item::MacroDeclaration(declaration) = &module.items[0] else {
        panic!("expected macro");
    };
    let entries = declaration.modifier_vocabulary.as_ref().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].name, "traced");
    assert!(entries[0].argument.is_none());
    assert_eq!(
        entries[1].argument.as_ref().unwrap().syntax().text(),
        "Separated<Modifier, Comma>"
    );
    assert_eq!(module.syntax.text(), source);
    assert!(parse("macro @emit modifiers (@traced): Item -> Item = item => item").is_err());
    assert!(
        parse("macro emit modifiers (@traced, @traced): Expr -> Expr = value => value").is_err()
    );
}

#[test]
fn ellipsis_after_a_splice_begins_an_ordinary_spread() {
    for operand in ["$b", "pair"] {
        let root = parse(&format!(
            "macro spread = a => quote {{ f $a ...{operand} }}\n"
        ))
        .unwrap();
        let Item::MacroDeclaration(declaration) = &root.items[0] else {
            panic!("macro")
        };
        let Some(Expression::Function(function)) = &declaration.value else {
            panic!("function")
        };
        let Expression::Quote(quote) = function.body.as_ref() else {
            panic!("quote")
        };
        let staple_syntax::QuoteTemplate::Expression(expression) = &quote.template else {
            panic!("expression")
        };
        let Expression::Call(call) = expression.as_ref() else {
            panic!("spread call")
        };
        assert!(call.spread);
        let Expression::Call(callee) = call.callee.as_ref() else {
            panic!("first call")
        };
        assert!(matches!(callee.argument.as_ref(), Expression::Splice(value) if value.name == "a"));
    }
    let root = parse("macro incomplete = a => quote { $a... }\n").unwrap();
    let Item::MacroDeclaration(declaration) = &root.items[0] else {
        panic!("macro")
    };
    let Some(Expression::Function(function)) = &declaration.value else {
        panic!("function")
    };
    let Expression::Quote(quote) = function.body.as_ref() else {
        panic!("quote")
    };
    assert!(matches!(quote.template, staple_syntax::QuoteTemplate::Raw));
    let error = staple_syntax::parse_expression_template_fragment(&quote.contents, &mut 1000)
        .expect_err("a spread needs an operand");
    assert!(error.message.contains("expression"), "{error:?}");
}

#[test]
fn parses_rest_elements_at_the_end_of_product_patterns() {
    for (source, slotted) in [
        ("let (head, ...tail) = value\n", false),
        ("let (a, b, ..._,) = value\n", false),
        ("let (head; ...tail) = value\n", true),
    ] {
        let module = parse(source).expect("a rest element should parse");
        assert_eq!(module.syntax.text(), source);
        let Item::PatternBinding(binding) = &module.items[0] else {
            panic!("expected a pattern binding: {source}")
        };
        let Pattern::Product(product) = &binding.pattern else {
            panic!("expected a product pattern: {source}")
        };
        assert!(product.rest, "{source}");
        assert_eq!(product.slotted, slotted, "{source}");
        assert!(
            matches!(
                product.elements.last(),
                Some(Pattern::Binding(_) | Pattern::Wildcard(_))
            ),
            "{source}"
        );
    }
}

#[test]
fn parses_moved_rest_patterns() {
    // A plain product is moved as a whole; a slotted one slot by slot, the
    // rest's slot included.
    for (source, whole, last_moved) in [
        ("def f = move (head, ...tail) => head\n", true, false),
        ("def f = (move head; ...move tail) => head\n", false, true),
    ] {
        let root = parse(source).expect("a moved rest pattern should parse");
        let Item::Binding(binding) = unmodified_item(&root.items[0]) else {
            panic!("expected function binding: {source}");
        };
        let Some(Expression::Function(function)) = &binding.value else {
            panic!("expected function expression: {source}");
        };
        let Pattern::Product(product) = &function.pattern else {
            panic!("expected a product pattern: {source}");
        };
        assert!(product.rest, "{source}");
        assert_eq!(product.moved, whole, "{source}");
        let (_, Some(rest)) = product.split_rest() else {
            panic!("expected a rest element: {source}");
        };
        let rest_moved = match rest {
            Pattern::Binding(binding) => binding.moved,
            Pattern::Product(slot) => {
                matches!(slot.elements.as_slice(), [Pattern::Binding(binding)] if binding.moved)
            }
            _ => false,
        };
        assert_eq!(rest_moved, last_moved, "{source}");
    }
}

#[test]
fn rejects_misplaced_rest_elements() {
    for (source, message) in [
        ("let (...tail) = value\n", "must follow another element"),
        (
            "let (a, ...tail, b) = value\n",
            "must end a product pattern",
        ),
        ("let (a, ...(b, c)) = value\n", "must be a name or `_`"),
        ("let (a; b, ...tail) = value\n", "slot of its own"),
        (
            "def f = mut (a, ...tail) => a\n",
            "cannot be marked `mut` as a whole",
        ),
    ] {
        let error = parse(source).expect_err("a misplaced rest element should be rejected");
        assert!(
            error.message.contains(message),
            "{source}: {}",
            error.message
        );
    }
}
