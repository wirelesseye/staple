//! Hygiene: renaming the bindings a macro introduces so they cannot capture
//! or be captured by the caller's names, and freshening generated syntax with
//! new ids and the expansion's mark.
use super::*;

impl MacroExpander {
    fn freshen_syntax(&mut self, syntax: &mut Syntax, module: ModuleId, mark: u64) {
        let annotation_namespace = syntax.id.0 >> (usize::BITS - 2);
        syntax.id = if annotation_namespace != 0 && syntax.id != SyntaxId::COMPILER {
            // Generated annotation wrappers have a third namespace. A separate
            // cursor also handles nested wrappers after an empty parameter splice.
            let id = SyntaxId(usize::MAX - 1 - self.next_annotation_id);
            self.next_annotation_id += 1;
            id
        } else {
            self.fresh_id()
        };
        if let Some(anchor) = &self.anchor_span
            && matches!(syntax.span, Span::User { source: None, .. })
        {
            syntax.span = anchor.clone();
        }
        if self.token_hygiene {
            // A node written in a quotation resolves where it was written,
            // and one spliced in from a caller keeps the caller's context.
            let hygiene = syntax
                .tokens()
                .iter()
                .find(|token| !token.kind.is_trivia())
                .and_then(|token| token.hygiene);
            if let Some((module, mark)) = hygiene {
                *syntax = syntax.clone().generated(module, mark);
            }
            return;
        }
        *syntax = syntax.clone().generated(module.0, mark);
    }

    /// Freshens syntax reparsed from spliced tokens, each node taking the
    /// hygiene its tokens recorded.
    pub(super) fn freshen_by_tokens(
        &mut self,
        value: &mut SyntaxValue,
        module: ModuleId,
        mark: u64,
    ) {
        let previous = std::mem::replace(&mut self.token_hygiene, true);
        match value {
            SyntaxValue::Ident(_) | SyntaxValue::Call(_) | SyntaxValue::Unstructured(_) => {
                if let Some(mut expression) = value.to_expression() {
                    self.freshen_expression(&mut expression, module, mark);
                    *value = SyntaxValue::from_expression(expression);
                }
            }
            SyntaxValue::Type(ty) => freshen_type(self, ty, module, mark),
            SyntaxValue::Pattern(pattern) => freshen_pattern(self, pattern, module, mark),
            SyntaxValue::Item(item) => freshen_item(self, item, module, mark),
            SyntaxValue::Items(items) => {
                for item in items {
                    freshen_item(self, item, module, mark);
                }
            }
            _ => {}
        }
        self.token_hygiene = previous;
    }

    pub(super) fn freshen_expression(
        &mut self,
        expression: &mut Expression,
        module: ModuleId,
        mark: u64,
    ) {
        self.freshen_syntax(expression_syntax_mut(expression), module, mark);
        // A generated reference that lies outside the outermost invocation
        // reports that invocation as its caller location, like `std.source`.
        if matches!(
            expression,
            Expression::Name(_) | Expression::Access(_) | Expression::TypeApplication(_)
        ) && let Some(root) = &self.root_invocation_span
        {
            let syntax = expression_syntax_mut(expression);
            if !span_contains(root, &syntax.span) {
                self.caller_location_spans.insert(syntax.id, root.clone());
            }
        }
        match expression {
            Expression::Function(function) => {
                if let Some(generics) = &mut function.generics {
                    freshen_generics(self, generics, module, mark);
                }
                freshen_pattern(self, &mut function.pattern, module, mark);
                if let Some(effects) = &mut function.effect_lower_bound {
                    self.freshen_syntax(&mut effects.syntax, module, mark);
                    for resource in &mut effects.resources {
                        self.freshen_syntax(&mut resource.syntax, module, mark);
                        if let Some(binding) = &mut resource.binding {
                            self.freshen_syntax(&mut binding.syntax, module, mark);
                        }
                        freshen_type(self, &mut resource.value_type, module, mark);
                    }
                }
                self.freshen_expression(&mut function.body, module, mark);
            }
            Expression::TypeApplication(application) => {
                self.freshen_expression(&mut application.value, module, mark);
                for argument in &mut application.arguments {
                    freshen_type(self, argument, module, mark);
                }
            }
            Expression::TypeAscription(ascription) => {
                self.freshen_expression(&mut ascription.value, module, mark);
                freshen_type(self, &mut ascription.ty, module, mark);
            }
            Expression::Match(match_) => {
                self.freshen_expression(&mut match_.subject, module, mark);
                for arm in &mut match_.arms {
                    self.freshen_syntax(&mut arm.syntax, module, mark);
                    freshen_pattern(self, &mut arm.pattern, module, mark);
                    self.freshen_expression(&mut arm.body, module, mark);
                }
            }
            Expression::Loop(loop_) => {
                self.freshen_syntax(&mut loop_.body.syntax, module, mark);
                for item in &mut loop_.body.items {
                    freshen_item(self, item, module, mark);
                }
            }
            Expression::Coro(coro) => {
                self.freshen_syntax(&mut coro.body.syntax, module, mark);
                for item in &mut coro.body.items {
                    freshen_item(self, item, module, mark);
                }
            }
            Expression::Await(await_) => {
                self.freshen_expression(&mut await_.operand, module, mark);
            }
            Expression::Try(try_) => {
                self.freshen_syntax(&mut try_.operator_syntax, module, mark);
                self.freshen_expression(&mut try_.operand, module, mark);
            }
            Expression::Conversion(conversion) => {
                self.freshen_syntax(&mut conversion.operator_syntax, module, mark);
                self.freshen_expression(&mut conversion.value, module, mark);
                freshen_type(self, &mut conversion.ty, module, mark);
            }
            Expression::Resource(resource) => {
                freshen_type(self, &mut resource.resource, module, mark);
            }
            Expression::With(with) => {
                freshen_type(self, &mut with.resource, module, mark);
                self.freshen_expression(&mut with.value, module, mark);
                self.freshen_syntax(&mut with.body.syntax, module, mark);
                for item in &mut with.body.items {
                    freshen_item(self, item, module, mark);
                }
            }
            Expression::Block(block) => {
                for item in &mut block.items {
                    freshen_item(self, item, module, mark);
                }
            }
            Expression::Product(product) => {
                for element in &mut product.elements {
                    self.freshen_syntax(&mut element.syntax, module, mark);
                    self.freshen_expression(&mut element.value, module, mark);
                }
            }
            Expression::RepeatedProduct(repeated) => {
                self.freshen_expression(&mut repeated.value, module, mark);
                freshen_type(self, &mut repeated.count, module, mark);
            }
            Expression::Call(call) => {
                self.freshen_expression(&mut call.callee, module, mark);
                self.freshen_expression(&mut call.argument, module, mark);
            }
            Expression::Access(access) => self.freshen_expression(&mut access.value, module, mark),
            Expression::Index(index) => {
                self.freshen_expression(&mut index.value, module, mark);
                self.freshen_expression(&mut index.index, module, mark);
            }
            Expression::Unary(unary) => {
                self.freshen_syntax(&mut unary.operator_syntax, module, mark);
                self.freshen_expression(&mut unary.operand, module, mark);
            }
            Expression::Binary(binary) => {
                self.freshen_syntax(&mut binary.operator_syntax, module, mark);
                self.freshen_expression(&mut binary.left, module, mark);
                self.freshen_expression(&mut binary.right, module, mark);
            }
            Expression::Pipe(pipe) => {
                self.freshen_syntax(&mut pipe.operator_syntax, module, mark);
                self.freshen_expression(&mut pipe.receiver, module, mark);
                self.freshen_expression(&mut pipe.stage, module, mark);
            }
            Expression::Logical(logical) => {
                self.freshen_expression(&mut logical.left, module, mark);
                self.freshen_expression(&mut logical.right, module, mark);
                freshen_type(self, &mut logical.bool_type, module, mark);
            }
            Expression::StringTemplate(template) => {
                for part in &mut template.parts {
                    if let staple_syntax::StringTemplatePart::Interpolation(interpolation) = part {
                        self.freshen_expression(&mut interpolation.expression, module, mark);
                    }
                }
            }
            Expression::SyntaxArgument(_)
            | Expression::VisibilityArgument(_)
            | Expression::Quote(_) => {}
            Expression::Splice(_)
            | Expression::Name(_)
            | Expression::String(_)
            | Expression::CString(_)
            | Expression::Char(_)
            | Expression::Byte(_)
            | Expression::Integer(_)
            | Expression::Float(_) => {}
        }
    }
}

/// Which names a hygiene pass renames, and the mark each takes.
pub(super) enum Marks {
    /// Every name, with one mark: a fragment one expansion wrote.
    All(u64),
    /// Names a quotation of one compiled call wrote, each with its quotation's
    /// mark, which its tokens carry. A name spliced in from the caller keeps
    /// its own, and so does a call that a later pass expands.
    Quoted(HashSet<u64>),
}

impl Marks {
    fn mark(&self, syntax: &Syntax, name: &str) -> Option<u64> {
        match self {
            Marks::All(mark) => Some(*mark),
            Marks::Quoted(marks) => syntax
                .tokens()
                .iter()
                .find(|token| {
                    token.kind == staple_syntax::TokenKind::Identifier && token.text == name
                })
                .and_then(|token| token.hygiene)
                .map(|(_, mark)| mark)
                .filter(|mark| marks.contains(mark)),
        }
    }

    /// The new name of a binder, when this pass renames it.
    fn binder(&self, syntax: &Syntax, name: &str) -> Option<String> {
        self.mark(syntax, name)
            .map(|mark| hygienic_name(name, mark))
    }

    /// Whether a use of `name` refers to the binder renamed to `renamed`.
    fn refers(&self, syntax: &Syntax, name: &str, renamed: &str) -> bool {
        match self {
            Marks::All(_) => true,
            Marks::Quoted(_) => self.binder(syntax, name).as_deref() == Some(renamed),
        }
    }
}

fn rename_binding_pattern(
    binding: &mut staple_syntax::BindingPattern,
    mark: &Marks,
    names: &mut HashMap<String, String>,
) {
    let Some(renamed) = mark.binder(&binding.syntax, &binding.name) else {
        return;
    };
    binding
        .resolution_name
        .get_or_insert_with(|| binding.name.clone());
    names.insert(binding.name.clone(), renamed.clone());
    binding.name = renamed;
}

pub(super) fn alpha_rename_item(item: &mut Item, mark: &Marks) {
    let mut scopes = Vec::new();
    match item {
        Item::Modified(modified) => {
            for modifier in &mut modified.modifiers {
                if let Some(argument) = &mut modifier.argument
                    && let Some(expression) = &mut argument.expression
                {
                    alpha_rename_expression(expression, mark, &mut scopes);
                }
            }
            alpha_rename_item(&mut modified.item, mark);
        }
        Item::VisibilityMacroInvocation(invocation) => {
            for modifier in &mut invocation.modifiers {
                if let Some(argument) = &mut modifier.argument
                    && let Some(expression) = &mut argument.expression
                {
                    alpha_rename_expression(expression, mark, &mut scopes);
                }
            }
            alpha_rename_expression(&mut invocation.expression, mark, &mut scopes);
        }
        Item::VisibilitySplice(splice) => alpha_rename_item(&mut splice.item, mark),
        Item::ItemSplice(_) => {}
        Item::ExternBlock(block) => {
            for binding in &mut block.bindings {
                if let Some(value) = &mut binding.value {
                    alpha_rename_expression(value, mark, &mut scopes);
                }
            }
        }
        Item::TraitDeclaration(declaration) => {
            for member in &mut declaration.members {
                if let Some(default) = &mut member.default {
                    alpha_rename_expression(default, mark, &mut scopes);
                }
            }
        }
        Item::TraitImplementation(implementation) => {
            for member in &mut implementation.members {
                alpha_rename_expression(&mut member.value, mark, &mut scopes);
            }
        }
        item @ (Item::Binding(_)
        | Item::PatternBinding(_)
        | Item::Assignment(_)
        | Item::Return(_)
        | Item::Break(_)
        | Item::Continue(_)
        | Item::Expression(_)) => match item {
            Item::Binding(binding) => {
                if let Some(value) = &mut binding.value {
                    alpha_rename_expression(value, mark, &mut scopes);
                }
            }
            Item::PatternBinding(binding) => {
                alpha_rename_expression(&mut binding.value, mark, &mut scopes)
            }
            Item::Assignment(assignment) => {
                alpha_rename_expression(&mut assignment.target, mark, &mut scopes);
                alpha_rename_expression(&mut assignment.value, mark, &mut scopes);
            }
            Item::Return(return_) => alpha_rename_expression(&mut return_.value, mark, &mut scopes),
            Item::Break(break_) => {
                if let Some(value) = &mut break_.value {
                    alpha_rename_expression(value, mark, &mut scopes);
                }
            }
            Item::Continue(_) => {}
            Item::Expression(expression) => alpha_rename_expression(expression, mark, &mut scopes),
            Item::Submodule(submodule) => {
                for item in &mut submodule.module.items {
                    alpha_rename_item(item, mark);
                }
            }
            Item::TypeDeclaration(_) => {}
            Item::UseDeclaration(_) => {}
            _ => unreachable!("unsupported item reached block hygiene"),
        },
        Item::TypeDeclaration(_) => {}
        Item::Submodule(submodule) => {
            for item in &mut submodule.module.items {
                alpha_rename_item(item, mark);
            }
        }
        Item::UseDeclaration(_) => {}
        Item::MacroDeclaration(_) => {
            unreachable!("unsupported item output must be rejected before hygiene")
        }
    }
}

/// Renames the names a reparsed value binds, by its category.
pub(super) fn alpha_rename_value(value: &mut SyntaxValue, mark: &Marks) {
    match value {
        SyntaxValue::Item(item) => alpha_rename_item(item, mark),
        SyntaxValue::Items(items) => {
            for item in items {
                alpha_rename_item(item, mark);
            }
        }
        SyntaxValue::Ident(_) | SyntaxValue::Call(_) | SyntaxValue::Unstructured(_) => {
            if let Some(mut expression) = value.to_expression() {
                alpha_rename_expression(&mut expression, mark, &mut Vec::new());
                *value = SyntaxValue::from_expression(expression);
            }
        }
        _ => {}
    }
}

fn hygienic_name(name: &str, mark: u64) -> String {
    format!("{name}__macro_{mark}")
}

fn alpha_rename_pattern(pattern: &mut Pattern, mark: &Marks, names: &mut HashMap<String, String>) {
    match pattern {
        Pattern::At(at) => {
            rename_binding_pattern(&mut at.binding, mark, names);
            alpha_rename_pattern(&mut at.pattern, mark, names);
        }
        Pattern::Binding(binding) => rename_binding_pattern(binding, mark, names),
        Pattern::Product(product) => {
            for element in &mut product.elements {
                alpha_rename_pattern(element, mark, names);
            }
        }
        Pattern::Nominal(pattern) => alpha_rename_pattern(&mut pattern.argument, mark, names),
        Pattern::Wildcard(_)
        | Pattern::StringLiteral(_)
        | Pattern::CharLiteral(_)
        | Pattern::Splice(_) => {}
    }
}

pub(super) fn alpha_rename_expression(
    expression: &mut Expression,
    mark: &Marks,
    scopes: &mut Vec<HashMap<String, String>>,
) {
    match expression {
        Expression::Name(name) => {
            if let Some(renamed) = scopes.iter().rev().find_map(|scope| scope.get(&name.name))
                && mark.refers(&name.syntax, &name.name, renamed)
            {
                name.name = renamed.clone();
            }
        }
        Expression::Function(function) => {
            let mut scope = HashMap::new();
            alpha_rename_pattern(&mut function.pattern, mark, &mut scope);
            if let Some(effects) = &mut function.effect_lower_bound {
                for resource in &mut effects.resources {
                    if let Some(binding) = &mut resource.binding
                        && let Some(renamed) = mark.binder(&binding.syntax, &binding.name)
                    {
                        scope.insert(binding.name.clone(), renamed.clone());
                        binding.name = renamed;
                    }
                }
            }
            scopes.push(scope);
            alpha_rename_expression(&mut function.body, mark, scopes);
            scopes.pop();
        }
        Expression::TypeApplication(application) => {
            alpha_rename_expression(&mut application.value, mark, scopes)
        }
        Expression::TypeAscription(ascription) => {
            alpha_rename_expression(&mut ascription.value, mark, scopes)
        }
        Expression::Match(match_) => {
            alpha_rename_expression(&mut match_.subject, mark, scopes);
            for arm in &mut match_.arms {
                let mut scope = HashMap::new();
                alpha_rename_pattern(&mut arm.pattern, mark, &mut scope);
                scopes.push(scope);
                alpha_rename_expression(&mut arm.body, mark, scopes);
                scopes.pop();
            }
        }
        Expression::Loop(loop_) => {
            alpha_rename_block(&mut loop_.body, mark, scopes);
        }
        Expression::Coro(coro) => {
            alpha_rename_block(&mut coro.body, mark, scopes);
        }
        Expression::Await(await_) => {
            alpha_rename_expression(&mut await_.operand, mark, scopes);
        }
        Expression::Try(try_) => {
            alpha_rename_expression(&mut try_.operand, mark, scopes);
        }
        Expression::Conversion(conversion) => {
            alpha_rename_expression(&mut conversion.value, mark, scopes);
        }
        Expression::Resource(_) => {}
        Expression::With(with) => {
            alpha_rename_expression(&mut with.value, mark, scopes);
            alpha_rename_block(&mut with.body, mark, scopes);
        }
        Expression::Block(block) => {
            alpha_rename_block(block, mark, scopes);
        }
        Expression::Product(product) => {
            for element in &mut product.elements {
                alpha_rename_expression(&mut element.value, mark, scopes);
            }
        }
        Expression::RepeatedProduct(repeated) => {
            alpha_rename_expression(&mut repeated.value, mark, scopes);
        }
        Expression::Call(call) => {
            alpha_rename_expression(&mut call.callee, mark, scopes);
            alpha_rename_expression(&mut call.argument, mark, scopes);
        }
        Expression::Access(access) => alpha_rename_expression(&mut access.value, mark, scopes),
        Expression::Index(index) => {
            alpha_rename_expression(&mut index.value, mark, scopes);
            alpha_rename_expression(&mut index.index, mark, scopes);
        }
        Expression::Unary(unary) => {
            alpha_rename_expression(&mut unary.operand, mark, scopes);
        }
        Expression::Binary(binary) => {
            alpha_rename_expression(&mut binary.left, mark, scopes);
            alpha_rename_expression(&mut binary.right, mark, scopes);
        }
        Expression::Pipe(pipe) => {
            alpha_rename_expression(&mut pipe.receiver, mark, scopes);
            for argument in pipe.stage_arguments_mut() {
                alpha_rename_expression(argument, mark, scopes);
            }
        }
        Expression::Logical(logical) => {
            alpha_rename_expression(&mut logical.left, mark, scopes);
            alpha_rename_expression(&mut logical.right, mark, scopes);
        }
        Expression::StringTemplate(template) => {
            for part in &mut template.parts {
                if let staple_syntax::StringTemplatePart::Interpolation(interpolation) = part {
                    alpha_rename_expression(&mut interpolation.expression, mark, scopes);
                }
            }
        }
        Expression::SyntaxArgument(_)
        | Expression::VisibilityArgument(_)
        | Expression::Quote(_)
        | Expression::Splice(_)
        | Expression::String(_)
        | Expression::CString(_)
        | Expression::Char(_)
        | Expression::Byte(_)
        | Expression::Integer(_)
        | Expression::Float(_) => {}
    }
}

fn alpha_rename_block(
    block: &mut BlockExpression,
    mark: &Marks,
    scopes: &mut Vec<HashMap<String, String>>,
) {
    scopes.push(HashMap::new());
    for item in &mut block.items {
        match item {
            Item::Binding(binding) => {
                if let Some(value) = &mut binding.value {
                    alpha_rename_expression(value, mark, scopes);
                }
                if let Some(renamed) = mark.binder(&binding.syntax, &binding.name) {
                    scopes
                        .last_mut()
                        .unwrap()
                        .insert(binding.name.clone(), renamed.clone());
                    binding.name = renamed;
                }
            }
            Item::PatternBinding(binding) => {
                alpha_rename_expression(&mut binding.value, mark, scopes);
                alpha_rename_pattern(&mut binding.pattern, mark, scopes.last_mut().unwrap());
            }
            Item::Assignment(assignment) => {
                alpha_rename_expression(&mut assignment.target, mark, scopes);
                alpha_rename_expression(&mut assignment.value, mark, scopes);
            }
            Item::Return(return_) => alpha_rename_expression(&mut return_.value, mark, scopes),
            Item::Break(break_) => {
                if let Some(value) = &mut break_.value {
                    alpha_rename_expression(value, mark, scopes);
                }
            }
            Item::Continue(_) => {}
            Item::Expression(expression) => alpha_rename_expression(expression, mark, scopes),
            // A submodule's body can never reference the enclosing block's
            // local bindings, so there's nothing here for value-identifier
            // hygiene to rename.
            Item::Submodule(_) => {}
            // Likewise, a type declaration's bounds/underlying type reference
            // type parameters and other types, never value identifiers.
            Item::TypeDeclaration(_) => {}
            // A use declaration's path never references local value
            // bindings this pass tracks either.
            Item::UseDeclaration(_) => {}
            _ => unreachable!("unsupported item reached block hygiene"),
        }
    }
    scopes.pop();
}

fn expression_syntax_mut(expression: &mut Expression) -> &mut Syntax {
    match expression {
        Expression::Function(value) => &mut value.syntax,
        Expression::TypeApplication(value) => &mut value.syntax,
        Expression::TypeAscription(value) => &mut value.syntax,
        Expression::Match(value) => &mut value.syntax,
        Expression::Loop(value) => &mut value.syntax,
        Expression::Coro(value) => &mut value.syntax,
        Expression::Await(value) => &mut value.syntax,
        Expression::Try(value) => &mut value.syntax,
        Expression::Conversion(value) => &mut value.syntax,
        Expression::Resource(value) => &mut value.syntax,
        Expression::With(value) => &mut value.syntax,
        Expression::Block(value) => &mut value.syntax,
        Expression::Product(value) => &mut value.syntax,
        Expression::RepeatedProduct(value) => &mut value.syntax,
        Expression::Call(value) => &mut value.syntax,
        Expression::Access(value) => &mut value.syntax,
        Expression::Index(value) => &mut value.syntax,
        Expression::Unary(value) => &mut value.syntax,
        Expression::Binary(value) => &mut value.syntax,
        Expression::Pipe(value) => &mut value.syntax,
        Expression::Logical(value) => &mut value.syntax,
        Expression::SyntaxArgument(value) => &mut value.syntax,
        Expression::VisibilityArgument(value) => &mut value.syntax,
        Expression::Quote(value) => &mut value.syntax,
        Expression::Splice(value) => &mut value.syntax,
        Expression::Name(value) => &mut value.syntax,
        Expression::Char(value) => &mut value.syntax,
        Expression::Byte(value) => &mut value.syntax,
        Expression::String(value) => &mut value.syntax,
        Expression::StringTemplate(value) => &mut value.syntax,
        Expression::CString(value) => &mut value.syntax,
        Expression::Integer(value) => &mut value.syntax,
        Expression::Float(value) => &mut value.syntax,
    }
}

fn freshen_pattern(
    expander: &mut MacroExpander,
    pattern: &mut Pattern,
    module: ModuleId,
    mark: u64,
) {
    match pattern {
        Pattern::At(at) => {
            expander.freshen_syntax(&mut at.syntax, module, mark);
            expander.freshen_syntax(&mut at.binding.syntax, module, mark);
            freshen_type(expander, &mut at.binding.ty, module, mark);
            freshen_pattern(expander, &mut at.pattern, module, mark);
        }
        Pattern::Binding(binding) => {
            expander.freshen_syntax(&mut binding.syntax, module, mark);
            freshen_type(expander, &mut binding.ty, module, mark);
        }
        Pattern::Wildcard(wildcard) => {
            expander.freshen_syntax(&mut wildcard.syntax, module, mark);
            freshen_type(expander, &mut wildcard.ty, module, mark);
        }
        Pattern::StringLiteral(literal) => {
            expander.freshen_syntax(&mut literal.syntax, module, mark)
        }
        Pattern::CharLiteral(literal) => expander.freshen_syntax(&mut literal.syntax, module, mark),
        Pattern::Product(product) => {
            expander.freshen_syntax(&mut product.syntax, module, mark);
            for element in &mut product.elements {
                freshen_pattern(expander, element, module, mark);
            }
            if let Some(annotation) = &mut product.annotation {
                freshen_type(expander, annotation, module, mark);
            }
        }
        Pattern::Nominal(nominal) => {
            expander.freshen_syntax(&mut nominal.syntax, module, mark);
            if let Some(annotation) = &mut nominal.annotation {
                freshen_type(expander, annotation, module, mark);
            }
            freshen_pattern(expander, &mut nominal.argument, module, mark);
        }
        Pattern::Splice(splice) => expander.freshen_syntax(&mut splice.syntax, module, mark),
    }
}

fn freshen_block_item(expander: &mut MacroExpander, item: &mut Item, module: ModuleId, mark: u64) {
    match item {
        Item::Binding(binding) => freshen_binding(expander, binding, module, mark),
        Item::PatternBinding(binding) => {
            expander.freshen_syntax(&mut binding.syntax, module, mark);
            freshen_pattern(expander, &mut binding.pattern, module, mark);
            expander.freshen_expression(&mut binding.value, module, mark);
        }
        Item::Assignment(assignment) => {
            expander.freshen_syntax(&mut assignment.syntax, module, mark);
            expander.freshen_expression(&mut assignment.target, module, mark);
            expander.freshen_expression(&mut assignment.value, module, mark);
        }
        Item::Return(return_) => {
            expander.freshen_syntax(&mut return_.syntax, module, mark);
            expander.freshen_expression(&mut return_.value, module, mark);
        }
        Item::Break(break_) => {
            expander.freshen_syntax(&mut break_.syntax, module, mark);
            if let Some(value) = &mut break_.value {
                expander.freshen_expression(value, module, mark);
            }
        }
        Item::Continue(continue_) => {
            expander.freshen_syntax(&mut continue_.syntax, module, mark);
        }
        Item::Expression(expression) => expander.freshen_expression(expression, module, mark),
        Item::Submodule(submodule) => {
            expander.freshen_syntax(&mut submodule.syntax, module, mark);
            expander.freshen_syntax(&mut submodule.module.syntax, module, mark);
            if let Some(syntax) = &mut submodule.generics_syntax {
                expander.freshen_syntax(syntax, module, mark);
            }
            for parameter in &mut submodule.type_parameters {
                freshen_type_parameter(expander, parameter, module, mark);
            }
            for bound in &mut submodule.trait_bounds {
                freshen_trait_bound(expander, bound, module, mark);
            }
            for bound in &mut submodule.subtype_bounds {
                freshen_subtype_bound(expander, bound, module, mark);
            }
            for bound in &mut submodule.equality_bounds {
                freshen_equality_bound(expander, bound, module, mark);
            }
            if let Some(target) = &mut submodule.companion_target {
                freshen_type(expander, target, module, mark);
            }
            for item in &mut submodule.module.items {
                freshen_item(expander, item, module, mark);
            }
        }
        Item::TypeDeclaration(declaration) => {
            expander.freshen_syntax(&mut declaration.syntax, module, mark);
            // `name_syntax` is a sibling node, not reachable from `syntax`, so it
            // needs freshening in its own right. Without this, every expansion of
            // a `quote`d `type $name` template reuses the template identifier
            // node's id, and anything keyed on it (trait-impl argument
            // resolution, hover, goto-definition) conflates the declarations.
            expander.freshen_syntax(&mut declaration.name_syntax, module, mark);
            for parameter in &mut declaration.type_parameters {
                freshen_type_parameter(expander, parameter, module, mark);
            }
            for bound in &mut declaration.trait_bounds {
                freshen_trait_bound(expander, bound, module, mark);
            }
            for bound in &mut declaration.subtype_bounds {
                freshen_subtype_bound(expander, bound, module, mark);
            }
            for bound in &mut declaration.equality_bounds {
                freshen_equality_bound(expander, bound, module, mark);
            }
            for bound in &mut declaration.default_bounds {
                freshen_default_bound(expander, bound, module, mark);
            }
            if let Some(underlying) = declaration
                .body
                .as_mut()
                .and_then(|body| body.underlying.as_mut())
            {
                freshen_type(expander, underlying, module, mark);
            }
        }
        Item::UseDeclaration(declaration) => {
            expander.freshen_syntax(&mut declaration.syntax, module, mark);
        }
        _ => unreachable!("unsupported item reached item freshening"),
    }
}

fn freshen_binding(
    expander: &mut MacroExpander,
    binding: &mut Binding,
    module: ModuleId,
    mark: u64,
) {
    expander.freshen_syntax(&mut binding.syntax, module, mark);
    if let Some(generics) = &mut binding.companion_generics {
        freshen_generics(expander, generics, module, mark);
    }
    if let Some(target) = &mut binding.companion_target {
        freshen_type(expander, target, module, mark);
    }
    if let Some(annotation) = &mut binding.annotation {
        freshen_type(expander, annotation, module, mark);
    }
    if let Some(value) = &mut binding.value {
        expander.freshen_expression(value, module, mark);
    }
}

fn freshen_type_parameter(
    expander: &mut MacroExpander,
    parameter: &mut staple_syntax::TypeParameterPattern,
    module: ModuleId,
    mark: u64,
) {
    match parameter {
        staple_syntax::TypeParameterPattern::Binding(binding) => {
            expander.freshen_syntax(&mut binding.syntax, module, mark)
        }
        staple_syntax::TypeParameterPattern::Effect(binding) => {
            expander.freshen_syntax(&mut binding.syntax, module, mark)
        }
        staple_syntax::TypeParameterPattern::Product(product) => {
            expander.freshen_syntax(&mut product.syntax, module, mark);
            for element in &mut product.elements {
                freshen_type_parameter(expander, element, module, mark);
            }
        }
        staple_syntax::TypeParameterPattern::Splice(splice) => {
            expander.freshen_syntax(&mut splice.syntax, module, mark);
        }
    }
}

fn freshen_trait_bound(
    expander: &mut MacroExpander,
    bound: &mut staple_syntax::TraitBound,
    module: ModuleId,
    mark: u64,
) {
    expander.freshen_syntax(&mut bound.syntax, module, mark);
    expander.freshen_syntax(&mut bound.trait_name.syntax, module, mark);
    for argument in &mut bound.arguments {
        freshen_type(expander, argument, module, mark);
    }
}

fn freshen_equality_bound(
    expander: &mut MacroExpander,
    bound: &mut staple_syntax::EqualityBound,
    module: ModuleId,
    mark: u64,
) {
    expander.freshen_syntax(&mut bound.syntax, module, mark);
    freshen_type(expander, &mut bound.left, module, mark);
    freshen_type(expander, &mut bound.right, module, mark);
}

fn freshen_subtype_bound(
    expander: &mut MacroExpander,
    bound: &mut staple_syntax::SubtypeBound,
    module: ModuleId,
    mark: u64,
) {
    expander.freshen_syntax(&mut bound.syntax, module, mark);
    expander.freshen_syntax(&mut bound.parameter.syntax, module, mark);
    freshen_type(expander, &mut bound.supertype, module, mark);
}

fn freshen_default_bound(
    expander: &mut MacroExpander,
    bound: &mut staple_syntax::DefaultTypeBound,
    module: ModuleId,
    mark: u64,
) {
    expander.freshen_syntax(&mut bound.syntax, module, mark);
    expander.freshen_syntax(&mut bound.parameter.syntax, module, mark);
    freshen_type(expander, &mut bound.default, module, mark);
}

pub(super) fn freshen_item(
    expander: &mut MacroExpander,
    item: &mut Item,
    module: ModuleId,
    mark: u64,
) {
    match item {
        Item::Modified(modified) => {
            expander.freshen_syntax(&mut modified.syntax, module, mark);
            for modifier in &mut modified.modifiers {
                expander.freshen_syntax(&mut modifier.syntax, module, mark);
                if let Some(argument) = &mut modifier.argument {
                    expander.freshen_syntax(&mut argument.syntax, module, mark);
                    if let Some(expression) = &mut argument.expression {
                        expander.freshen_expression(expression, module, mark);
                    }
                }
            }
            freshen_item(expander, &mut modified.item, module, mark);
        }
        Item::VisibilityMacroInvocation(invocation) => {
            expander.freshen_syntax(&mut invocation.syntax, module, mark);
            for modifier in &mut invocation.modifiers {
                expander.freshen_syntax(&mut modifier.syntax, module, mark);
                if let Some(argument) = &mut modifier.argument {
                    expander.freshen_syntax(&mut argument.syntax, module, mark);
                    if let Some(expression) = &mut argument.expression {
                        expander.freshen_expression(expression, module, mark);
                    }
                }
            }
            expander.freshen_syntax(&mut invocation.visibility.syntax, module, mark);
            expander.freshen_expression(&mut invocation.expression, module, mark);
        }
        Item::VisibilitySplice(splice) => {
            expander.freshen_syntax(&mut splice.syntax, module, mark);
            freshen_item(expander, &mut splice.item, module, mark);
        }
        Item::ItemSplice(splice) => {
            expander.freshen_syntax(&mut splice.syntax, module, mark);
        }
        Item::ExternBlock(block) => {
            expander.freshen_syntax(&mut block.syntax, module, mark);
            for binding in &mut block.bindings {
                freshen_binding(expander, binding, module, mark);
            }
        }
        Item::TypeDeclaration(declaration) => {
            expander.freshen_syntax(&mut declaration.syntax, module, mark);
            // `name_syntax` is a sibling node, not reachable from `syntax`, so it
            // needs freshening in its own right. Without this, every expansion of
            // a `quote`d `type $name` template reuses the template identifier
            // node's id, and anything keyed on it (trait-impl argument
            // resolution, hover, goto-definition) conflates the declarations.
            expander.freshen_syntax(&mut declaration.name_syntax, module, mark);
            for parameter in &mut declaration.type_parameters {
                freshen_type_parameter(expander, parameter, module, mark);
            }
            for bound in &mut declaration.trait_bounds {
                freshen_trait_bound(expander, bound, module, mark);
            }
            for bound in &mut declaration.subtype_bounds {
                freshen_subtype_bound(expander, bound, module, mark);
            }
            for bound in &mut declaration.equality_bounds {
                freshen_equality_bound(expander, bound, module, mark);
            }
            for bound in &mut declaration.default_bounds {
                freshen_default_bound(expander, bound, module, mark);
            }
            if let Some(underlying) = declaration
                .body
                .as_mut()
                .and_then(|body| body.underlying.as_mut())
            {
                freshen_type(expander, underlying, module, mark);
            }
        }
        Item::TraitDeclaration(declaration) => {
            expander.freshen_syntax(&mut declaration.syntax, module, mark);
            for parameter in &mut declaration.type_parameters {
                freshen_type_parameter(expander, parameter, module, mark);
            }
            for associated in &mut declaration.associated_types {
                expander.freshen_syntax(&mut associated.syntax, module, mark);
                for bound in &mut associated.trait_bounds {
                    freshen_trait_bound(expander, bound, module, mark);
                }
                for bound in &mut associated.subtype_bounds {
                    freshen_subtype_bound(expander, bound, module, mark);
                }
                for bound in &mut associated.equality_bounds {
                    freshen_equality_bound(expander, bound, module, mark);
                }
            }
            for prerequisite in &mut declaration.prerequisites {
                freshen_trait_bound(expander, prerequisite, module, mark);
            }
            for bound in &mut declaration.subtype_bounds {
                freshen_subtype_bound(expander, bound, module, mark);
            }
            for bound in &mut declaration.equality_bounds {
                freshen_equality_bound(expander, bound, module, mark);
            }
            for bound in &mut declaration.default_bounds {
                freshen_default_bound(expander, bound, module, mark);
            }
            for member in &mut declaration.members {
                expander.freshen_syntax(&mut member.syntax, module, mark);
                freshen_type(expander, &mut member.annotation, module, mark);
                if let Some(default) = &mut member.default {
                    expander.freshen_expression(default, module, mark);
                }
            }
        }
        Item::TraitImplementation(implementation) => {
            expander.freshen_syntax(&mut implementation.syntax, module, mark);
            for parameter in &mut implementation.type_parameters {
                freshen_type_parameter(expander, parameter, module, mark);
            }
            for bound in &mut implementation.trait_bounds {
                freshen_trait_bound(expander, bound, module, mark);
            }
            for bound in &mut implementation.subtype_bounds {
                freshen_subtype_bound(expander, bound, module, mark);
            }
            for bound in &mut implementation.equality_bounds {
                freshen_equality_bound(expander, bound, module, mark);
            }
            expander.freshen_syntax(&mut implementation.trait_name.syntax, module, mark);
            for argument in &mut implementation.arguments {
                freshen_type(expander, argument, module, mark);
            }
            for associated in &mut implementation.associated_types {
                expander.freshen_syntax(&mut associated.syntax, module, mark);
                freshen_type(expander, &mut associated.value, module, mark);
            }
            for member in &mut implementation.members {
                expander.freshen_syntax(&mut member.syntax, module, mark);
                expander.freshen_expression(&mut member.value, module, mark);
            }
        }
        item @ (Item::Binding(_)
        | Item::PatternBinding(_)
        | Item::Assignment(_)
        | Item::Return(_)
        | Item::Break(_)
        | Item::Continue(_)
        | Item::Expression(_)) => freshen_block_item(expander, item, module, mark),
        Item::Submodule(submodule) => {
            expander.freshen_syntax(&mut submodule.syntax, module, mark);
            expander.freshen_syntax(&mut submodule.module.syntax, module, mark);
            for item in &mut submodule.module.items {
                freshen_item(expander, item, module, mark);
            }
        }
        Item::UseDeclaration(declaration) => {
            expander.freshen_syntax(&mut declaration.syntax, module, mark);
        }
        Item::MacroDeclaration(_) => {
            unreachable!("unsupported item output must be rejected before freshening")
        }
    }
}

fn freshen_type(expander: &mut MacroExpander, ty: &mut Type, module: ModuleId, mark: u64) {
    let syntax = match ty {
        Type::Inferred(ty) => &mut ty.syntax,
        Type::NumberLiteral(ty) => &mut ty.syntax,
        Type::StringLiteral(ty) => &mut ty.syntax,
        Type::Named(ty) => &mut ty.syntax,
        Type::Product(ty) => &mut ty.syntax,
        Type::Sum(ty) => &mut ty.syntax,
        Type::Function(ty) => &mut ty.syntax,
        Type::Forall(ty) => &mut ty.syntax,
        Type::Application(ty) => &mut ty.syntax,
        Type::EffectApplication(ty) => &mut ty.syntax,
        Type::Array(ty) => &mut ty.syntax,
        Type::Splice(ty) => &mut ty.syntax,
    };
    expander.freshen_syntax(syntax, module, mark);
    match ty {
        Type::Forall(ty) => {
            freshen_generics(expander, &mut ty.generics, module, mark);
            freshen_type(expander, &mut ty.body, module, mark);
        }

        Type::Product(product) => {
            for element in &mut product.elements {
                expander.freshen_syntax(&mut element.syntax, module, mark);
                freshen_type(expander, &mut element.ty, module, mark);
                if let Some(default) = &mut element.default {
                    expander.freshen_expression(default, module, mark);
                }
            }
        }
        Type::Sum(sum) => {
            for alternative in &mut sum.alternatives {
                freshen_type(expander, alternative, module, mark);
            }
        }
        Type::Function(function) => {
            freshen_type(expander, &mut function.parameter, module, mark);
            expander.freshen_syntax(&mut function.effects.syntax, module, mark);
            for resource in &mut function.effects.resources {
                freshen_type(expander, &mut resource.value_type, module, mark);
            }
            for marker in [&mut function.mutable_marker, &mut function.moved_marker]
                .into_iter()
                .flatten()
            {
                expander.freshen_syntax(marker, module, mark);
            }
            freshen_type(expander, &mut function.result, module, mark);
        }
        Type::Application(application) => {
            freshen_type(expander, &mut application.callee, module, mark);
            freshen_type(expander, &mut application.argument, module, mark);
        }
        Type::EffectApplication(application) => {
            freshen_type(expander, &mut application.callee, module, mark);
            expander.freshen_syntax(&mut application.effects.syntax, module, mark);
            for resource in &mut application.effects.resources {
                freshen_type(expander, &mut resource.value_type, module, mark);
            }
        }
        Type::Array(array) => {
            freshen_type(expander, &mut array.element, module, mark);
            freshen_type(expander, &mut array.count, module, mark);
        }
        Type::Inferred(_)
        | Type::NumberLiteral(_)
        | Type::StringLiteral(_)
        | Type::Named(_)
        | Type::Splice(_) => {}
    }
}

fn freshen_generics(
    expander: &mut MacroExpander,
    generics: &mut staple_syntax::GenericParameters,
    module: ModuleId,
    mark: u64,
) {
    expander.freshen_syntax(&mut generics.syntax, module, mark);
    for parameter in &mut generics.parameters {
        freshen_type_parameter(expander, parameter, module, mark);
    }
    for bound in &mut generics.trait_bounds {
        freshen_trait_bound(expander, bound, module, mark);
    }
    for bound in &mut generics.subtype_bounds {
        freshen_subtype_bound(expander, bound, module, mark);
    }
    for bound in &mut generics.equality_bounds {
        freshen_equality_bound(expander, bound, module, mark);
    }
}
