use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};

use staple_compiler::*;
use staple_syntax::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoverEntry {
    pub range: Range<usize>,
    pub signature: String,
    pub documentation: Vec<String>,
    /// The `use`-path-style name of the module that defines the hovered thing
    /// (`std.io`, `example.tools.text`), shown as a leading fenced line —
    /// rust-analyzer style. For a type parameter this is the path to the
    /// function or type that declares it (`std.io.println`). `None` for
    /// locals, parameters, and anything whose defining module can't be named.
    pub module: Option<String>,
    /// For a use of a generic binding: the type it was instantiated to here,
    /// rendered as its own `instantiated to:` fenced block below `signature`
    /// (which keeps the declared, generic form). `None` otherwise.
    pub instantiation: Option<String>,
}

#[cfg(test)]
pub fn entries(module: &Module, typed: &TypedModule) -> Vec<HoverEntry> {
    let resolved = typed.resolved();
    let path = &resolved.program().module(resolved.program().entry()).path;
    entries_at_path(path, module, typed)
}

pub fn entries_at_path(path: &Path, module: &Module, typed: &TypedModule) -> Vec<HoverEntry> {
    let mut collector = Collector {
        typed,
        entries: Vec::new(),
        declarations: HashMap::new(),
        path,
        macro_result: None,
        parameter_bounds: HashMap::new(),
        parameter_owners: HashMap::new(),
    };
    for source_module in typed.resolved().program().modules() {
        collector.collect_module_declarations(&source_module.syntax);
    }
    // Also scan the editor-owned syntax, which retains unexpanded source IDs.
    collector.collect_module_declarations(module);
    for item in &module.items {
        collector.item(item);
    }
    for item in &typed.resolved().syntax().items {
        collector.item(item);
    }
    collector.entries.sort_by(|left, right| {
        left.range
            .start
            .cmp(&right.range.start)
            .then(left.range.end.cmp(&right.range.end))
            .then(left.signature.cmp(&right.signature))
            .then(left.documentation.cmp(&right.documentation))
            .then(left.module.cmp(&right.module))
            .then(left.instantiation.cmp(&right.instantiation))
    });
    collector.entries.dedup();
    collector.entries
}

fn module_docs_from_file(path: &Path) -> Vec<String> {
    let Ok(source) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(module) = parse(&source) else {
        return Vec::new();
    };
    module
        .modifiers
        .iter()
        .filter(|modifier| modifier.namespace.is_none() && modifier.name == "doc")
        .filter_map(|modifier| {
            if let Some(doc) = &modifier.doc {
                return Some(doc.clone());
            }
            let Expression::String(literal) = modifier.argument.as_ref()?.expression.as_ref()?
            else {
                return None;
            };
            let text = literal.literal.strip_prefix('"')?.strip_suffix('"')?;
            Some(
                text.replace("\\n", "\n")
                    .replace("\\r", "\r")
                    .replace("\\t", "\t")
                    .replace("\\\"", "\"")
                    .replace("\\\\", "\\"),
            )
        })
        .collect()
}

struct Collector<'a> {
    typed: &'a TypedModule,
    entries: Vec<HoverEntry>,
    declarations: HashMap<SymbolId, Declaration>,
    path: &'a Path,
    /// While descending a macro body, the macro's declared result type
    /// (`Sequence<Item>` for `@m: Item -> Sequence Item`). Lets a compile-time
    /// syntax constructor used in that body (`Sequence (…)`) show what it was
    /// instantiated to, since macro bodies carry no checked types.
    macro_result: Option<Type>,
    /// The ` where …` suffix for a type parameter's bounds, keyed by the
    /// parameter's resolved ID.
    parameter_bounds: HashMap<TypeParameterId, String>,
    /// The path to the function or type that declares each type parameter,
    /// shown as its hover's leading line (`std.io.println`, `std.list.List`).
    parameter_owners: HashMap<TypeParameterId, String>,
}

#[derive(Clone)]
struct Declaration {
    prefix: Option<String>,
    name: String,
    docs: Vec<String>,
    /// Bracketed generic-parameter prefix of the declaration, e.g. `<T> ` or
    /// `<T where Debug T> `. Empty for non-generic declarations and for
    /// bindings introduced by a pattern. Lets a use-site hover lead with the
    /// declared (generic) signature before noting the instantiation.
    generics: String,
}

impl Collector<'_> {
    fn collect_module_declarations(&mut self, module: &Module) {
        for item in &module.items {
            self.collect_item_declarations(item);
        }
    }

    fn collect_item_declarations(&mut self, item: &Item) {
        match item {
            Item::Modified(value) => {
                for modifier in &value.modifiers {
                    if let Some(info) = self
                        .typed
                        .resolved()
                        .macro_invocation_for(modifier.syntax.id)
                    {
                        let module = self.syntax_module_label(info.declaration);
                        self.named_last_with_docs(
                            &modifier.syntax,
                            &modifier.name,
                            macro_signature(info),
                            info.docs.clone(),
                            module,
                        );
                    }
                    if let Some(expression) = modifier
                        .argument
                        .as_ref()
                        .and_then(|argument| argument.expression.as_ref())
                    {
                        self.collect_expression_declarations(expression);
                    }
                }
                self.collect_item_declarations(&value.item);
            }
            Item::VisibilityMacroInvocation(value) => {
                for modifier in &value.modifiers {
                    if let Some(expression) = modifier
                        .argument
                        .as_ref()
                        .and_then(|argument| argument.expression.as_ref())
                    {
                        self.collect_expression_declarations(expression);
                    }
                }
                self.collect_expression_declarations(&value.expression)
            }
            Item::VisibilitySplice(value) => self.collect_item_declarations(&value.item),
            Item::ItemSplice(_) => {}
            Item::Submodule(submodule) => self.collect_module_declarations(&submodule.module),
            Item::ExternBlock(block) => {
                for binding in &block.bindings {
                    self.collect_binding_declaration(binding);
                }
            }
            Item::MacroDeclaration(declaration) => {
                let owner = self.declaration_owner_label(declaration.syntax.id, &declaration.name);
                self.register_type_parameters(
                    &declaration.type_parameters,
                    &declaration.trait_bounds,
                    &declaration.subtype_bounds,
                    &declaration.equality_bounds,
                    owner.as_deref(),
                );
                if let Some(annotation) = &declaration.annotation {
                    self.collect_type_parameter_declarations(annotation, owner.as_deref());
                }
                if let Some(value) = &declaration.value {
                    self.collect_expression_declarations(value);
                }
            }
            Item::TraitDeclaration(declaration) => {
                let owner = self.trait_declaration_owner_label(declaration);
                self.register_type_parameters(
                    declaration.explicit_type_parameters(),
                    &declaration.prerequisites,
                    &declaration.subtype_bounds,
                    &declaration.equality_bounds,
                    owner.as_deref(),
                );
                for member in &declaration.members {
                    if let Some(default) = &member.default {
                        self.collect_expression_declarations(default);
                    }
                }
            }
            Item::TraitImplementation(implementation) => {
                let owner = self.implementation_owner_label(implementation);
                self.register_type_parameters(
                    &implementation.type_parameters,
                    &implementation.trait_bounds,
                    &implementation.subtype_bounds,
                    &implementation.equality_bounds,
                    owner.as_deref(),
                );
                for member in &implementation.members {
                    self.collect_expression_declarations(&member.value);
                }
            }
            Item::TypeDeclaration(declaration) => {
                let owner = self.type_declaration_owner_label(declaration);
                self.register_type_parameters(
                    &declaration.type_parameters,
                    &declaration.trait_bounds,
                    &declaration.subtype_bounds,
                    &declaration.equality_bounds,
                    owner.as_deref(),
                );
                if let Some(underlying) = declaration.underlying() {
                    self.collect_type_parameter_declarations(underlying, owner.as_deref());
                }
            }
            item @ (Item::Binding(_)
            | Item::PatternBinding(_)
            | Item::Assignment(_)
            | Item::Return(_)
            | Item::Break(_)
            | Item::Continue(_)
            | Item::Expression(_)) => self.collect_block_item_declarations(item),
            Item::UseDeclaration(_) => {}
        }
    }

    fn collect_block_item_declarations(&mut self, item: &Item) {
        match item {
            Item::Binding(binding) => self.collect_binding_declaration(binding),
            Item::PatternBinding(binding) => {
                self.collect_pattern_declarations(&binding.pattern, true);
                self.collect_expression_declarations(&binding.value);
            }
            Item::Assignment(assignment) => {
                self.collect_expression_declarations(&assignment.target);
                self.collect_expression_declarations(&assignment.value);
            }
            Item::Return(return_) => self.collect_expression_declarations(&return_.value),
            Item::Break(break_) => {
                if let Some(value) = &break_.value {
                    self.collect_expression_declarations(value);
                }
            }
            Item::Continue(_) => {}
            Item::Expression(expression) => self.collect_expression_declarations(expression),
            Item::Submodule(submodule) => self.collect_module_declarations(&submodule.module),
            Item::TypeDeclaration(_) => {}
            Item::UseDeclaration(_) => {}
            _ => {}
        }
    }

    fn collect_binding_declaration(&mut self, binding: &Binding) {
        if let Some(symbol) = self.typed.symbol_for(binding.syntax.id) {
            let docs = if binding.docs.is_empty() {
                self.declarations
                    .get(&symbol)
                    .map(|declaration| declaration.docs.clone())
                    .unwrap_or_default()
            } else {
                binding.docs.clone()
            };
            let generics = self.bracketed_generic_prefix(
                &binding.all_type_parameters(),
                &binding.all_trait_bounds(),
                &binding.all_subtype_bounds(),
                &binding.all_equality_bounds(),
            );
            self.declarations.insert(
                symbol,
                Declaration {
                    prefix: Some(binding.declaration_prefix()),
                    name: binding.name.clone(),
                    docs,
                    generics,
                },
            );
        }
        // A companion block's parameters belong to the type it extends, while
        // the binding's own parameters (on its annotation or function value)
        // belong to the binding. Register each under the path hover should
        // show for it.
        let owner = self.binding_owner_label(binding);
        if let Some(companion) = &binding.companion_generics {
            let companion_owner = self
                .companion_owner_label(binding)
                .or_else(|| owner.clone());
            self.register_generic_parameters(companion, companion_owner.as_deref());
        }
        if let Some(annotation) = binding.annotation_generics() {
            self.register_generic_parameters(annotation, owner.as_deref());
        }
        if let Some(generics) = binding.generics() {
            self.register_generic_parameters(generics, owner.as_deref());
        }
        if let Some(annotation) = &binding.annotation {
            self.collect_type_parameter_declarations(annotation, owner.as_deref());
        }
        if let Some(value) = &binding.value {
            self.collect_expression_declarations(value);
        }
    }

    fn collect_expression_declarations(&mut self, expression: &Expression) {
        match expression {
            Expression::Function(function) => {
                // A generic binding's parameters were already registered under
                // the binding's path by `collect_binding_declaration`; an
                // anonymous generic function has no path to show.
                if let Some(generics) = &function.generics {
                    self.register_generic_parameters(generics, None);
                }
                self.collect_pattern_declarations(&function.pattern, false);
                self.collect_expression_declarations(&function.body);
            }
            Expression::TypeApplication(application) => {
                self.collect_expression_declarations(&application.value)
            }
            Expression::TypeAscription(ascription) => {
                self.collect_expression_declarations(&ascription.value)
            }
            Expression::Match(match_) => {
                self.collect_expression_declarations(&match_.subject);
                for arm in &match_.arms {
                    self.collect_pattern_declarations(&arm.pattern, false);
                    self.collect_expression_declarations(&arm.body);
                }
            }
            Expression::Loop(loop_) => {
                for item in &loop_.body.items {
                    self.collect_item_declarations(item);
                }
            }
            Expression::Coro(coro) => {
                for item in &coro.body.items {
                    self.collect_item_declarations(item);
                }
            }
            Expression::Await(await_) => {
                self.collect_expression_declarations(&await_.operand);
            }
            Expression::Resource(_) => {}
            Expression::With(with) => {
                self.collect_expression_declarations(&with.value);
                for item in &with.body.items {
                    self.collect_item_declarations(item);
                }
            }
            Expression::Block(block) => {
                for item in &block.items {
                    self.collect_item_declarations(item);
                }
            }
            Expression::Product(product) => {
                for element in &product.elements {
                    self.collect_expression_declarations(&element.value);
                }
            }
            Expression::RepeatedProduct(repeated) => {
                self.collect_expression_declarations(&repeated.value);
            }
            Expression::StringTemplate(value) => {
                for part in &value.parts {
                    if let StringTemplatePart::Interpolation(value) = part {
                        self.collect_expression_declarations(&value.expression);
                    }
                }
            }
            Expression::Call(call) => {
                self.collect_expression_declarations(&call.callee);
                self.collect_expression_declarations(&call.argument);
            }
            Expression::Access(access) => self.collect_expression_declarations(&access.value),
            Expression::Index(index) => {
                self.collect_expression_declarations(&index.value);
                self.collect_expression_declarations(&index.index);
            }
            Expression::Unary(unary) => {
                self.collect_expression_declarations(&unary.operand);
            }
            Expression::Try(unary) => {
                self.collect_expression_declarations(&unary.operand);
            }
            Expression::Conversion(conversion) => {
                self.collect_expression_declarations(&conversion.value);
            }
            Expression::Binary(binary) => {
                self.collect_expression_declarations(&binary.left);
                self.collect_expression_declarations(&binary.right);
            }
            Expression::Pipe(binary) => {
                self.collect_expression_declarations(&binary.receiver);
                self.collect_expression_declarations(&binary.stage);
            }
            Expression::Logical(logical) => {
                self.collect_expression_declarations(&logical.left);
                self.collect_expression_declarations(&logical.right);
            }
            Expression::SyntaxArgument(_) | Expression::VisibilityArgument(_) => {}
            Expression::Quote(quote) => match &quote.template {
                QuoteTemplate::Expression(expression) => {
                    self.collect_expression_declarations(expression)
                }
                QuoteTemplate::Item(item) => self.collect_item_declarations(item),
                QuoteTemplate::Items(items) => items
                    .iter()
                    .for_each(|item| self.collect_item_declarations(item)),
                QuoteTemplate::Raw => {}
            },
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

    fn collect_pattern_declarations(&mut self, pattern: &Pattern, is_let_context: bool) {
        match pattern {
            Pattern::At(at) => {
                self.collect_pattern_declarations(
                    &Pattern::Binding(Box::new(at.binding.as_ref().clone())),
                    is_let_context,
                );
                self.collect_pattern_declarations(&at.pattern, is_let_context);
            }
            Pattern::Binding(binding) => {
                if let Some(symbol) = self.typed.symbol_for(binding.syntax.id) {
                    // A binding inside a whole-`mut`-marked product pattern
                    // (`mut (x, y) => ...`) carries the mutation permission
                    // on the enclosing `Pattern::Product`, not on itself, so
                    // `binding.mutable` alone misses it — fall back to the
                    // checked parameter-mutation set, which already
                    // flattens a whole marker onto every destructured
                    // element.
                    let prefix = if binding.mutable || self.typed.is_mutated_parameter(symbol) {
                        Some("mut".to_owned())
                    } else if is_let_context {
                        Some("let".to_owned())
                    } else {
                        None
                    };
                    self.declarations.insert(
                        symbol,
                        Declaration {
                            prefix,
                            name: binding.name.clone(),
                            docs: Vec::new(),
                            generics: String::new(),
                        },
                    );
                }
            }
            Pattern::Product(product) => {
                for element in &product.elements {
                    self.collect_pattern_declarations(element, is_let_context);
                }
            }
            Pattern::Nominal(nominal) => {
                self.collect_pattern_declarations(&nominal.argument, is_let_context)
            }
            Pattern::Wildcard(_)
            | Pattern::StringLiteral(_)
            | Pattern::CharLiteral(_)
            | Pattern::Splice(_) => {}
        }
    }

    fn item(&mut self, item: &Item) {
        match item {
            Item::Modified(value) => {
                for modifier in &value.modifiers {
                    if let Some(expression) = modifier
                        .argument
                        .as_ref()
                        .and_then(|argument| argument.expression.as_ref())
                    {
                        self.expression(expression);
                    }
                }
                self.item(&value.item);
            }
            Item::VisibilityMacroInvocation(value) => {
                let mut head = &value.expression;
                while let Expression::Call(call) = head {
                    head = &call.callee;
                }
                if let Some(info) = self.typed.resolved().macro_invocation_for(head.syntax().id) {
                    for modifier in &value.modifiers {
                        if let Some(entry) = info.modifier_vocabulary.iter().find(|entry| {
                            modifier.namespace.is_none() && entry.name == modifier.name
                        }) {
                            self.entries.push(HoverEntry {
                                range: modifier.syntax.span.to_range(),
                                signature: format!(
                                    "macro {} modifier {}",
                                    info.name,
                                    entry.syntax.text().trim()
                                ),
                                documentation: Vec::new(),
                                module: None,
                                instantiation: None,
                            });
                        }
                    }
                }
                for modifier in &value.modifiers {
                    if let Some(expression) = modifier
                        .argument
                        .as_ref()
                        .and_then(|argument| argument.expression.as_ref())
                    {
                        self.expression(expression);
                    }
                }
                self.expression(&value.expression)
            }
            Item::VisibilitySplice(value) => self.item(&value.item),
            Item::ItemSplice(_) => {}
            Item::Submodule(submodule) => {
                // A `companion` header names the type it extends, so it hovers
                // as the type declaration rather than as `mod Switch`.
                let companion_type = submodule.companion.then(|| {
                    let resolved = self.typed.resolved();
                    resolved
                        .program()
                        .child_module(submodule.syntax.id)
                        .and_then(|module| resolved.companion_type_for_module(module))
                });
                let companion_signature = companion_type
                    .flatten()
                    .and_then(|ty| Some((ty, self.type_signature(ty, submodule.syntax.id)?)));
                if let Some((ty, signature)) = companion_signature {
                    let docs = self
                        .typed
                        .resolved()
                        .type_declarations()
                        .get(&ty)
                        .map(|declaration| declaration.docs.clone())
                        .unwrap_or_default();
                    let module = self.definition_module_label(DefinitionId::Type(ty));
                    self.named_with_docs(
                        &submodule.syntax,
                        &submodule.name,
                        signature,
                        docs,
                        module,
                    );
                } else {
                    let docs = self
                        .typed
                        .resolved()
                        .program()
                        .modules()
                        .iter()
                        .flat_map(|module| &module.syntax.items)
                        .find_map(|item| match item {
                            Item::Submodule(resolved)
                                if resolved.syntax.id == submodule.syntax.id =>
                            {
                                Some(resolved.docs.clone())
                            }
                            _ => None,
                        })
                        .unwrap_or_else(|| submodule.docs.clone());
                    let module = self.child_module_label(submodule.syntax.id);
                    self.named_with_docs(
                        &submodule.syntax,
                        &submodule.name,
                        format!("mod {}", submodule.name),
                        docs,
                        module,
                    );
                }
                for item in &submodule.module.items {
                    self.item(item);
                }
            }
            Item::ExternBlock(block) => {
                for binding in &block.bindings {
                    self.binding(binding);
                }
            }
            Item::MacroDeclaration(declaration) => {
                if let Some(info) = self
                    .typed
                    .resolved()
                    .macro_definition_for(declaration.syntax.id)
                {
                    let module = self.syntax_module_label(info.declaration);
                    self.named_with_docs(
                        &declaration.syntax,
                        &declaration.name,
                        macro_signature(info),
                        info.docs.clone(),
                        module,
                    );
                }
                for parameter in &declaration.type_parameters {
                    self.type_parameter(parameter);
                }
                for bound in &declaration.trait_bounds {
                    self.trait_bound(bound);
                }
                for bound in &declaration.equality_bounds {
                    self.ty(&bound.left);
                    self.ty(&bound.right);
                }
                if let Some(annotation) = &declaration.annotation {
                    self.ty(annotation);
                }
                if let Some(value) = &declaration.value {
                    let previous = self.macro_result.take();
                    self.macro_result = match &declaration.annotation {
                        Some(Type::Function(function)) => Some(function.result.as_ref().clone()),
                        _ => None,
                    };
                    self.expression(value);
                    self.macro_result = previous;
                }
            }
            Item::TraitImplementation(implementation) => {
                for parameter in &implementation.type_parameters {
                    self.type_parameter(parameter);
                }
                for bound in &implementation.trait_bounds {
                    self.trait_bound(bound);
                }
                for bound in &implementation.equality_bounds {
                    self.ty(&bound.left);
                    self.ty(&bound.right);
                }
                for argument in &implementation.arguments {
                    self.ty(argument);
                }
                for member in &implementation.members {
                    let value_type = self
                        .typed
                        .display_type_of_expression(member.value.syntax().id)
                        .map(|value_type| self.display_type(value_type))
                        .or_else(|| self.implementation_member_type(implementation, member));
                    if let Some(value_type) = value_type {
                        let module = self.syntax_module_label(member.syntax.id);
                        self.named_with_docs(
                            &member.syntax,
                            &member.name,
                            format!("def {}: {value_type}", member.name),
                            member.docs.clone(),
                            module,
                        );
                    }
                    self.expression(&member.value);
                }
            }
            Item::TraitDeclaration(declaration) => {
                let docs = self
                    .typed
                    .resolved()
                    .traits()
                    .values()
                    .find(|resolved| resolved.declaration.syntax.id == declaration.syntax.id)
                    .map(|resolved| resolved.declaration.docs.clone())
                    .unwrap_or_else(|| declaration.docs.clone());
                let (parameters, where_clause) = self.juxtaposed_generic_suffix(
                    declaration.explicit_type_parameters(),
                    &declaration.prerequisites,
                    &declaration.subtype_bounds,
                    &declaration.equality_bounds,
                );
                let module = self.syntax_module_label(declaration.syntax.id);
                self.named_with_docs(
                    &declaration.syntax,
                    &declaration.name,
                    format!("trait {}{parameters}{where_clause}", declaration.name),
                    docs,
                    module,
                );
                for parameter in declaration.explicit_type_parameters() {
                    self.type_parameter(parameter);
                }
                for associated in &declaration.associated_types {
                    let module = self.syntax_module_label(declaration.syntax.id);
                    self.named_with_docs(
                        &associated.syntax,
                        &associated.name,
                        format!("type {}.{}", declaration.name, associated.name),
                        associated.docs.clone(),
                        module,
                    );
                }
                for prerequisite in &declaration.prerequisites {
                    self.trait_bound(prerequisite);
                }
                for bound in &declaration.equality_bounds {
                    self.ty(&bound.left);
                    self.ty(&bound.right);
                }
                for member in &declaration.members {
                    let module = self.syntax_module_label(declaration.syntax.id);
                    self.named_with_docs(
                        &member.syntax,
                        &member.name,
                        self.typed
                            .resolved()
                            .traits()
                            .values()
                            .find(|resolved| {
                                resolved.declaration.syntax.id == declaration.syntax.id
                            })
                            .and_then(|resolved| {
                                resolved.methods.iter().find(|method| {
                                    self.typed
                                        .resolved()
                                        .trait_method(**method)
                                        .is_some_and(|resolved| resolved.name == member.name)
                                })
                            })
                            .map(|method| {
                                self.trait_member_signature(
                                    *method,
                                    &member.name,
                                    member.annotation.syntax().text().trim(),
                                )
                            })
                            .unwrap_or_else(|| {
                                format!(
                                    "{}.{}: {}",
                                    declaration.name,
                                    member.name,
                                    member.annotation.syntax().text().trim()
                                )
                            }),
                        member.docs.clone(),
                        module,
                    );
                    self.ty(&member.annotation);
                    if let Some(default) = &member.default {
                        self.expression(default);
                    }
                }
            }
            Item::TypeDeclaration(declaration) => self.type_declaration(declaration),
            item @ (Item::Binding(_)
            | Item::PatternBinding(_)
            | Item::Assignment(_)
            | Item::Return(_)
            | Item::Break(_)
            | Item::Continue(_)
            | Item::Expression(_)) => self.block_item(item),
            Item::UseDeclaration(declaration) => self.use_declaration(declaration),
        }
    }

    fn use_declaration(&mut self, declaration: &UseDeclaration) {
        let resolved_kind = self
            .typed
            .resolved()
            .program()
            .use_kind(declaration)
            .clone();
        self.imported_module_segments(declaration, &resolved_kind);
        self.inline_use_path_segments(declaration, &resolved_kind);
        match &resolved_kind {
            UseKind::Selected(names) => {
                for import in names {
                    match &import.alias {
                        Some(alias) => {
                            self.imported_name(declaration, &import.name, &import.name, false);
                            self.imported_name(declaration, alias, &import.name, true);
                        }
                        None => self.imported_name(declaration, &import.name, &import.name, false),
                    }
                }
            }
            UseKind::Renamed { item, alias } => {
                self.imported_name(declaration, &item, &item, false);
                self.imported_name(declaration, &alias, &item, true);
            }
            UseKind::Dotted | UseKind::Namespace | UseKind::Glob => {}
        }
    }

    /// Annotates module segments of a `use` path that `imported_module_segments`
    /// can't, because they name something without a backing `.sta` file: an
    /// inline `mod`, or a `companion` block (`Switch` in `use Switch.*`, which
    /// hovers as the type it extends).
    fn inline_use_path_segments(&mut self, declaration: &UseDeclaration, kind: &UseKind) {
        let Some(chain) = self.use_path_module_chain(declaration, kind) else {
            return;
        };
        for (name, module, file_backed) in chain {
            let resolved = self.typed.resolved();
            if let Some(ty) = resolved.companion_type_for_module(module) {
                if let Some(signature) = self.type_signature(ty, declaration.syntax.id) {
                    let docs = self
                        .typed
                        .resolved()
                        .type_declarations()
                        .get(&ty)
                        .map(|entry| entry.docs.clone())
                        .unwrap_or_default();
                    let module_label = self.definition_module_label(DefinitionId::Type(ty));
                    self.named_with_docs(&declaration.syntax, &name, signature, docs, module_label);
                }
            } else if !file_backed {
                let docs = self.submodule_docs(module);
                let module_label = self.module_id_label(module);
                self.named_with_docs(
                    &declaration.syntax,
                    &name,
                    format!("mod {name}"),
                    docs,
                    module_label,
                );
            }
        }
    }

    /// Aligns the module segments of a non-rooted `use` path with the module
    /// each one names, by walking up from the resolved target module. Yields
    /// `(segment name, module, is file-backed)`; file-backed segments are
    /// already handled by `imported_module_segments`.
    fn use_path_module_chain(
        &self,
        declaration: &UseDeclaration,
        kind: &UseKind,
    ) -> Option<Vec<(String, ModuleId, bool)>> {
        let module_components = match (&declaration.kind, kind) {
            (UseKind::Dotted, UseKind::Selected(_)) => declaration.path.len().saturating_sub(1),
            _ => declaration.path.len(),
        };
        let components = &declaration.path[..module_components];
        if components
            .first()
            .is_some_and(|name| matches!(name.as_str(), "std" | "package" | "super"))
        {
            return None;
        }
        let program = self.typed.resolved().program();
        let target = program.imported_module(declaration.syntax.id)?;
        let mut ancestors = vec![target];
        while let Some(parent) = program.module(*ancestors.last().unwrap()).parent {
            ancestors.push(parent);
        }
        Some(
            components
                .iter()
                .enumerate()
                .filter_map(|(index, name)| {
                    let module = *ancestors.get(components.len() - 1 - index)?;
                    let file_backed = program.module(module).parent.is_none_or(|parent| {
                        program.module(module).path != program.module(parent).path
                    });
                    Some((name.clone(), module, file_backed))
                })
                .collect(),
        )
    }

    /// Documentation on the `mod`/`companion` declaration that introduces the
    /// given child module, if any.
    fn submodule_docs(&self, child: ModuleId) -> Vec<String> {
        let resolved = self.typed.resolved();
        resolved
            .program()
            .modules()
            .iter()
            .flat_map(|source| &source.syntax.items)
            .find_map(|item| match item {
                Item::Submodule(submodule)
                    if resolved.program().child_module(submodule.syntax.id) == Some(child) =>
                {
                    Some(submodule.docs.clone())
                }
                _ => None,
            })
            .unwrap_or_default()
    }

    fn imported_module_segments(&mut self, declaration: &UseDeclaration, kind: &UseKind) {
        let module_components = match (&declaration.kind, kind) {
            (UseKind::Dotted, UseKind::Selected(_)) => declaration.path.len().saturating_sub(1),
            _ => declaration.path.len(),
        };
        let components = &declaration.path[..module_components];
        let rooted = components
            .first()
            .is_some_and(|name| matches!(name.as_str(), "std" | "package"));
        if rooted {
            let name = &components[0];
            let program = self.typed.resolved().program();
            let (signature, docs) = if name == "package" {
                let docs = program
                    .package_root()
                    .map(|root| program.module(root).syntax.docs.clone())
                    .unwrap_or_default();
                (format!("package {}", program.package_name()), docs)
            } else {
                (format!("package {name}"), Vec::new())
            };
            self.named_with_docs(&declaration.syntax, name, signature, docs, None);
        }

        let Some(target) = self
            .typed
            .resolved()
            .program()
            .imported_module(declaration.syntax.id)
        else {
            return;
        };
        let target_path = &self.typed.resolved().program().module(target).path;
        let physical_components = if components.first().is_some_and(|name| name == "package") {
            &components[1..]
        } else {
            components
        };
        let mut root = target_path.as_path();
        for _ in physical_components {
            let Some(parent) = root.parent() else { return };
            root = parent;
        }

        for index in usize::from(rooted)..components.len() {
            let physical_end = if components.first().is_some_and(|name| name == "package") {
                index
            } else {
                index + 1
            };
            let mut relative = PathBuf::new();
            for component in &physical_components[..physical_end] {
                relative.push(component);
            }
            relative.set_extension("sta");
            let path = root.join(relative);
            if !path.is_file() {
                continue;
            }
            let segment_module = self
                .typed
                .resolved()
                .program()
                .modules()
                .iter()
                .find(|module| module.parent.is_none() && module.path == path);
            let docs = segment_module
                .map(|module| module.syntax.docs.clone())
                .unwrap_or_else(|| module_docs_from_file(&path));
            let module_label = segment_module.and_then(|module| self.module_id_label(module.id));
            let name = &components[index];
            self.named_with_docs(
                &declaration.syntax,
                name,
                format!("mod {name}"),
                docs,
                module_label,
            );
        }
    }

    fn imported_name(
        &mut self,
        declaration: &UseDeclaration,
        token_name: &str,
        imported_name: &str,
        last: bool,
    ) {
        let signatures = self
            .typed
            .resolved()
            .import_definitions(declaration.syntax.id, imported_name)
            .iter()
            .filter_map(|definition| {
                self.definition_signature_and_docs(*definition, declaration.syntax.id)
            })
            .collect::<Vec<_>>();
        for (signature, docs) in signatures {
            let module = self.import_module_label(declaration.syntax.id, imported_name);
            if last {
                self.named_last_with_docs(&declaration.syntax, token_name, signature, docs, module);
            } else {
                self.named_with_docs(&declaration.syntax, token_name, signature, docs, module);
            }
        }
    }

    fn definition_signature_and_docs(
        &self,
        definition: DefinitionId,
        from_syntax: SyntaxId,
    ) -> Option<(String, Vec<String>)> {
        let resolved = self.typed.resolved();
        match definition {
            DefinitionId::Symbol(symbol) => {
                let value_type = self
                    .typed
                    .display_type_of_symbol(symbol)
                    .map(|ty| self.display_type(ty))?;
                let declaration = self.declarations.get(&symbol);
                let signature = declaration
                    .map(|declaration| declaration.signature(&value_type))
                    .unwrap_or(value_type);
                let docs = declaration
                    .map(|declaration| declaration.docs.clone())
                    .unwrap_or_default();
                Some((signature, docs))
            }
            DefinitionId::Type(id) => {
                let signature = self.type_signature(id, from_syntax)?;
                let docs = resolved
                    .type_declarations()
                    .get(&id)
                    .map(|declaration| declaration.docs.clone())
                    .unwrap_or_default();
                Some((signature, docs))
            }
            DefinitionId::Trait(id) => resolved.traits().get(&id).map(|resolved| {
                let declaration = &resolved.declaration;
                let (parameters, where_clause) = self.juxtaposed_generic_suffix(
                    declaration.explicit_type_parameters(),
                    &declaration.prerequisites,
                    &declaration.subtype_bounds,
                    &declaration.equality_bounds,
                );
                (
                    format!("trait {}{parameters}{where_clause}", declaration.name),
                    declaration.docs.clone(),
                )
            }),
            DefinitionId::TraitMethod(id) => resolved.trait_method(id).map(|member| {
                (
                    self.trait_member_signature(
                        id,
                        &member.name,
                        member.annotation.syntax().text().trim(),
                    ),
                    member.docs.clone(),
                )
            }),
            DefinitionId::Macro(id) => resolved
                .macro_for(id)
                .map(|info| (macro_signature(info), info.docs.clone())),
            DefinitionId::CompileTime(syntax) => resolved
                .compile_time_binding_for(syntax)
                .map(|info| (compile_time_signature(info), Vec::new())),
            DefinitionId::TypeParameter(_) | DefinitionId::Module(_) => None,
        }
    }

    fn type_declaration(&mut self, declaration: &TypeDeclaration) {
        if let Some((id, _)) = self
            .typed
            .resolved()
            .type_declarations()
            .iter()
            .find(|(_, candidate)| candidate.syntax.id == declaration.syntax.id)
            && let Some(signature) = self.type_signature(*id, declaration.syntax.id)
        {
            let docs = self
                .typed
                .resolved()
                .type_declarations()
                .get(id)
                .map(|resolved| resolved.docs.clone())
                .unwrap_or_else(|| declaration.docs.clone());
            let module = self.definition_module_label(DefinitionId::Type(*id));
            self.named_with_docs(
                &declaration.syntax,
                &declaration.name,
                signature,
                docs,
                module,
            );
        }
        for parameter in &declaration.type_parameters {
            self.type_parameter(parameter);
        }
        for bound in &declaration.trait_bounds {
            self.trait_bound(bound);
        }
        for bound in &declaration.equality_bounds {
            self.ty(&bound.left);
            self.ty(&bound.right);
        }
        if let Some(underlying) = declaration.underlying() {
            self.ty(underlying);
        }
    }

    /// Source text of each type parameter, e.g. `T` or `(Spelling = String)`
    /// for a defaulted one (the default is part of the parameter's own
    /// syntax span, so it comes along for free).
    fn parameter_names(&self, type_parameters: &[TypeParameterPattern]) -> Vec<String> {
        type_parameters
            .iter()
            .map(|parameter| parameter.syntax().text().trim().to_owned())
            .collect()
    }

    /// Builds the unified `where` clause text, including associated equalities,
    /// e.g.
    /// ` where Debug T, T <: Super`, or an empty string when there are none.
    fn where_clause(
        &self,
        trait_bounds: &[TraitBound],
        subtype_bounds: &[SubtypeBound],
        equality_bounds: &[staple_syntax::EqualityBound],
    ) -> String {
        let constraints = subtype_bounds
            .iter()
            .map(|bound| bound.syntax.text().trim().to_owned())
            .chain(
                trait_bounds
                    .iter()
                    .map(|bound| bound.syntax.text().trim().to_owned()),
            )
            .chain(
                equality_bounds
                    .iter()
                    .map(|bound| bound.syntax.text().trim().to_owned()),
            )
            .collect::<Vec<_>>();
        if constraints.is_empty() {
            String::new()
        } else {
            format!(" where {}", constraints.join(", "))
        }
    }

    /// The bracketed generic-parameter prefix used by `let`/`def`, `impl`,
    /// and `macro` signatures, e.g. `<T where Debug T> `, or an empty
    /// string when there are no type parameters.
    fn bracketed_generic_prefix(
        &self,
        type_parameters: &[TypeParameterPattern],
        trait_bounds: &[TraitBound],
        subtype_bounds: &[SubtypeBound],
        equality_bounds: &[staple_syntax::EqualityBound],
    ) -> String {
        if type_parameters.is_empty() {
            return String::new();
        }
        let parameters = self.parameter_names(type_parameters).join(", ");
        let where_clause = self.where_clause(trait_bounds, subtype_bounds, equality_bounds);
        format!("<{parameters}{where_clause}> ")
    }

    /// The juxtaposed generic-parameter suffix used by `type`/`trait`
    /// signatures: bare params directly after the name, then a `where`
    /// clause. Returns `(" T U", " where Bound T")`, either half empty when
    /// there's nothing to show.
    fn juxtaposed_generic_suffix(
        &self,
        type_parameters: &[TypeParameterPattern],
        trait_bounds: &[TraitBound],
        subtype_bounds: &[SubtypeBound],
        equality_bounds: &[staple_syntax::EqualityBound],
    ) -> (String, String) {
        let parameters = self.parameter_names(type_parameters).join(" ");
        let parameters = if parameters.is_empty() {
            String::new()
        } else {
            format!(" {parameters}")
        };
        let where_clause = self.where_clause(trait_bounds, subtype_bounds, equality_bounds);
        (parameters, where_clause)
    }

    fn type_signature(&self, id: TypeId, from_syntax: SyntaxId) -> Option<String> {
        let resolved = self.typed.resolved();
        let declaration = resolved.type_declarations().get(&id)?;
        let from_module = resolved
            .module_for_syntax(from_syntax)
            .unwrap_or_else(|| resolved.program().entry());
        // A `from` type's source is part of its public introduction
        // relationship, so it is shown even where projection is private.
        let representation_is_visible = matches!(
            declaration.kind(),
            TypeDeclarationKind::Alias | TypeDeclarationKind::From
        ) || resolved.representation_visible_from(id, from_module);
        let (effect_parameter, ordinary_parameters) =
            match declaration.type_parameters.split_first() {
                Some((TypeParameterPattern::Effect(binding), rest)) => {
                    (format!("{{{}}}", binding.name), rest)
                }
                _ => (String::new(), declaration.type_parameters.as_slice()),
            };
        let parameters = self
            .bracketed_generic_prefix(
                ordinary_parameters,
                &declaration.trait_bounds,
                &declaration.subtype_bounds,
                &declaration.equality_bounds,
            )
            .trim_end()
            .to_owned();
        let head = format!("type {}{effect_parameter}{parameters}", declaration.name);
        // A singleton type has no representation to reveal.
        if declaration.kind() == TypeDeclarationKind::Singleton {
            return Some(head);
        }
        // An opaque declaration has no representation by construction; the
        // marker itself is the whole body and is visible everywhere.
        if declaration.kind() == TypeDeclarationKind::Opaque {
            return Some(format!("{head} opaque"));
        }
        // The representation exists but isn't reachable from the hovering
        // module, so stand in an elision for it rather than dropping the body.
        if !representation_is_visible {
            return Some(format!("{head} wrap /* … */"));
        }
        let representation = declaration
            .underlying()
            .map(|ty| ty.to_string())
            .unwrap_or_else(|| match declaration.kind() {
                TypeDeclarationKind::Opaque => "opaque".to_owned(),
                TypeDeclarationKind::Singleton => "()".to_owned(),
                TypeDeclarationKind::Alias
                | TypeDeclarationKind::Wrapper
                | TypeDeclarationKind::From => "...".to_owned(),
            });
        let marker = match declaration.kind() {
            TypeDeclarationKind::Alias => "= ",
            TypeDeclarationKind::Wrapper => match declaration.representation_visibility() {
                Visibility::Public => "wrap pub ",
                Visibility::Package => "wrap pub(package) ",
                Visibility::Private => "wrap ",
            },
            TypeDeclarationKind::From => match declaration.representation_visibility() {
                Visibility::Public => "from pub ",
                Visibility::Package => "from pub(package) ",
                Visibility::Private => "from ",
            },
            TypeDeclarationKind::Opaque | TypeDeclarationKind::Singleton => "",
        };
        Some(format!("{head} {marker}{representation}"))
    }

    /// Hovers over the namespace/type segments of a resolved qualified
    /// access chain's receiver, e.g. `std` and `io` in `std.io.println`, or
    /// `List` in `List.push` (a companion access: hovers as the owning
    /// type, not the companion submodule).
    fn qualified_receiver(&mut self, expression: &Expression) {
        let resolved = self.typed.resolved();
        match expression {
            Expression::Name(name) if name.name == "package" => {
                // The `package` root hovers as the package itself, the same
                // as a `use package.…` path's leading segment.
                let program = resolved.program();
                let docs = program
                    .package_root()
                    .map(|root| program.module(root).syntax.docs.clone())
                    .unwrap_or_default();
                self.named_with_docs(
                    &name.syntax,
                    &name.name,
                    format!("package {}", program.package_name()),
                    docs,
                    None,
                );
            }
            Expression::Name(name) => {
                if let Some(module) = resolved.namespace_for(name.syntax.id) {
                    self.namespace_segment(&name.syntax, &name.name, module);
                }
            }
            Expression::Access(access) => {
                self.qualified_receiver(&access.value);
                if let Accessor::Name(member) = &access.accessor
                    && let Some(module) = resolved.namespace_for(access.syntax.id)
                {
                    self.namespace_segment(&access.syntax, member, module);
                }
            }
            _ => {}
        }
    }

    fn namespace_segment(&mut self, syntax: &Syntax, name: &str, module: ModuleId) {
        let resolved = self.typed.resolved();
        if let Some(ty) = resolved.companion_type_for_module(module) {
            if let Some(signature) = self.type_signature(ty, syntax.id) {
                let docs = resolved
                    .type_declarations()
                    .get(&ty)
                    .map(|declaration| declaration.docs.clone())
                    .unwrap_or_default();
                let module_label = self.definition_module_label(DefinitionId::Type(ty));
                self.named_last_with_docs(syntax, name, signature, docs, module_label);
            }
            return;
        }
        let docs = resolved
            .program()
            .modules()
            .iter()
            .flat_map(|source| &source.syntax.items)
            .find_map(|item| match item {
                Item::Submodule(submodule)
                    if resolved.program().child_module(submodule.syntax.id) == Some(module) =>
                {
                    Some(submodule.docs.clone())
                }
                _ => None,
            })
            .unwrap_or_else(|| resolved.program().module(module).syntax.docs.clone());
        let module_label = self.module_id_label(module);
        self.named_last_with_docs(syntax, name, format!("mod {name}"), docs, module_label);
    }

    fn block_item(&mut self, item: &Item) {
        match item {
            Item::Binding(binding) => self.binding(binding),
            Item::PatternBinding(binding) => {
                self.pattern(&binding.pattern);
                self.expression(&binding.value);
            }
            Item::Assignment(assignment) => {
                self.expression(&assignment.target);
                self.expression(&assignment.value);
            }
            Item::Return(return_) => self.expression(&return_.value),
            Item::Break(break_) => {
                if let Some(value) = &break_.value {
                    self.expression(value);
                }
            }
            Item::Continue(_) => {}
            Item::Expression(expression) => self.expression(expression),
            Item::Submodule(submodule) => {
                for item in &submodule.module.items {
                    self.item(item);
                }
            }
            Item::TypeDeclaration(declaration) => self.type_declaration(declaration),
            Item::UseDeclaration(declaration) => self.use_declaration(declaration),
            _ => {}
        }
    }

    fn implementation_member_type(
        &self,
        implementation: &TraitImplementation,
        member: &ImplementationMember,
    ) -> Option<String> {
        let resolved = self.typed.resolved();
        let implementation = resolved
            .trait_implementations()
            .iter()
            .find(|resolved| resolved.syntax == implementation.syntax.id)?;
        let (_, function) = implementation.methods.iter().find(|(method, _)| {
            resolved
                .trait_method(**method)
                .is_some_and(|declaration| declaration.name == member.name)
        })?;
        self.typed
            .display_type_of_function(*function)
            .cloned()
            .map(|value| CheckedType::Function(Box::new(value)))
            .map(|value_type| self.display_type(&value_type))
    }

    fn display_type(&self, value_type: &CheckedType) -> String {
        let resolved = self.typed.resolved();
        let mut names = resolved
            .type_declarations()
            .iter()
            .filter_map(|(id, declaration)| {
                let internal = resolved.type_name(*id)?;
                (internal != declaration.name).then_some((internal, declaration.name.as_str()))
            })
            .collect::<Vec<_>>();
        names.sort_unstable_by_key(|(internal, _)| std::cmp::Reverse(internal.len()));

        let mut displayed = value_type.to_string();
        for (internal, source) in names {
            displayed = displayed.replace(internal, source);
        }
        displayed
    }

    fn binding(&mut self, binding: &Binding) {
        if let Some(info) = self
            .typed
            .resolved()
            .compile_time_binding_for(binding.syntax.id)
        {
            self.named(&binding.syntax, &binding.name, compile_time_signature(info));
        }
        let value_type = self
            .typed
            .symbol_for(binding.syntax.id)
            .and_then(|symbol| self.typed.display_type_of_symbol(symbol))
            .or_else(|| {
                binding
                    .value
                    .as_ref()
                    .and_then(|value| self.typed.display_type_of_expression(value.syntax().id))
            })
            .map(|value_type| self.display_type(value_type));
        if let Some(value_type) = value_type {
            let prefix = binding.declaration_prefix();
            let generics = self.bracketed_generic_prefix(
                &binding.all_type_parameters(),
                &binding.all_trait_bounds(),
                &binding.all_subtype_bounds(),
                &binding.all_equality_bounds(),
            );
            let docs = self
                .typed
                .symbol_for(binding.syntax.id)
                .and_then(|symbol| self.declarations.get(&symbol))
                .map(|declaration| declaration.docs.clone())
                .unwrap_or_else(|| binding.docs.clone());
            let module = self.module_label(binding.syntax.id);
            self.named_with_docs(
                &binding.syntax,
                &binding.name,
                format!("{prefix} {}: {generics}{value_type}", binding.name),
                docs,
                module,
            );
        }
        for parameter in &binding.all_type_parameters() {
            self.type_parameter(parameter);
        }
        for bound in &binding.all_trait_bounds() {
            self.trait_bound(bound);
        }
        if let Some(annotation) = &binding.annotation {
            self.ty(annotation);
        }
        if let Some(value) = &binding.value {
            self.expression(value);
        }
    }

    fn expression(&mut self, expression: &Expression) {
        if let Some(info) = self
            .typed
            .resolved()
            .macro_invocation_for(expression.syntax().id)
        {
            let module = self.syntax_module_label(info.declaration);
            match expression {
                Expression::Name(name) => self.named_with_docs(
                    &name.syntax,
                    &name.name,
                    macro_signature(info),
                    info.docs.clone(),
                    module,
                ),
                Expression::Access(access) => {
                    if let Accessor::Name(name) = &access.accessor {
                        self.named_last_with_docs(
                            &access.syntax,
                            name,
                            macro_signature(info),
                            info.docs.clone(),
                            module,
                        );
                    }
                }
                Expression::Quote(quote) => self.named_last_with_docs(
                    &quote.syntax,
                    quote.kind.name(),
                    macro_signature(info),
                    info.docs.clone(),
                    module,
                ),
                _ => {}
            }
        }
        if let Some(info) = self
            .typed
            .resolved()
            .compile_time_binding_for(expression.syntax().id)
        {
            let signature = compile_time_signature(info);
            let instantiation = self.syntax_constructor_instantiation(info);
            match expression {
                Expression::Name(name) => self.named_with_instantiation(
                    &name.syntax,
                    &name.name,
                    signature,
                    instantiation,
                ),
                Expression::Splice(splice) => self.named(&splice.syntax, &splice.name, signature),
                _ => {}
            }
        }
        // A macro's own body is never type-checked as ordinary code, so an
        // occurrence there (e.g. a reference to an outer helper function)
        // never gets a `type_of_expression` entry even though the name it
        // refers to resolves fine. Fall back to the referenced symbol's own
        // declared type so hover still has something to show.
        let method_syntax = match expression {
            Expression::TypeApplication(application) => application.value.syntax().id,
            _ => expression.syntax().id,
        };
        let selected_method = self
            .typed
            .trait_dispatch_for(expression.syntax().id)
            .or_else(|| self.typed.trait_dispatch_for(method_syntax))
            .map(|dispatch| dispatch.method)
            .or_else(|| {
                self.typed
                    .symbol_for(expression.syntax().id)
                    .is_none()
                    .then(|| {
                        self.typed
                            .resolved()
                            .trait_methods_for_expression(method_syntax)
                            .first()
                            .copied()
                    })
                    .flatten()
            });
        let expression_type = self
            .typed
            .display_type_of_expression(expression.syntax().id)
            .cloned()
            .or_else(|| {
                self.typed
                    .symbol_for(expression.syntax().id)
                    .and_then(|symbol| {
                        self.typed
                            .display_type_of_symbol(symbol)
                            .cloned()
                            .or_else(|| self.typed.declared_type_of_symbol(symbol))
                    })
            })
            .or_else(|| {
                selected_method
                    .and_then(|method| self.typed.scheme_of_trait_member(method))
                    .cloned()
                    .map(|scheme| CheckedType::Forall(Box::new(scheme)))
            });
        if let Some(value_type) = expression_type.as_ref() {
            let value_type = self.display_type(value_type);
            let symbol = self.typed.symbol_for(expression.syntax().id);
            // A real `let`/`def` declaration, or — for a type constructor used
            // as a value (`Box 32`) — a synthetic one built from the type's
            // own declaration so the hover reads `Box: <T> T -> Box<T>`.
            let declaration = symbol
                .and_then(|symbol| self.declarations.get(&symbol))
                .cloned()
                .or_else(|| symbol.and_then(|symbol| self.constructor_declaration(symbol)));
            // The declared (generic) type of the referenced binding, so a
            // generic function or constructor hovers as its declared
            // signature with the instantiation noted below it rather than
            // only the instantiated type.
            let declared_type = symbol
                .and_then(|symbol| self.typed.display_type_of_symbol(symbol))
                .map(|ty| self.display_type(ty));
            let trait_member = selected_method.and_then(|method| {
                self.typed
                    .resolved()
                    .trait_method(method)
                    .map(|member| (method, member))
            });
            let instantiation = declaration.as_ref().and_then(|declaration| {
                if matches!(expression_type, Some(CheckedType::Forall(_))) {
                    return None;
                }
                let declared = declared_type.as_deref()?;
                declaration
                    .is_instantiation(declared, &value_type)
                    .then(|| declaration.instantiated_signature(&value_type))
            });
            let signature = declaration
                .as_ref()
                .map(|declaration| match &declared_type {
                    Some(declared) if declaration.is_instantiation(declared, &value_type) => {
                        declaration.declared_signature(declared)
                    }
                    _ => declaration.signature(&value_type),
                })
                .or_else(|| {
                    trait_member.map(|(method, member)| {
                        self.trait_member_signature(method, &member.name, &value_type)
                    })
                })
                .unwrap_or(value_type);
            let signature = if let Expression::Char(c) = expression {
                staple_syntax::string_literal::decode_char(&c.literal)
                    .map(|c| format!("{signature} (U+{:04X})", c as u32))
                    .unwrap_or(signature)
            } else {
                signature
            };
            let docs = declaration
                .as_ref()
                .map(|declaration| declaration.docs.clone())
                .or_else(|| trait_member.map(|(_, member)| member.docs.clone()))
                .unwrap_or_default();
            let module = self.module_label(expression.syntax().id).or_else(|| {
                self.typed
                    .resolved()
                    .trait_methods_for_expression(method_syntax)
                    .first()
                    .and_then(|method| self.typed.resolved().trait_for_method(*method))
                    .and_then(|trait_id| {
                        self.definition_module_label(DefinitionId::Trait(trait_id))
                    })
            });
            self.syntax_with_docs(expression.syntax(), signature, docs, module, instantiation);
        }
        match expression {
            Expression::Function(function) => {
                if let Some(g) = &function.generics {
                    for parameter in &g.parameters {
                        self.type_parameter(parameter);
                    }
                    for bound in &g.trait_bounds {
                        self.trait_bound(bound);
                    }
                    for bound in &g.equality_bounds {
                        self.ty(&bound.left);
                        self.ty(&bound.right);
                    }
                    for bound in &g.subtype_bounds {
                        self.ty(&bound.supertype);
                    }
                }
                self.pattern(&function.pattern);
                if let Some(effects) = &function.effect_lower_bound {
                    for resource in &effects.resources {
                        self.ty(&resource.value_type);
                    }
                }
                self.expression(&function.body);
            }
            Expression::TypeApplication(application) => {
                self.expression(&application.value);
                for argument in &application.arguments {
                    self.ty(argument);
                }
            }
            Expression::TypeAscription(ascription) => {
                self.expression(&ascription.value);
                self.ty(&ascription.ty);
            }
            Expression::Match(match_) => {
                self.expression(&match_.subject);
                for arm in &match_.arms {
                    self.pattern(&arm.pattern);
                    self.expression(&arm.body);
                }
            }
            Expression::Loop(loop_) => {
                for item in &loop_.body.items {
                    self.item(item);
                }
            }
            Expression::Coro(coro) => {
                for item in &coro.body.items {
                    self.item(item);
                }
            }
            Expression::Await(await_) => self.expression(&await_.operand),
            Expression::Resource(resource) => self.ty(&resource.resource),
            Expression::With(with) => {
                self.ty(&with.resource);
                self.expression(&with.value);
                for item in &with.body.items {
                    self.item(item);
                }
            }
            Expression::Block(block) => {
                for item in &block.items {
                    self.item(item);
                }
            }
            Expression::Product(product) => {
                for element in &product.elements {
                    self.expression(&element.value);
                    if let Some(name) = &element.name
                        && let Some(value_type) = self
                            .typed
                            .display_type_of_expression(element.value.syntax().id)
                    {
                        self.named(&element.syntax, name, self.display_type(value_type));
                    }
                }
            }
            Expression::RepeatedProduct(repeated) => {
                self.expression(&repeated.value);
                self.ty(&repeated.count);
            }
            Expression::StringTemplate(value) => {
                for part in &value.parts {
                    if let StringTemplatePart::Interpolation(value) = part {
                        self.expression(&value.expression);
                    }
                }
            }
            Expression::Call(call) => {
                self.expression(&call.callee);
                self.expression(&call.argument);
            }
            Expression::Access(access) => {
                if let Accessor::Method(name) = &access.accessor
                    && let Some(value_type) =
                        self.typed.display_type_of_expression(access.syntax.id)
                {
                    self.named_last(&access.syntax, name, self.display_type(value_type));
                } else if !self
                    .typed
                    .resolved()
                    .trait_methods_for_expression(access.syntax.id)
                    .is_empty()
                {
                    // A qualified trait member access, e.g.
                    // `ToString.to_string`: the receiver never gets a
                    // checked type of its own, so hover it as the trait
                    // itself instead of falling through to nothing.
                    if let Expression::Name(trait_name) = access.value.as_ref()
                        && let Some(trait_id) =
                            self.typed.resolved().trait_for(trait_name.syntax.id)
                    {
                        self.trait_name_hover(&trait_name.syntax, &trait_name.name, trait_id);
                    } else {
                        self.expression(&access.value);
                    }
                } else if self.typed.resolved().symbol_for(access.syntax.id).is_some() {
                    // A resolved qualified path (namespace member or type
                    // companion member): the receiver never gets a checked
                    // type of its own (typechecking returns early once the
                    // whole chain resolves), so give it a dedicated hover
                    // entry instead of falling through to the generic
                    // type-of-expression path above, which only covers the
                    // outermost node.
                    self.qualified_receiver(&access.value);
                } else {
                    self.expression(&access.value);
                }
            }
            Expression::Index(index) => {
                self.expression(&index.value);
                self.expression(&index.index);
            }
            Expression::Unary(unary) => {
                self.expression(&unary.operand);
            }
            Expression::Try(unary) => {
                self.expression(&unary.operand);
            }
            Expression::Conversion(conversion) => {
                self.expression(&conversion.value);
                self.ty(&conversion.ty);
            }
            Expression::Binary(binary) => {
                self.expression(&binary.left);
                self.expression(&binary.right);
            }
            Expression::Pipe(binary) => {
                self.expression(&binary.receiver);
                self.expression(&binary.stage);
            }
            Expression::Logical(logical) => {
                self.expression(&logical.left);
                self.expression(&logical.right);
                self.ty(&logical.bool_type);
            }
            Expression::SyntaxArgument(_) | Expression::VisibilityArgument(_) => {}
            Expression::Quote(quote) => match &quote.template {
                QuoteTemplate::Expression(expression) => self.expression(expression),
                QuoteTemplate::Item(item) => self.item(item),
                QuoteTemplate::Items(items) => items.iter().for_each(|item| self.item(item)),
                QuoteTemplate::Raw => {}
            },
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

    fn pattern(&mut self, pattern: &Pattern) {
        if let Some(info) = self
            .typed
            .resolved()
            .compile_time_binding_for(pattern.syntax().id)
        {
            let signature = compile_time_signature(info);
            match pattern {
                Pattern::Binding(binding) => self.named(&binding.syntax, &binding.name, signature),
                Pattern::Splice(splice) => self.named(&splice.syntax, &splice.name, signature),
                _ => {}
            }
        }
        if let Some(value_type) = self.typed.display_type_of_pattern(pattern.syntax().id) {
            let value_type = self.display_type(value_type);
            self.syntax(pattern.syntax(), value_type.clone());
            if let Pattern::Binding(binding) = pattern {
                let signature = self
                    .typed
                    .symbol_for(binding.syntax.id)
                    .and_then(|symbol| self.declarations.get(&symbol))
                    .map(|declaration| declaration.signature(&value_type))
                    .unwrap_or_else(|| format!("{}: {value_type}", binding.name));
                self.named(&binding.syntax, &binding.name, signature);
            }
        }
        match pattern {
            Pattern::At(at) => {
                self.pattern(&Pattern::Binding(Box::new(at.binding.as_ref().clone())));
                self.pattern(&at.pattern);
            }
            Pattern::Product(product) => {
                for element in &product.elements {
                    self.pattern(element);
                }
                if let Some(annotation) = &product.annotation {
                    self.ty(annotation);
                }
            }
            Pattern::Nominal(nominal) => {
                if let Some(id) = self.typed.resolved().type_for_pattern(nominal.syntax.id)
                    && let Some(signature) = self.type_signature(id, nominal.syntax.id)
                {
                    let docs = self
                        .typed
                        .resolved()
                        .type_declarations()
                        .get(&id)
                        .map(|declaration| declaration.docs.clone())
                        .unwrap_or_default();
                    let module = self.definition_module_label(DefinitionId::Type(id));
                    self.named_with_docs(&nominal.syntax, &nominal.name, signature, docs, module);
                }
                if let Some(annotation) = &nominal.annotation {
                    self.ty(annotation);
                }
                self.pattern(&nominal.argument);
            }
            Pattern::Binding(binding) => self.ty(&binding.ty),
            Pattern::Wildcard(wildcard) => self.ty(&wildcard.ty),
            Pattern::StringLiteral(_) | Pattern::CharLiteral(_) | Pattern::Splice(_) => {}
        }
    }

    fn type_parameter(&mut self, parameter: &TypeParameterPattern) {
        match parameter {
            TypeParameterPattern::Binding(binding) => {
                let id = self.typed.resolved().type_parameter_for(binding.syntax.id);
                self.type_parameter_hover(&binding.syntax, &binding.name, id);
            }
            TypeParameterPattern::Effect(binding) => self.named(
                &binding.syntax,
                &binding.name,
                format!("<effect parameter> {}", binding.name),
            ),
            TypeParameterPattern::Product(product) => {
                for element in &product.elements {
                    self.type_parameter(element);
                }
            }
            TypeParameterPattern::Splice(_) => {}
        }
    }

    /// A type parameter hovers as its declaring function or type's path on the
    /// leading line and as its name (with bounds) in the signature:
    ///
    /// ```text
    /// example.identity
    /// T where Copy T
    /// ```
    fn type_parameter_hover(&mut self, syntax: &Syntax, name: &str, id: Option<TypeParameterId>) {
        let signature = format!(
            "{name}{}",
            id.and_then(|id| self.parameter_bounds.get(&id))
                .map_or("", String::as_str)
        );
        let module = id
            .and_then(|id| self.parameter_owners.get(&id).cloned())
            .or_else(|| {
                id.and_then(|id| self.definition_module_label(DefinitionId::TypeParameter(id)))
            });
        self.named_with_docs(syntax, name, signature, Vec::new(), module);
    }

    fn trait_bound(&mut self, bound: &TraitBound) {
        if let Some(id) = self.typed.resolved().trait_for(bound.syntax.id) {
            self.trait_name_hover(&bound.syntax, &bound.trait_name.name, id);
        }
        for argument in &bound.arguments {
            self.ty(argument);
        }
    }

    fn trait_name_hover(&mut self, syntax: &Syntax, name: &str, trait_id: TraitId) {
        if let Some(resolved) = self.typed.resolved().traits().get(&trait_id) {
            let declaration = &resolved.declaration;
            let (parameters, where_clause) = self.juxtaposed_generic_suffix(
                declaration.explicit_type_parameters(),
                &declaration.prerequisites,
                &declaration.subtype_bounds,
                &declaration.equality_bounds,
            );
            let module = self.definition_module_label(DefinitionId::Trait(trait_id));
            self.named_with_docs(
                syntax,
                name,
                format!("trait {}{parameters}{where_clause}", declaration.name),
                declaration.docs.clone(),
                module,
            );
        }
    }

    /// Formats a trait member hover as `Trait.member: Type`, falling back
    /// to a bare `<trait member> member: Type` when the owning trait can't
    /// be recovered.
    fn trait_member_signature(
        &self,
        method: TraitMethodId,
        member_name: &str,
        annotation: &str,
    ) -> String {
        let scheme = self
            .typed
            .scheme_of_trait_member(method)
            .map(ToString::to_string);
        let annotation = scheme.as_deref().unwrap_or(annotation);
        if let Some(resolved) = self
            .typed
            .resolved()
            .trait_for_method(method)
            .and_then(|trait_id| self.typed.resolved().traits().get(&trait_id))
        {
            format!("{}.{member_name}: {annotation}", resolved.declaration.name)
        } else {
            format!("<trait member> {member_name}: {annotation}")
        }
    }

    fn ty(&mut self, ty: &Type) {
        match ty {
            Type::Forall(ty) => {
                for parameter in &ty.generics.parameters {
                    self.type_parameter(parameter);
                }
                for bound in &ty.generics.trait_bounds {
                    self.trait_bound(bound);
                }
                for bound in &ty.generics.equality_bounds {
                    self.ty(&bound.left);
                    self.ty(&bound.right);
                }
                for bound in &ty.generics.subtype_bounds {
                    self.ty(&bound.supertype);
                }
                self.ty(&ty.body);
            }

            Type::Named(named) => {
                if let Some(id) = self.typed.resolved().type_for(named.syntax.id)
                    && let Some(signature) = self.type_signature(id, named.syntax.id)
                {
                    let docs = self
                        .typed
                        .resolved()
                        .type_declarations()
                        .get(&id)
                        .map(|declaration| declaration.docs.clone())
                        .unwrap_or_default();
                    let module = self.definition_module_label(DefinitionId::Type(id));
                    self.named_with_docs(&named.syntax, &named.name, signature, docs, module);
                } else if let Some(id) = self.typed.resolved().type_parameter_for(named.syntax.id) {
                    self.type_parameter_hover(&named.syntax, &named.name, Some(id));
                }
            }
            Type::Product(product) => {
                for element in &product.elements {
                    if matches!(element.ty, Type::Forall(_))
                        && let Some(name) = &element.name
                    {
                        self.named(&element.syntax, name, format!("{name}: {}", element.ty));
                    }
                    self.ty(&element.ty);
                }
            }
            Type::Sum(sum) => {
                for alternative in &sum.alternatives {
                    self.ty(alternative);
                }
            }
            Type::Function(function) => {
                self.ty(&function.parameter);
                for resource in &function.effects.resources {
                    self.ty(&resource.value_type);
                }
                self.ty(&function.result);
            }
            Type::Application(application) => {
                self.ty(&application.callee);
                self.ty(&application.argument);
            }
            Type::EffectApplication(application) => {
                self.ty(&application.callee);
                for resource in &application.effects.resources {
                    self.ty(&resource.value_type);
                }
            }
            Type::Array(array) => {
                self.ty(&array.element);
                self.ty(&array.count);
            }
            Type::Inferred(_)
            | Type::NumberLiteral(_)
            | Type::StringLiteral(_)
            | Type::Splice(_) => {}
        }
    }

    fn syntax(&mut self, syntax: &Syntax, signature: String) {
        let module = self.module_label(syntax.id);
        self.syntax_with_docs(syntax, signature, Vec::new(), module, None);
    }

    fn syntax_with_docs(
        &mut self,
        syntax: &Syntax,
        signature: String,
        documentation: Vec<String>,
        module: Option<String>,
        instantiation: Option<String>,
    ) {
        if let Some(range) = crate::lsp::source_projection::syntax_range(syntax, self.path) {
            self.entries.push(HoverEntry {
                range,
                signature,
                documentation,
                module,
                instantiation,
            });
        }
    }

    fn named(&mut self, syntax: &Syntax, name: &str, signature: String) {
        let module = self.module_label(syntax.id);
        self.named_with_docs(syntax, name, signature, Vec::new(), module);
    }

    fn named_with_instantiation(
        &mut self,
        syntax: &Syntax,
        name: &str,
        signature: String,
        instantiation: Option<String>,
    ) {
        let module = self.module_label(syntax.id);
        if let Some(range) =
            crate::lsp::source_projection::named_range(syntax, name, false, self.path)
        {
            self.entries.push(HoverEntry {
                range,
                signature,
                documentation: Vec::new(),
                module,
                instantiation,
            });
        }
    }

    /// For a compile-time syntax constructor (`Sequence`, `Separated`, …) used
    /// inside a macro body: the instantiated form of its declared signature,
    /// obtained by substituting the constructor's type parameters with the
    /// arguments of the enclosing macro's declared result type. `None` unless
    /// that result type is an application of this same constructor.
    fn syntax_constructor_instantiation(&self, info: &CompileTimeBindingInfo) -> Option<String> {
        if info.kind != CompileTimeBindingKind::Builtin {
            return None;
        }
        let display = info.type_display.as_deref()?;
        // `<Element> repr -> Result` — split off the bracketed parameter list.
        let rest = display.strip_prefix('<')?;
        let (parameters, body) = rest.split_once("> ")?;
        let parameters = parameters.split_whitespace().collect::<Vec<_>>();
        if parameters.is_empty() {
            return None;
        }
        let (head, arguments) = type_head_and_arguments(self.macro_result.as_ref()?);
        if head != info.name || arguments.len() != parameters.len() {
            return None;
        }
        let mut instantiated = body.to_owned();
        for (parameter, argument) in parameters.iter().zip(&arguments) {
            instantiated = replace_type_word(&instantiated, parameter, argument);
        }
        Some(format!("{}: {instantiated}", info.name))
    }

    fn named_with_docs(
        &mut self,
        syntax: &Syntax,
        name: &str,
        signature: String,
        documentation: Vec<String>,
        module: Option<String>,
    ) {
        if let Some(range) =
            crate::lsp::source_projection::named_range(syntax, name, false, self.path)
        {
            self.entries.push(HoverEntry {
                range,
                signature,
                documentation,
                module,
                instantiation: None,
            });
        }
    }

    fn named_last(&mut self, syntax: &Syntax, name: &str, signature: String) {
        let module = self.module_label(syntax.id);
        self.named_last_with_docs(syntax, name, signature, Vec::new(), module);
    }

    fn named_last_with_docs(
        &mut self,
        syntax: &Syntax,
        name: &str,
        signature: String,
        documentation: Vec<String>,
        module: Option<String>,
    ) {
        if let Some(range) =
            crate::lsp::source_projection::named_range(syntax, name, true, self.path)
        {
            self.entries.push(HoverEntry {
                range,
                signature,
                documentation,
                module,
                instantiation: None,
            });
        }
    }

    /// A synthetic `Declaration` for a type constructor used as a value, so a
    /// use of it (`Box 32`) hovers as `Box: <T> T -> Box<T>` with the
    /// instantiation noted below, mirroring a generic `def`. The constructor
    /// itself has no `let`/`def` keyword, hence no prefix.
    fn constructor_declaration(&self, symbol: SymbolId) -> Option<Declaration> {
        let id = self.typed.resolved().constructor_type(symbol)?;
        let declaration = self.typed.resolved().type_declarations().get(&id)?;
        let generics = self.bracketed_generic_prefix(
            &declaration.type_parameters,
            &declaration.trait_bounds,
            &declaration.subtype_bounds,
            &declaration.equality_bounds,
        );
        Some(Declaration {
            prefix: None,
            name: declaration.name.clone(),
            docs: declaration.docs.clone(),
            generics,
        })
    }

    /// The `use`-path-style name of the module that defines whatever the given
    /// syntax node refers to — a value binding (module-level only), a named
    /// type, a trait, or a macro. `None` for locals, parameters, and anything
    /// that doesn't resolve to a nameable definition. Used as the default for
    /// every hover entry; declaration and `use`-import sites override it.
    fn module_label(&self, syntax_id: SyntaxId) -> Option<String> {
        let resolved = self.typed.resolved();
        if let Some(symbol) = self.typed.symbol_for(syntax_id) {
            if !resolved.is_module_symbol(symbol) {
                return None;
            }
            return resolved
                .program()
                .module_dotted_name(resolved.symbol_module(symbol)?);
        }
        if let Some(id) = resolved
            .type_for(syntax_id)
            .or_else(|| resolved.type_for_pattern(syntax_id))
        {
            return self.definition_module_label(DefinitionId::Type(id));
        }
        if let Some(id) = resolved.trait_for(syntax_id) {
            return self.definition_module_label(DefinitionId::Trait(id));
        }
        if let Some(info) = resolved
            .macro_invocation_for(syntax_id)
            .or_else(|| resolved.macro_definition_for(syntax_id))
        {
            return self.syntax_module_label(info.declaration);
        }
        None
    }

    /// The dotted module name for a resolved definition.
    fn definition_module_label(&self, definition: DefinitionId) -> Option<String> {
        let resolved = self.typed.resolved();
        resolved
            .program()
            .module_dotted_name(resolved.definition_module(definition)?)
    }

    /// The dotted name of the module a declaration node lives in (which, for a
    /// declaration, is its defining module).
    fn syntax_module_label(&self, syntax_id: SyntaxId) -> Option<String> {
        let resolved = self.typed.resolved();
        resolved
            .program()
            .module_dotted_name(resolved.module_for_syntax(syntax_id)?)
    }

    /// The dotted name of a module identified directly.
    fn module_id_label(&self, module: ModuleId) -> Option<String> {
        self.typed.resolved().program().module_dotted_name(module)
    }

    /// The dotted name of the child module a `mod` / `companion` header
    /// introduces.
    fn child_module_label(&self, submodule_syntax: SyntaxId) -> Option<String> {
        let module = self
            .typed
            .resolved()
            .program()
            .child_module(submodule_syntax)?;
        self.module_id_label(module)
    }

    /// The dotted source-module name for a name pulled in by a `use`
    /// declaration.
    fn import_module_label(&self, use_syntax: SyntaxId, imported_name: &str) -> Option<String> {
        let resolved = self.typed.resolved();
        resolved
            .import_definitions(use_syntax, imported_name)
            .iter()
            .find_map(|definition| self.definition_module_label(*definition))
    }

    fn register_generic_parameters(&mut self, generics: &GenericParameters, owner: Option<&str>) {
        self.register_type_parameters(
            &generics.parameters,
            &generics.trait_bounds,
            &generics.subtype_bounds,
            &generics.equality_bounds,
            owner,
        );
    }

    fn register_type_parameters(
        &mut self,
        parameters: &[TypeParameterPattern],
        trait_bounds: &[TraitBound],
        subtype_bounds: &[SubtypeBound],
        equality_bounds: &[staple_syntax::EqualityBound],
        owner: Option<&str>,
    ) {
        for parameter in parameters {
            self.register_type_parameter(
                parameter,
                trait_bounds,
                subtype_bounds,
                equality_bounds,
                owner,
            );
        }
    }

    fn register_type_parameter(
        &mut self,
        parameter: &TypeParameterPattern,
        trait_bounds: &[TraitBound],
        subtype_bounds: &[SubtypeBound],
        equality_bounds: &[staple_syntax::EqualityBound],
        owner: Option<&str>,
    ) {
        match parameter {
            TypeParameterPattern::Binding(binding) => {
                let Some(id) = self.typed.resolved().type_parameter_for(binding.syntax.id) else {
                    return;
                };
                // The resolved declaration is visited before the editor-owned
                // copy, so the first owner wins; a later, less complete label
                // must not replace it.
                if let Some(owner) = owner {
                    self.parameter_owners
                        .entry(id)
                        .or_insert_with(|| owner.to_owned());
                }
                let bounds = self.type_parameter_bounds(
                    &binding.name,
                    trait_bounds,
                    subtype_bounds,
                    equality_bounds,
                );
                if !bounds.is_empty() {
                    self.parameter_bounds
                        .insert(id, format!(" where {}", bounds.join(", ")));
                }
            }
            TypeParameterPattern::Product(product) => {
                for element in &product.elements {
                    self.register_type_parameter(
                        element,
                        trait_bounds,
                        subtype_bounds,
                        equality_bounds,
                        owner,
                    );
                }
            }
            TypeParameterPattern::Effect(_) | TypeParameterPattern::Splice(_) => {}
        }
    }

    fn type_parameter_bounds(
        &self,
        name: &str,
        trait_bounds: &[TraitBound],
        subtype_bounds: &[SubtypeBound],
        equality_bounds: &[staple_syntax::EqualityBound],
    ) -> Vec<String> {
        let mentions = |ty: &Type| {
            ty.to_string()
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .any(|part| part == name)
        };
        let mut bounds = trait_bounds
            .iter()
            .filter(|bound| bound.arguments.iter().any(mentions))
            .map(|bound| {
                format!(
                    "{} {}",
                    bound.trait_name.name,
                    bound
                        .arguments
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(" ")
                )
            })
            .collect::<Vec<_>>();
        bounds.extend(
            subtype_bounds
                .iter()
                .filter(|bound| bound.parameter.name == name)
                .map(|bound| format!("{} <: {}", bound.parameter.name, bound.supertype)),
        );
        bounds.extend(
            equality_bounds
                .iter()
                .filter(|bound| mentions(&bound.left) || mentions(&bound.right))
                .map(|bound| format!("{} = {}", bound.left, bound.right)),
        );
        bounds
    }

    /// Registers the parameters of every `forall` nested in a type, so they
    /// point at the declaration that introduces them (for example a type
    /// alias whose body is a generic function type).
    fn collect_type_parameter_declarations(&mut self, ty: &Type, owner: Option<&str>) {
        match ty {
            Type::Forall(forall) => {
                self.register_generic_parameters(&forall.generics, owner);
                self.collect_type_parameter_declarations(&forall.body, owner);
            }
            Type::Product(product) => {
                for element in &product.elements {
                    self.collect_type_parameter_declarations(&element.ty, owner);
                }
            }
            Type::Sum(sum) => {
                for alternative in &sum.alternatives {
                    self.collect_type_parameter_declarations(alternative, owner);
                }
            }
            Type::Function(function) => {
                self.collect_type_parameter_declarations(&function.parameter, owner);
                for resource in &function.effects.resources {
                    self.collect_type_parameter_declarations(&resource.value_type, owner);
                }
                self.collect_type_parameter_declarations(&function.result, owner);
            }
            Type::Application(application) => {
                self.collect_type_parameter_declarations(&application.callee, owner);
                self.collect_type_parameter_declarations(&application.argument, owner);
            }
            Type::EffectApplication(application) => {
                self.collect_type_parameter_declarations(&application.callee, owner);
                for resource in &application.effects.resources {
                    self.collect_type_parameter_declarations(&resource.value_type, owner);
                }
            }
            Type::Array(array) => {
                self.collect_type_parameter_declarations(&array.element, owner);
                self.collect_type_parameter_declarations(&array.count, owner);
            }
            Type::Inferred(_)
            | Type::NumberLiteral(_)
            | Type::StringLiteral(_)
            | Type::Named(_)
            | Type::Splice(_) => {}
        }
    }

    /// The path hover shows for a binding: its dotted module and name, or just
    /// its name for a local binding.
    fn binding_owner_label(&self, binding: &Binding) -> Option<String> {
        Some(match self.module_label(binding.syntax.id) {
            Some(module) => format!("{module}.{}", binding.name),
            None => binding.name.clone(),
        })
    }

    /// The path of the type a companion block extends, whose header declares
    /// the block's parameters.
    fn companion_owner_label(&self, binding: &Binding) -> Option<String> {
        binding
            .companion_target
            .as_ref()
            .and_then(|target| self.type_definition_path(target))
            .or_else(|| self.module_label(binding.syntax.id))
    }

    fn type_definition_path(&self, ty: &Type) -> Option<String> {
        let resolved = self.typed.resolved();
        match ty {
            Type::Application(application) => self.type_definition_path(&application.callee),
            Type::Forall(forall) => self.type_definition_path(&forall.body),
            Type::Named(named) => {
                let id = resolved.type_for(named.syntax.id)?;
                let declaration = resolved.type_declarations().get(&id)?;
                let module = self.definition_module_label(DefinitionId::Type(id))?;
                Some(format!("{module}.{}", declaration.name))
            }
            _ => None,
        }
    }

    fn declaration_owner_label(&self, syntax: SyntaxId, name: &str) -> Option<String> {
        Some(match self.syntax_module_label(syntax) {
            Some(module) => format!("{module}.{name}"),
            None => name.to_owned(),
        })
    }

    fn trait_declaration_owner_label(&self, declaration: &TraitDeclaration) -> Option<String> {
        let resolved = self.typed.resolved();
        let id = resolved
            .traits()
            .iter()
            .find(|(_, candidate)| candidate.declaration.syntax.id == declaration.syntax.id)
            .map(|(id, _)| *id);
        match id.and_then(|id| self.definition_module_label(DefinitionId::Trait(id))) {
            Some(module) => Some(format!("{module}.{}", declaration.name)),
            None => Some(declaration.name.clone()),
        }
    }

    fn type_declaration_owner_label(&self, declaration: &TypeDeclaration) -> Option<String> {
        let id = self
            .typed
            .resolved()
            .type_declarations()
            .iter()
            .find(|(_, candidate)| candidate.syntax.id == declaration.syntax.id)
            .map(|(id, _)| *id);
        match id.and_then(|id| self.definition_module_label(DefinitionId::Type(id))) {
            Some(module) => Some(format!("{module}.{}", declaration.name)),
            None => Some(declaration.name.clone()),
        }
    }

    fn implementation_owner_label(&self, implementation: &TraitImplementation) -> Option<String> {
        let resolved = self.typed.resolved();
        resolved
            .trait_for(implementation.trait_name.syntax.id)
            .and_then(|id| self.definition_module_label(DefinitionId::Trait(id)))
            .map(|module| format!("{module}.{}", implementation.trait_name.name))
            .or_else(|| self.syntax_module_label(implementation.syntax.id))
    }
}

/// The head name and textual arguments of a (possibly applied) source type:
/// `Sequence<Item>` → `("Sequence", ["Item"])`, `Foo` → `("Foo", [])`.
fn type_head_and_arguments(ty: &Type) -> (String, Vec<String>) {
    match ty {
        Type::Application(application) => {
            let (head, mut arguments) = type_head_and_arguments(&application.callee);
            arguments.push(application.argument.to_string());
            (head, arguments)
        }
        other => (other.to_string(), Vec::new()),
    }
}

/// Replaces whole-identifier occurrences of `word` in `text` with `replacement`,
/// leaving `word` embedded in a longer identifier untouched.
fn replace_type_word(text: &str, word: &str, replacement: &str) -> String {
    let is_ident = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let bytes = text.as_bytes();
    let mut result = String::with_capacity(text.len());
    let mut index = 0;
    while index < text.len() {
        if text[index..].starts_with(word)
            && (index == 0 || !is_ident(bytes[index - 1]))
            && text[index + word.len()..]
                .bytes()
                .next()
                .is_none_or(|byte| !is_ident(byte))
        {
            result.push_str(replacement);
            index += word.len();
            continue;
        }
        let character = text[index..].chars().next().unwrap();
        result.push(character);
        index += character.len_utf8();
    }
    result
}

fn compile_time_signature(info: &CompileTimeBindingInfo) -> String {
    if info.kind == CompileTimeBindingKind::Builtin {
        return match &info.type_display {
            // A compile-time constructor (`Sequence`, `Ident`, …): its
            // `type_display` is a function signature, so lead with the name
            // the way a `def`/constructor hover does.
            Some(display) if display != &info.name => {
                format!("{}: {display}", info.name)
            }
            Some(display) => display.clone(),
            None => info.name.clone(),
        };
    }
    let name = info.declaration_prefix.as_ref().map_or_else(
        || info.name.clone(),
        |prefix| format!("{prefix} {}", info.name),
    );
    match &info.type_display {
        Some(ty) => format!("{name}: {ty}"),
        None => name,
    }
}

fn macro_signature(info: &ResolvedMacro) -> String {
    format!(
        "macro {}{}: {}",
        if info.modifier { "@" } else { "" },
        info.name,
        info.signature
    )
}

impl Declaration {
    fn signature(&self, value_type: &str) -> String {
        match &self.prefix {
            Some(prefix) => format!("{prefix} {}: {value_type}", self.name),
            None => format!("{}: {value_type}", self.name),
        }
    }

    /// The declared, generic signature shown as the primary hover line:
    /// keeps the `def`/`let` prefix and the `<T …>` generic prefix, e.g.
    /// `identity: <T> move T -> T`.
    fn declared_signature(&self, declared: &str) -> String {
        match &self.prefix {
            Some(prefix) => format!("{prefix} {}: {}{declared}", self.name, self.generics),
            None => format!("{}: {}{declared}", self.name, self.generics),
        }
    }

    /// The `instantiated to:` line: just `name: type`, without the
    /// declaration prefix or the generic prefix, e.g. `identity: move I32 -> I32`.
    fn instantiated_signature(&self, instantiated: &str) -> String {
        format!("{}: {instantiated}", self.name)
    }

    /// Whether a use of this declaration at `instantiated` should show a
    /// distinct `instantiated to:` block — true only for a generic
    /// declaration used at a type that differs from its declared one.
    fn is_instantiation(&self, declared: &str, instantiated: &str) -> bool {
        !self.generics.is_empty() && declared != instantiated
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn char_literal_hover_includes_the_scalar_value() {
        let source = "let c = 'é'\n";
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_owned();
        let program = ProgramLoader::new()
            .with_standard_library_root(root.join("stdlib"))
            .load_source(source, &root)
            .unwrap();
        let typed = TypeChecker::new()
            .check(crate::lsp::resolver().resolve_program(program).unwrap())
            .unwrap();
        let module = parse(source).unwrap();
        let hovers = entries(&module, &typed);
        assert!(
            hovers
                .iter()
                .any(|entry| entry.range.start == source.find('\'').unwrap()
                    && entry.signature.contains("Char")
                    && entry.signature.contains("U+00E9")),
            "{hovers:?}"
        );
    }

    #[test]
    fn hovers_function_effect_lower_bound_types() {
        let source = "type Clock wrap I32\ndef read = () =>{Clock} ()\n";
        let path = std::env::temp_dir().join("staple-hover-effect-lower-bound.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);
        let reference = source.rfind("Clock").unwrap();
        assert!(
            entries
                .iter()
                .any(|entry| entry.range.start == reference && entry.signature.contains("Clock")),
            "{entries:?}"
        );
        assert!(
            entries
                .iter()
                .any(|entry| entry.signature == "def read: () ->{Clock} ()"),
            "{entries:?}"
        );
    }

    #[test]
    fn wrapped_intrinsic_hover_shows_the_public_def() {
        let source = "use std.shared.(Shared)\nlet mut reference = Shared 1\nlet previous = Shared.replace (reference, 2)\n";
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("stdlib");
        let path = std::env::temp_dir().join("staple-hover-wrapped-intrinsic.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(&root)
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let start = source.find("replace").unwrap();
        let hovers = entries(&module, &typed);
        let hover = hovers
            .iter()
            .find(|entry| entry.range.contains(&start) && entry.signature.contains("replace:"))
            .unwrap_or_else(|| panic!("intrinsic hover: {hovers:?}"));
        assert!(hover.signature.starts_with("def replace: "), "{hover:?}");
        assert!(
            hover
                .documentation
                .iter()
                .any(|doc| doc.contains("returns the old value"))
        );
        let definitions = crate::lsp::definition::entries(&module, typed.resolved(), Some(&typed));
        let definition = definitions
            .iter()
            .find(|entry| entry.range.start == start)
            .expect("intrinsic definition");
        assert!(definition.targets.iter().any(|target| {
            target.path.ends_with("std/shared.sta")
                && std::fs::read_to_string(&target.path).unwrap()[target.selection_range.clone()]
                    == *"replace"
        }));
        let semantics = crate::lsp::semantic::entries(
            source,
            Some(&module),
            Some(typed.resolved()),
            Some(&typed),
        );
        assert!(semantics.iter().any(
            |entry| entry.start == start && entry.token_type == crate::lsp::semantic::FUNCTION
        ));
    }

    #[test]
    fn package_hover_uses_configured_name_and_root_docs() {
        let root =
            std::env::temp_dir().join(format!("staple-hover-package-root-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let root_path = root.join("root.sta");
        std::fs::write(
            &root_path,
            "@doc(\"Root package documentation.\")\npub mod\npub let answer = 42\n",
        )
        .unwrap();
        let source = "use package.answer\nanswer\n";
        let path = root.join("main.sta");
        let program = ProgramLoader::new()
            .with_module_root(&root)
            .with_package_root(&root_path)
            .with_package_name("example")
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);
        assert!(entries.iter().any(|entry| {
            &source[entry.range.clone()] == "package"
                && entry.signature == "package example"
                && entry.documentation == ["Root package documentation."]
        }));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn hover_shows_defining_module_for_a_standard_library_symbol() {
        let source = "use std.io.println\nprintln \"hi\"\n";
        let path = std::env::temp_dir().join("staple-hover-defining-module-std.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        assert!(
            entries.iter().any(|entry| {
                &source[entry.range.clone()] == "println"
                    && entry.module.as_deref() == Some("std.io")
            }),
            "no `println` hover names `std.io`: {entries:?}"
        );
    }

    #[test]
    fn hovers_over_outer_references_inside_a_macros_own_body() {
        // A macro's body is never resolved as ordinary code (it runs only
        // as compiled macro code), so a reference to an outer
        // definition made directly from within it (not inside a
        // `quote`/`parse_quote` template) used to have no symbol recorded
        // at all, leaving hover with nothing to show.
        let source = "macro always_fail = e: Expr => panic \"internal error\"\n";
        let path = std::env::temp_dir().join("staple-hover-macro-body-outer-ref.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        assert!(
            entries.iter().any(|entry| {
                &source[entry.range.clone()] == "panic"
                    && entry.module.as_deref() == Some("std.process")
                    && entry.signature.contains("Never")
            }),
            "no `panic` hover inside the macro body: {entries:?}"
        );
    }

    #[test]
    fn hovers_in_macro_bodies_show_the_types_their_checks_found() {
        // `called` runs, so its closure library's check types its body;
        // nothing calls `unused`, so the check of unused code types it.
        let source = concat!(
            "use std.syntax.(Expr, parse_quote)\n",
            "macro called: Expr -> Expr = value => {\n",
            "    let doubled = (40, 2)\n",
            "    let (first, _) = doubled\n",
            "    parse_quote { 1 }\n",
            "}\n",
            "macro unused: Expr -> Expr = value => {\n",
            "    let tripled = (\"a\", 1, 2)\n",
            "    parse_quote { 1 }\n",
            "}\n",
            "let result: I32 = called 1\n",
        );
        let path = std::env::temp_dir().join("staple-hover-checked-macro-body-types.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = NameResolver::new()
            .resolve_program(program)
            .unwrap_or_else(|errors| panic!("{errors:?}"));
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);
        let signature = |name: &str| {
            entries
                .iter()
                .find(|entry| &source[entry.range.clone()] == name)
                .map(|entry| entry.signature.clone())
        };
        assert_eq!(
            signature("doubled").as_deref(),
            Some("let doubled: (I32 ^ 2)"),
            "{entries:?}"
        );
        assert_eq!(
            signature("first").as_deref(),
            Some("first: I32"),
            "{entries:?}"
        );
        assert_eq!(
            signature("tripled").as_deref(),
            Some("let tripled: (String, I32 ^ 2)"),
            "{entries:?}"
        );
    }

    #[test]
    fn hover_shows_package_module_for_an_imported_name() {
        let root = std::env::temp_dir().join(format!(
            "staple-hover-defining-module-package-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(root.join("tools")).unwrap();
        let root_path = root.join("root.sta");
        std::fs::write(&root_path, "pub mod\n").unwrap();
        std::fs::write(root.join("tools/text.sta"), "pub mod\npub let shout = 1\n").unwrap();
        let source = "use tools.text.shout\nshout\n";
        let path = root.join("main.sta");
        let program = ProgramLoader::new()
            .with_module_root(&root)
            .with_package_root(&root_path)
            .with_package_name("example")
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        let named = entries
            .iter()
            .filter(|entry| &source[entry.range.clone()] == "shout")
            .collect::<Vec<_>>();
        assert!(!named.is_empty(), "no `shout` hover entries: {entries:?}");
        assert!(
            named
                .iter()
                .all(|entry| entry.module.as_deref() == Some("example.tools.text")),
            "a `shout` hover does not name `example.tools.text`: {named:?}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn hover_omits_the_module_line_for_locals_and_parameters() {
        let source = "def f = (a: I32) => {\n    let x = a\n    x\n}\n";
        let path = std::env::temp_dir().join("staple-hover-defining-module-local.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        for name in ["a", "x"] {
            let hovers = entries
                .iter()
                .filter(|entry| &source[entry.range.clone()] == name)
                .collect::<Vec<_>>();
            assert!(!hovers.is_empty(), "no `{name}` hover entries: {entries:?}");
            assert!(
                hovers.iter().all(|entry| entry.module.is_none()),
                "`{name}` hover should carry no module line: {hovers:?}"
            );
        }
    }

    #[test]
    fn hover_module_lines_never_leak_paths_or_ids() {
        let source = "use std.io.println\nprintln \"hi\"\n";
        let path = std::env::temp_dir().join("staple-hover-defining-module-no-leak.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        for entry in &entries {
            if let Some(module) = &entry.module {
                assert!(
                    !module.contains(".sta")
                        && !module.contains('/')
                        && !module.contains('\\')
                        && !module.contains("ModuleId"),
                    "leaky module line {module:?} in {entry:?}"
                );
            }
        }
    }

    #[test]
    fn qualified_access_segments_hover_intermediate_package_modules() {
        let root = std::env::temp_dir().join(format!(
            "staple-hover-qualified-segments-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(root.join("outer")).unwrap();
        std::fs::write(root.join("outer.sta"), "///Outer module.\npub mod\n").unwrap();
        std::fs::write(
            root.join("outer/inner.sta"),
            "///Inner module.\npub mod\npub let answer = 42\n",
        )
        .unwrap();
        let source = "let value: I32 = package.outer.inner.answer\nvalue\n";
        let path = root.join("main.sta");
        let program = ProgramLoader::new()
            .with_module_root(&root)
            .with_package_name("example")
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);
        assert!(
            entries.iter().any(|entry| {
                &source[entry.range.clone()] == "package" && entry.signature == "package example"
            }),
            "missing package root hover: {entries:?}"
        );
        assert!(
            entries.iter().any(|entry| {
                &source[entry.range.clone()] == "outer"
                    && entry.signature == "mod outer"
                    && entry.documentation == ["Outer module."]
            }),
            "missing outer segment hover: {entries:?}"
        );
        assert!(
            entries.iter().any(|entry| {
                &source[entry.range.clone()] == "inner"
                    && entry.signature == "mod inner"
                    && entry.documentation == ["Inner module."]
            }),
            "missing inner segment hover: {entries:?}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }
    use std::path::PathBuf;

    #[test]
    fn indexes_inferred_declaration_and_reference_types() {
        let source = "let answer = 42\nanswer\n";
        let path = std::env::temp_dir().join("staple-hover-test.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);
        let references = entries
            .iter()
            .filter(|entry| &source[entry.range.clone()] == "answer")
            .collect::<Vec<_>>();
        assert_eq!(references.len(), 2, "entries: {entries:?}");
        assert!(
            references
                .iter()
                .all(|entry| entry.signature == "let answer: I32")
        );
    }

    #[test]
    fn signal_bindings_show_let_signal_prefix_at_declaration_and_references() {
        let source = "let signal count = 0\ncount = 1\n";
        let path = std::env::temp_dir().join("staple-hover-signal-test.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);
        let references = entries
            .iter()
            .filter(|entry| &source[entry.range.clone()] == "count")
            .collect::<Vec<_>>();
        assert_eq!(references.len(), 2, "entries: {entries:?}");
        assert!(
            references
                .iter()
                .all(|entry| entry.signature == "let signal count: I32"),
            "entries: {references:?}"
        );
    }

    #[test]
    fn qualified_companion_access_hovers_the_owning_type() {
        let source = concat!(
            "///A boxed integer.\n",
            "type Box wrap I32\n",
            "companion Box {\n",
            "    pub def create = () => 1\n",
            "}\n",
            "let value = Box.create\n",
        );
        let path = std::env::temp_dir().join("staple-hover-companion-access.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        let use_site = source.rfind("Box.create").unwrap();
        let entry = entries
            .iter()
            .find(|entry| entry.range.start == use_site && &source[entry.range.clone()] == "Box")
            .unwrap_or_else(|| {
                panic!("no hover entry for the qualified `Box` reference: {entries:?}")
            });
        assert_eq!(entry.signature, "type Box wrap I32");
        assert_eq!(entry.documentation, vec!["A boxed integer.".to_owned()]);
    }

    #[test]
    fn companion_header_hovers_the_type_declaration() {
        let source = concat!(
            "///A boxed integer.\n",
            "type Box wrap I32\n",
            "companion Box {\n",
            "    pub def create = () => 1\n",
            "}\n",
        );
        let path = std::env::temp_dir().join("staple-hover-companion-header.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        let header = source.find("companion Box").unwrap() + "companion ".len();
        let entry = entries
            .iter()
            .find(|entry| entry.range.start == header && &source[entry.range.clone()] == "Box")
            .unwrap_or_else(|| {
                panic!("no hover entry for the `companion Box` header: {entries:?}")
            });
        assert_eq!(entry.signature, "type Box wrap I32");
        assert_eq!(entry.documentation, vec!["A boxed integer.".to_owned()]);
    }

    #[test]
    fn use_glob_path_segment_hovers_the_companion_type() {
        let source = concat!(
            "///A boxed integer.\n",
            "type Box wrap I32\n",
            "companion Box {\n",
            "    pub type Inner\n",
            "}\n",
            "use Box.*\n",
        );
        let path = std::env::temp_dir().join("staple-hover-use-companion-segment.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        let segment = source.find("use Box.*").unwrap() + "use ".len();
        let entry = entries
            .iter()
            .find(|entry| entry.range.start == segment && &source[entry.range.clone()] == "Box")
            .unwrap_or_else(|| panic!("no hover entry for `Box` in `use Box.*`: {entries:?}"));
        assert_eq!(entry.signature, "type Box wrap I32");
        assert_eq!(entry.documentation, vec!["A boxed integer.".to_owned()]);
    }

    #[test]
    fn use_glob_of_a_typegroup_hovers_the_generated_type() {
        let source = concat!(
            "typegroup Switch {\n",
            "    Enabled,\n",
            "    Disabled,\n",
            "}\n",
            "use Switch.*\n",
        );
        let path = std::env::temp_dir().join("staple-hover-use-typegroup-segment.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        let segment = source.find("use Switch.*").unwrap() + "use ".len();
        let entry = entries
            .iter()
            .find(|entry| entry.range.start == segment && &source[entry.range.clone()] == "Switch")
            .unwrap_or_else(|| {
                panic!("no hover entry for `Switch` in `use Switch.*`: {entries:?}")
            });
        assert!(
            entry.signature.starts_with("type Switch from "),
            "unexpected `use Switch.*` segment signature: {entry:?}"
        );
    }

    #[test]
    fn hand_written_companion_header_alongside_typegroup_hovers_the_type() {
        let source = concat!(
            "typegroup Switch {\n",
            "    Enabled,\n",
            "    Disabled,\n",
            "}\n",
            "companion Switch {}\n",
        );
        let path = std::env::temp_dir().join("staple-hover-typegroup-companion-header.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        let header = source.find("companion Switch").unwrap() + "companion ".len();
        let entry = entries
            .iter()
            .find(|entry| entry.range.start == header && &source[entry.range.clone()] == "Switch")
            .unwrap_or_else(|| {
                panic!("no hover entry for the `companion Switch` header: {entries:?}")
            });
        assert!(
            entry.signature.starts_with("type Switch from "),
            "unexpected companion header signature: {entry:?}"
        );
    }

    #[test]
    fn qualified_trait_access_hovers_the_trait() {
        let source = concat!(
            "///Converts a value to its string representation.\n",
            "trait ToString T { to_string: T -> String }\n",
            "impl ToString I32 { to_string = value => \"\" }\n",
            "def f: I32 -> String = ToString.to_string\n",
        );
        let path = std::env::temp_dir().join("staple-hover-trait-access.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        let use_site = source.rfind("ToString.to_string").unwrap();
        let entry = entries
            .iter()
            .find(|entry| {
                entry.range.start == use_site && &source[entry.range.clone()] == "ToString"
            })
            .unwrap_or_else(|| {
                panic!("no hover entry for the qualified `ToString` reference: {entries:?}")
            });
        assert_eq!(entry.signature, "trait ToString T");
        assert_eq!(
            entry.documentation,
            vec!["Converts a value to its string representation.".to_owned()]
        );
    }

    #[test]
    fn generic_def_and_type_signatures_use_the_new_syntax() {
        let source = "pub type Box<T> wrap pub (value: T)\ndef unbox: <T> move Box<T> -> T = <T> move Box value => value\n";
        let path = std::env::temp_dir().join("staple-hover-generic-signatures.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        for (name, signature) in [
            ("Box", "type Box<T> wrap pub (value: T)"),
            ("unbox", "def unbox: <T> move Box<T> -> T"),
        ] {
            assert!(
                entries.iter().any(|entry| {
                    &source[entry.range.clone()] == name && entry.signature == signature
                }),
                "missing {name}: {signature} in {entries:?}"
            );
        }
    }

    #[test]
    fn associated_equality_appears_in_generic_hover() {
        let source = "def integer_count = <I where Iterator I, Iterator.Item I == I32> move iter: I => iter |> count\n";
        let path = std::env::temp_dir().join("staple-hover-associated-equality.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);
        assert!(
            entries
                .iter()
                .any(|entry| &source[entry.range.clone()] == "integer_count"
                    && entry.signature.contains("Iterator.Item I == I32")),
            "{entries:?}"
        );
    }

    #[test]
    fn first_class_schemes_hover_on_storage_parameters_and_fields() {
        let source = concat!(
            "def identity: <T> move T -> T = <T> move value => value\n",
            "let id = identity\n",
            "let annotated: <U> move U -> U = identity\n",
            "let mut selected: <V> move V -> V = identity\n",
            "def consume: (<W> move W -> W) -> I32 = f => 42\n",
            "type Functions wrap (identity: <X> move X -> X,)\n",
        );
        let path = std::env::temp_dir().join("staple-hover-first-class-schemes.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);
        for (name, signature) in [
            ("id", "let id: <T> move T -> T"),
            ("annotated", "let annotated: <U> move U -> U"),
            ("selected", "let mut selected: <V> move V -> V"),
            ("f", "f: <W> move W -> W"),
            ("identity", "identity: <X> move X -> X"),
        ] {
            assert!(
                entries
                    .iter()
                    .any(|entry| &source[entry.range.clone()] == name
                        && entry.signature == signature),
                "missing {signature}: {entries:?}"
            );
        }
    }

    #[test]
    fn generic_function_use_site_leads_with_the_declared_type() {
        let source = concat!(
            "pub type Box<T> wrap pub (value: T)\n",
            "def unbox: <T> move Box<T> -> T = <T> move Box value => value\n",
            "unbox (Box (value: 1))\n",
        );
        let path = std::env::temp_dir().join("staple-hover-generic-use-site.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        // The declaration still hovers as its declared (generic) signature,
        // with no instantiation block.
        assert!(
            entries.iter().any(|entry| {
                &source[entry.range.clone()] == "unbox"
                    && entry.signature == "def unbox: <T> move Box<T> -> T"
                    && entry.instantiation.is_none()
            }),
            "declaration hover missing: {entries:?}"
        );
        // The call site keeps the declared signature and carries the
        // instantiated type in its own block.
        assert!(
            entries.iter().any(|entry| {
                &source[entry.range.clone()] == "unbox"
                    && entry.signature == "def unbox: <T> move Box<T> -> T"
                    && entry.instantiation.as_deref() == Some("unbox: move Box<I32> -> I32")
            }),
            "use-site hover missing: {entries:?}"
        );
    }

    #[test]
    fn generic_type_constructor_use_site_leads_with_the_declared_type() {
        let source = concat!("pub type Box<T> wrap pub T\n", "let box = Box 32\n",);
        let path = std::env::temp_dir().join("staple-hover-generic-constructor-use-site.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        // `Box` applied as a constructor hovers as its declared generic
        // signature, with the instantiation in its own block.
        assert!(
            entries.iter().any(|entry| {
                &source[entry.range.clone()] == "Box"
                    && entry.signature == "Box: <T> move T -> Box<T>"
                    && entry.instantiation.as_deref() == Some("Box: move I32 -> Box<I32>")
            }),
            "constructor use-site hover missing: {entries:?}"
        );
    }

    #[test]
    fn syntax_node_constructor_in_a_macro_leads_with_the_declared_type() {
        let source = concat!(
            "use std.syntax.Sequence\n",
            "pub macro @wrap: Item -> Sequence<Item> = item => Sequence (first: item, rest: Sequence ())\n",
        );
        let path = std::env::temp_dir().join("staple-hover-sequence-constructor.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        // A `Sequence (…)` constructor call in the macro body hovers as the
        // declared generic signature, with the macro's own result type
        // (`Sequence<Item>`) substituted into the `instantiated to:` block.
        assert!(
            entries.iter().any(|entry| {
                &source[entry.range.clone()] == "Sequence"
                    && entry.signature
                        == "Sequence: <Element> () | (first: Element, rest: Sequence<Element>) -> Sequence<Element>"
                    && entry.instantiation.as_deref()
                        == Some("Sequence: () | (first: Item, rest: Sequence<Item>) -> Sequence<Item>")
            }),
            "sequence constructor hover missing: {entries:?}"
        );
    }

    #[test]
    fn reaction_effects_propagate_through_a_wrapping_function() {
        let source = concat!(
            "use std.io.println\n",
            "let signal count = 0\n",
            "let doubled = count * 2\n",
            "with Reactive = reactive_scope () {\n",
            "    def test = () => {\n",
            "        reaction {\n",
            "            println \"count: $count, doubled: $doubled\"\n",
            "        }\n",
            "    }\n",
            "    test()\n",
            "    count = 1\n",
            "    count = 2\n",
            "}\n",
        );
        let path = std::env::temp_dir().join("staple-hover-reaction-in-wrapping-function.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        for (name, signature, instantiation) in [
            ("test", "def test: () ->{state.read, IO, Reactive} ()", None),
            (
                "reaction",
                "<extern> reaction: <effect E> (() ->{E} ()) ->{E, Reactive} ()",
                Some("reaction: (() ->{state.read, IO} ()) ->{state.read, IO, Reactive} ()"),
            ),
        ] {
            assert!(
                entries.iter().any(|entry| {
                    &source[entry.range.clone()] == name
                        && entry.signature == signature
                        && entry.instantiation.as_deref() == instantiation
                }),
                "missing {name}: {signature} in {entries:?}"
            );
        }
    }

    #[test]
    fn indexes_at_pattern_aliases_and_nested_bindings() {
        let source =
            "def sum = pair@(left: I32, right: I32) => pair.0 + left + right\nsum (20, 22)\n";
        let path = std::env::temp_dir().join("staple-hover-at-patterns.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        for (name, signature) in [
            ("pair", "pair: (left: I32, right: I32)"),
            ("left", "left: I32"),
            ("right", "right: I32"),
        ] {
            assert!(
                entries.iter().any(|entry| {
                    &source[entry.range.clone()] == name && entry.signature == signature
                }),
                "missing {name}: {signature} in {entries:?}"
            );
        }
    }

    #[test]
    fn includes_explicit_and_triple_slash_docs_on_declarations_and_references() {
        let source = concat!(
            "@doc(\"Line 1\")\n",
            "///Line 2\n",
            "pub type MyType = I32\n",
            "/// Value docs\n",
            "def value: MyType = 1\n",
            "value\n",
        );
        let path = std::env::temp_dir().join("staple-hover-docs.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        let type_entries = entries
            .iter()
            .filter(|entry| &source[entry.range.clone()] == "MyType")
            .collect::<Vec<_>>();
        assert!(type_entries.len() >= 2, "{type_entries:?}");
        assert!(
            type_entries
                .iter()
                .all(|entry| entry.documentation == ["Line 1", "Line 2"])
        );

        let value_entries = entries
            .iter()
            .filter(|entry| &source[entry.range.clone()] == "value")
            .collect::<Vec<_>>();
        assert!(value_entries.len() >= 2, "{value_entries:?}");
        assert!(
            value_entries
                .iter()
                .all(|entry| entry.documentation == [" Value docs"])
        );
    }

    #[test]
    fn displays_inferred_resource_contracts() {
        let source = "type Clock wrap I32\ndef read = () => resource Clock\n";
        let path = std::env::temp_dir().join("staple-hover-resources.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);
        assert!(entries.iter().any(|entry| {
            &source[entry.range.clone()] == "read"
                && entry.signature == "def read: () ->{Clock} Clock"
        }));
    }

    #[test]
    fn indexes_macro_declarations_and_selected_invocations() {
        let root = std::env::temp_dir().join(format!(
            "staple-hover-macro-invocations-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("dependency.sta"),
            "pub mod\nuse std.syntax.(parse_quote, Expr)\npub macro imported: Expr -> Expr = value: Expr => parse_quote { $value }\n",
        )
        .unwrap();
        let source = concat!(
            "use std.syntax.(parse_quote, Expr, CallExpr, Item)\n",
            "use dependency\n",
            "macro choose: Expr -> Expr = _: Expr => parse_quote { 1 }\n",
            "macro choose: CallExpr -> Expr = _: CallExpr => parse_quote { 2 }\n",
            "macro inferred: Expr -> Expr = value => parse_quote { $value }\n",
            "macro satisfied = expr: Expr => Expr :: parse_quote { $expr }\n",
            "macro @identity: Item -> Item = item: Item => item\n",
            "let selected = choose (discarded 0)\n",
            "let inferred_value = inferred 4\n",
            "let satisfied_value = satisfied 5\n",
            "@doc(\"A decorated value.\")\n",
            "@identity let decorated = dependency.imported 3\n",
        );
        let path = root.join("main.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);
        let signatures = entries
            .iter()
            .map(|entry| (&source[entry.range.clone()], entry.signature.as_str()))
            .collect::<Vec<_>>();

        assert!(signatures.contains(&("choose", "macro choose: Expr -> Expr")));
        assert!(signatures.contains(&("choose", "macro choose: CallExpr -> Expr")));
        assert!(signatures.contains(&("identity", "macro @identity: Item -> Item")));
        assert!(signatures.contains(&("doc", "macro @doc: (Parenthesized<Expr>; Item) -> Item")));
        assert!(signatures.contains(&("inferred", "macro inferred: Expr -> Expr")));
        assert!(signatures.contains(&("satisfied", "macro satisfied: Expr -> Expr")));
        assert!(signatures.contains(&("imported", "macro imported: Expr -> Expr")));
        assert!(
            signatures.contains(&("parse_quote", "macro parse_quote: Braced<Syntax> -> Syntax"))
        );
        assert!(
            signatures
                .iter()
                .filter(|signature| **signature == ("choose", "macro choose: CallExpr -> Expr"))
                .count()
                >= 2,
            "signatures: {signatures:?}"
        );

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn indexes_quotation_macro_declarations() {
        let stdlib_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("stdlib");
        let path = stdlib_root.join("std").join("syntax.sta");
        let source = std::fs::read_to_string(&path).unwrap();
        let program = ProgramLoader::new()
            .with_standard_library_root(stdlib_root)
            .load_source_at(&path, &source)
            .unwrap();
        let resolved = crate::lsp::building_resolver()
            .resolve_program(program)
            .unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(&source).unwrap();
        let entries = entries(&module, &typed);
        let signatures = entries
            .iter()
            .map(|entry| (&source[entry.range.clone()], entry.signature.as_str()))
            .collect::<Vec<_>>();

        assert!(
            signatures
                .iter()
                .filter(|(text, _)| *text == "Braced")
                .count()
                >= 4,
            "signatures: {signatures:?}"
        );
        assert!(
            signatures
                .iter()
                .filter(|(text, _)| *text == "Syntax")
                .count()
                >= 6,
            "signatures: {signatures:?}"
        );
    }

    #[test]
    fn displays_declared_types_for_macro_helper_parameters() {
        let stdlib_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("stdlib");
        let path = stdlib_root.join("std").join("typegroup.sta");
        let source = std::fs::read_to_string(&path).unwrap();
        let program = ProgramLoader::new()
            .with_standard_library_root(stdlib_root)
            .load_source_at(&path, &source)
            .unwrap();
        let resolved = crate::lsp::building_resolver()
            .resolve_program(program)
            .unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(&source).unwrap();
        let entries = entries(&module, &typed);

        for expected in [
            (
                "entries",
                "entries: Sequence<(Sequence<Modifier>; Ident<String>; Option<TypeBody>)>",
            ),
            ("modifiers", "modifiers: Sequence<Modifier>"),
            ("variant", "variant: Ident<String>"),
            ("body", "body: TypeBody"),
            ("parameters", "parameters: TypeParameters"),
        ] {
            assert!(
                entries.iter().any(|entry| {
                    &source[entry.range.clone()] == expected.0 && entry.signature == expected.1
                }),
                "missing {:?} in {entries:?}",
                expected
            );
        }
        // An unannotated binding in the standard library's own compile-time
        // code shows no type: no check of this file has run.
        for name in ["first", "rest"] {
            assert!(
                entries.iter().any(|entry| {
                    &source[entry.range.clone()] == name && entry.signature == name
                }),
                "missing {name:?} in {entries:?}"
            );
        }
        assert!(!entries.iter().any(|entry| {
            matches!(
                &source[entry.range.clone()],
                "first" | "rest" | "modifiers" | "variant" | "body"
            ) && entry.signature.ends_with(": SyntaxNode")
        }));
    }

    #[test]
    fn formats_def_and_trait_member_declarations() {
        let source = concat!(
            "trait Identity T { identity: T -> T }\n",
            "impl Identity I32 { identity = value => value }\n",
            "def apply = () => identity 1\n",
            "apply\n",
        );
        let path = std::env::temp_dir().join("staple-hover-declarations-test.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        assert!(entries.iter().any(|entry| {
            &source[entry.range.clone()] == "apply" && entry.signature == "def apply: () -> I32"
        }));
        assert!(entries.iter().any(|entry| {
            &source[entry.range.clone()] == "identity"
                && entry.signature.starts_with("Identity.identity: ")
        }));
        assert!(
            entries.iter().any(|entry| {
                &source[entry.range.clone()] == "identity"
                    && entry.signature == "def identity: I32 -> I32"
            }),
            "entries: {entries:?}"
        );
    }

    #[test]
    fn formats_extern_binding_declarations() {
        let source = concat!(
            "use std.cinterop.*\nuse std.ptr.*\n",
            "extern \"c\" { printf: (RawPtr<CChar>, ...) -> I32 }\n",
        );
        let path = std::env::temp_dir().join("staple-hover-extern-test.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        assert!(
            entries.iter().any(|entry| {
                &source[entry.range.clone()] == "printf"
                    && entry.signature.starts_with("<extern> printf: ")
            }),
            "entries: {entries:?}"
        );
    }

    #[test]
    fn function_type_hover_shows_mut_and_move_markers_together() {
        let source = concat!(
            "def mutate_and_consume: (mut I32, move I32) -> () = (mut first, move second) => ()\n",
        );
        let path = std::env::temp_dir().join("staple-hover-mut-move-test.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        assert!(
            entries.iter().any(|entry| {
                &source[entry.range.clone()] == "mutate_and_consume"
                    && entry.signature == "def mutate_and_consume: (mut I32, move I32) -> ()"
            }),
            "entries: {entries:?}"
        );
    }

    #[test]
    fn mutable_parameter_hover_shows_mut_at_every_usage() {
        let source = "def foo = (mut x: I32, mut y: Bool) => {\n    x\n}\n";
        let path = std::env::temp_dir().join("staple-hover-mutable-parameter-test.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        let declaration_start = source.find("x:").unwrap();
        let usage_start = source.rfind('x').unwrap();
        for start in [declaration_start, usage_start] {
            assert!(
                entries
                    .iter()
                    .any(|entry| { entry.range.start == start && entry.signature == "mut x: I32" }),
                "no `mut x: I32` hover at {start}: {entries:?}"
            );
        }
    }

    #[test]
    fn whole_mut_product_pattern_shows_mut_for_every_destructured_element() {
        let source = "def foo = mut (x: I32, y: I32) => {\n    x = 32\n    y = 64\n}\n";
        let path = std::env::temp_dir().join("staple-hover-whole-mut-product-test.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        for (declaration_needle, usage_needle, expected) in [
            ("x: I32", "x = 32", "mut x: I32"),
            ("y: I32", "y = 64", "mut y: I32"),
        ] {
            let declaration_start = source.find(declaration_needle).unwrap();
            let usage_start = source.find(usage_needle).unwrap();
            for start in [declaration_start, usage_start] {
                assert!(
                    entries
                        .iter()
                        .any(|entry| entry.range.start == start && entry.signature == expected),
                    "no `{expected}` hover at {start}: {entries:?}"
                );
            }
        }
    }

    #[test]
    fn function_type_hover_parenthesizes_a_function_parameter() {
        let source = concat!("def foo: (() -> I32) -> I32 = x => x ()\n",);
        let path = std::env::temp_dir().join("staple-hover-nested-function-param-test.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        assert!(
            entries.iter().any(|entry| {
                &source[entry.range.clone()] == "foo"
                    && entry.signature == "def foo: (() -> I32) -> I32"
            }),
            "entries: {entries:?}"
        );
    }

    #[test]
    fn indexes_generic_trait_implementation_generics() {
        let source = concat!(
            "trait Bound T { check: T -> Bool }\n",
            "trait Target T { act: move T -> T }\n",
            "impl Bound I32 { check = value => True }\n",
            "impl <T where Bound T> Target T { act = move value => value }\n",
        );
        let path = std::env::temp_dir().join("staple-hover-generic-impl-test.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        assert!(
            entries.iter().any(|entry| {
                &source[entry.range.clone()] == "T"
                    && entry.signature == "T where Bound T"
                    && entry
                        .module
                        .as_deref()
                        .is_some_and(|module| module.ends_with(".Target"))
            }),
            "entries: {entries:?}"
        );
        assert!(
            entries.iter().any(|entry| {
                &source[entry.range.clone()] == "act" && entry.signature.starts_with("def act: ")
            }),
            "entries: {entries:?}"
        );
    }

    #[test]
    fn formats_imported_value_declarations() {
        let root =
            std::env::temp_dir().join(format!("staple-hover-import-test-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("dependency.sta"),
            "pub mod\npub def imported = () => 1\npub let imported_value = 2\n",
        )
        .unwrap();
        let source = concat!(
            "use dependency.(imported, imported_value)\n",
            "use dependency\n",
            "imported ()\n",
            "imported_value\n",
            "dependency.imported ()\n",
            "dependency.imported_value\n",
        );
        let path = root.join("main.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        assert!(entries.iter().any(|entry| {
            &source[entry.range.clone()] == "imported"
                && entry.signature == "def imported: () -> I32"
        }));
        assert!(entries.iter().any(|entry| {
            &source[entry.range.clone()] == "imported_value"
                && entry.signature == "let imported_value: I32"
        }));
        assert!(entries.iter().any(|entry| {
            &source[entry.range.clone()] == "dependency.imported"
                && entry.signature == "def imported: () -> I32"
        }));
        assert!(entries.iter().any(|entry| {
            &source[entry.range.clone()] == "dependency.imported_value"
                && entry.signature == "let imported_value: I32"
        }));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn describes_imported_items_in_use_declarations() {
        let root =
            std::env::temp_dir().join(format!("staple-hover-use-items-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("dependency.sta"),
            concat!(
                "@doc(\"Dependency module.\")\n",
                "pub mod\n",
                "/// A value.\n",
                "pub let value = 1\n",
                "/// A callable.\n",
                "pub def callable = () => 1\n",
                "/// A number alias.\n",
                "pub type Number = I32\n",
                "/// A printable trait.\n",
                "pub trait Printable T {}\n",
                "/// An identity macro.\n",
                "pub macro identity: Expr -> Expr = value => parse_quote { $value }\n",
            ),
        )
        .unwrap();
        let source = concat!(
            "use dependency.(value, Number, Printable, identity)\n",
            "use dependency.callable as invoke\n",
        );
        let path = root.join("main.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed)
            .into_iter()
            .map(|entry| (&source[entry.range], entry.signature, entry.documentation))
            .collect::<Vec<_>>();

        for expected in [
            ("dependency", "mod dependency", "Dependency module."),
            ("value", "let value: I32", " A value."),
            ("Number", "type Number = I32", " A number alias."),
            ("Printable", "trait Printable T", " A printable trait."),
            (
                "identity",
                "macro identity: Expr -> Expr",
                " An identity macro.",
            ),
            ("callable", "def callable: () -> I32", " A callable."),
            ("invoke", "def callable: () -> I32", " A callable."),
        ] {
            assert!(
                entries.iter().any(|entry| entry.0 == expected.0
                    && entry.1 == expected.1
                    && entry.2 == [expected.2]),
                "missing {expected:?} in {entries:?}"
            );
        }

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn describes_module_segments_in_dotted_use_declarations() {
        let source = "use std.io.println\n";
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_path_buf();
        let program = ProgramLoader::new()
            .with_standard_library_root(root.join("stdlib"))
            .load_source(source, &root)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        for (name, signature) in [("std", "package std"), ("io", "mod io")] {
            assert!(
                entries.iter().any(|entry| {
                    &source[entry.range.clone()] == name && entry.signature == signature
                }),
                "missing module hover for {name}: {entries:?}"
            );
        }
        assert!(!entries.iter().any(|entry| {
            &source[entry.range.clone()] == "println" && entry.signature == "mod println"
        }));
    }

    #[test]
    fn only_describes_existing_file_module_segments_and_includes_their_docs() {
        let root = std::env::temp_dir().join(format!(
            "staple-hover-module-segments-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(root.join("alpha")).unwrap();
        std::fs::write(
            root.join("alpha.sta"),
            "@doc(\"Alpha docs.\")\npub mod\npub let root_value = 1\n",
        )
        .unwrap();
        std::fs::write(
            root.join("alpha/beta.sta"),
            "@doc(\"Beta docs.\")\npub mod\npub let value = 1\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("alpha/missing")).unwrap();
        std::fs::write(
            root.join("alpha/missing/leaf.sta"),
            "pub mod\npub let leaf_value = 1\n",
        )
        .unwrap();
        let source = concat!(
            "use alpha\n",
            "use alpha.beta.value\n",
            "use alpha.missing.leaf.leaf_value\n",
        );
        let path = root.join("main.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        for (name, signature, docs) in [
            ("alpha", "mod alpha", "Alpha docs."),
            ("beta", "mod beta", "Beta docs."),
        ] {
            assert!(
                entries.iter().any(|entry| {
                    &source[entry.range.clone()] == name
                        && entry.signature == signature
                        && entry.documentation == [docs]
                }),
                "missing documented module hover for {name}: {entries:?}"
            );
        }
        assert!(!entries.iter().any(|entry| {
            &source[entry.range.clone()] == "value" && entry.signature == "mod value"
        }));
        assert!(!entries.iter().any(|entry| {
            &source[entry.range.clone()] == "missing" && entry.signature == "mod missing"
        }));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inferred_imported_types_do_not_expose_internal_module_ids() {
        let root = std::env::temp_dir().join(format!(
            "staple-hover-imported-type-name-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("geometry.sta"),
            concat!(
                "pub mod\n",
                "pub type Point wrap pub (x: I32, y: I32)\n",
                "pub def origin = () => Point (x: 0, y: 0)\n",
            ),
        )
        .unwrap();
        let source = concat!(
            "use geometry.(Point, origin)\n",
            "let start: Point = origin ()\n",
            "start\n",
        );
        let path = root.join("main.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);
        let start_entries = entries
            .iter()
            .filter(|entry| &source[entry.range.clone()] == "start")
            .collect::<Vec<_>>();

        assert_eq!(start_entries.len(), 2, "entries: {entries:?}");
        assert!(
            start_entries
                .iter()
                .all(|entry| entry.signature == "let start: Point"),
            "entries: {entries:?}"
        );

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn formats_local_type_declarations_and_references() {
        let source = concat!(
            "type Box<T> wrap (value: T)\n",
            "type Pair<A, B> = (A, B)\n",
            "def keep: Box<I32> -> Box<I32> = value => value\n",
            "def pair: Pair<I32, I32> -> Pair<I32, I32> = value => value\n",
        );
        let path = std::env::temp_dir().join("staple-hover-local-types-test.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        assert!(entries.iter().any(|entry| {
            &source[entry.range.clone()] == "Box"
                && entry.signature == "type Box<T> wrap (value: T)"
        }));
        assert!(entries.iter().any(|entry| {
            &source[entry.range.clone()] == "Pair" && entry.signature == "type Pair<A, B> = (A, B)"
        }));
    }

    #[test]
    fn formats_singleton_type_declarations_without_a_representation() {
        let source = concat!(
            "type Marker\n",
            "def tag: Marker -> Marker = value => value\n",
        );
        let path = std::env::temp_dir().join("staple-hover-singleton-type-test.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        assert!(entries.iter().any(|entry| {
            &source[entry.range.clone()] == "Marker" && entry.signature == "type Marker"
        }));
        assert!(
            !entries
                .iter()
                .any(|entry| entry.signature.contains("Marker = "))
        );
    }

    #[test]
    fn respects_imported_type_representation_visibility() {
        let root = std::env::temp_dir().join(format!(
            "staple-hover-import-types-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("dependency.sta"),
            concat!(
                "pub mod\n",
                "pub type Hidden wrap I32\n",
                "pub type HiddenGeneric<T> wrap T\n",
                "pub type Visible wrap pub I32\n",
                "pub type Secret opaque\n",
                "pub type Alias = I32\n",
            ),
        )
        .unwrap();
        let source = concat!(
            "use std.shared.(Shared)\n",
            "use dependency.(Hidden, HiddenGeneric, Visible, Secret, Alias)\n",
            "def hidden: Hidden -> Hidden = value => value\n",
            "def hidden_generic: HiddenGeneric<I32> -> HiddenGeneric<I32> = value => value\n",
            "def visible: Visible -> Visible = value => value\n",
            "def secret: Shared<Secret> -> Shared<Secret>\n",
            "def alias_value: Alias -> Alias = value => value\n",
        );
        let path = root.join("main.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        assert!(entries.iter().any(|entry| {
            &source[entry.range.clone()] == "Hidden"
                && entry.signature == "type Hidden wrap /* … */"
        }));
        assert!(entries.iter().any(|entry| {
            &source[entry.range.clone()] == "HiddenGeneric"
                && entry.signature == "type HiddenGeneric<T> wrap /* … */"
        }));
        assert!(entries.iter().any(|entry| {
            &source[entry.range.clone()] == "Visible"
                && entry.signature == "type Visible wrap pub I32"
        }));
        assert!(entries.iter().any(|entry| {
            &source[entry.range.clone()] == "Visible"
                && entry.signature == "type Visible wrap pub I32"
        }));
        assert!(entries.iter().any(|entry| {
            &source[entry.range.clone()] == "Secret" && entry.signature == "type Secret opaque"
        }));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn describes_macro_meta_locals_and_helpers() {
        let stdlib = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("stdlib");
        let path = stdlib.join("std/flow.sta");
        let source = std::fs::read_to_string(&path).unwrap();
        let program = ProgramLoader::new()
            .with_standard_library_root(stdlib)
            .load_source_at(&path, &source)
            .unwrap();
        let resolved = crate::lsp::building_resolver()
            .resolve_program(program)
            .unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(&source).unwrap();
        let entries = entries(&module, &typed);
        let signatures = entries
            .iter()
            .map(|entry| (&source[entry.range.clone()], entry.signature.as_str()))
            .collect::<Vec<_>>();

        assert!(
            signatures
                .iter()
                .any(|entry| entry.0 == "otherwise" && entry.1.starts_with("let otherwise:")),
            "{signatures:?}"
        );
        assert!(
            signatures
                .iter()
                .any(|entry| entry.0 == "body" && entry.1.starts_with("body: Braced")),
            "{signatures:?}"
        );
        assert!(
            signatures
                .iter()
                .any(|entry| entry.0 == "when_clauses" && entry.1.starts_with("def when_clauses:")),
            "{signatures:?}"
        );
        assert!(
            entries.iter().any(|entry| {
                entry.range.start < 801
                    && &source[entry.range.clone()] == "Expr"
                    && entry.signature.starts_with("type Expr = ")
            }),
            "{signatures:?}"
        );
    }

    #[test]
    fn formats_compile_time_lets_and_syntax_constructors_like_source_declarations() {
        let stdlib = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("stdlib");
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("staple-compiler/examples/macros.sta");
        let source = std::fs::read_to_string(&path).unwrap();
        let program = ProgramLoader::new()
            .with_standard_library_root(stdlib)
            .load_source_at(&path, &source)
            .unwrap();
        let resolved = crate::lsp::building_resolver()
            .resolve_program(program)
            .unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(&source).unwrap();
        let entries = entries(&module, &typed);
        let signatures = entries
            .iter()
            .map(|entry| (&source[entry.range.clone()], entry.signature.as_str()))
            .collect::<Vec<_>>();

        assert!(
            signatures.contains(&("original", "let original: CallExpr")),
            "{signatures:?}"
        );
        assert!(
            signatures.contains(&("changed", "let mut changed: CallExpr")),
            "{signatures:?}"
        );
        assert!(
            signatures.contains(&(
                "CallExpr",
                "CallExpr: (callee: Expr, argument: Expr) -> CallExpr"
            )),
            "{signatures:?}"
        );
        assert!(
            !signatures
                .iter()
                .any(|entry| entry.1.contains("<compile-time")
                    || entry.1.contains("<macro parameter>")
                    || entry.1.contains("<syntax category>"))
        );
    }
    #[test]
    fn forall_companion_parameters_keep_lsp_signatures_and_targets() {
        let source = r#"pub type Box<T> wrap pub T
companion<T> Box<T> { pub def choose: <U> (move Box<T>, move U) -> U = <U> (move Box x, move y) => y }
let result: String = Box.choose.<I32, String> (Box 1, "yes")
"#;
        let path = std::env::temp_dir().join("staple-forall-companion-lsp.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);
        let member = source.find("def choose").unwrap() + "def ".len();
        let entry = entries
            .iter()
            .find(|entry| entry.range.start == member)
            .unwrap();
        assert_eq!(
            entry.signature,
            "def choose: <T, U> (move Box<T>, move U) -> U"
        );
        let parameter = source.find("<U>").unwrap() + 1;
        assert!(
            entries.iter().any(|entry| {
                entry.range.start == parameter
                    && entry.signature == "U"
                    && entry
                        .module
                        .as_deref()
                        .is_some_and(|module| module.ends_with(".Box.choose"))
            }),
            "entries: {entries:?}"
        );
    }

    fn checked_entries_for(source: &str, name: &str) -> Vec<HoverEntry> {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_owned();
        let path =
            std::env::temp_dir().join(format!("staple-hover-{name}-{}.sta", std::process::id()));
        let program = ProgramLoader::new()
            .with_standard_library_root(root.join("stdlib"))
            .load_source_at(&path, source)
            .unwrap();
        let typed = TypeChecker::new()
            .check(crate::lsp::resolver().resolve_program(program).unwrap())
            .unwrap();
        let module = parse(source).unwrap();
        entries(&module, &typed)
    }

    #[test]
    fn hover_preserves_transparent_alias_names() {
        let source = concat!(
            "type Flag = Bool\n",
            "type Pair<T> = (T, T)\n",
            "let x: Bool = True\n",
            "let y = x\n",
            "let flag: Flag = True\n",
            "let pair: Pair<I32> = (1, 2)\n",
            "let option: Option<Bool> = Some True\n",
        );
        let hovers = checked_entries_for(source, "alias-bindings");
        let signature = |needle: &str| {
            let start = source.find(needle).unwrap();
            hovers
                .iter()
                .find(|entry| entry.range.start == start)
                .unwrap_or_else(|| panic!("no hover for `{needle}`: {hovers:?}"))
                .signature
                .as_str()
        };
        assert_eq!(signature("x: Bool"), "let x: Bool");
        assert_eq!(signature("y = x"), "let y: Bool");
        assert_eq!(signature("flag: Flag"), "let flag: Flag");
        assert_eq!(signature("pair: Pair<I32>"), "let pair: Pair<I32>");
        assert_eq!(
            signature("option: Option<Bool>"),
            "let option: Option<Bool>"
        );
    }

    #[test]
    fn hover_preserves_alias_names_in_function_signatures() {
        let source = "def flip: Bool -> Bool = b => !b\n";
        let hovers = checked_entries_for(source, "alias-signature");
        let start = source.find("flip").unwrap();
        let hover = hovers
            .iter()
            .find(|entry| entry.range.start == start)
            .unwrap_or_else(|| panic!("no flip hover: {hovers:?}"));
        assert_eq!(hover.signature, "def flip: Bool -> Bool");
    }

    #[test]
    fn hover_preserves_alias_names_on_pattern_bindings() {
        let source = concat!(
            "def flip: Bool -> Bool = b => !b\n",
            "def pick = (flag: Bool, o: Option<Bool>) => Bool :: match o {\n",
            "    Some v => v,\n",
            "    None => flag,\n",
            "}\n",
        );
        let hovers = checked_entries_for(source, "alias-patterns");
        for (needle, expected) in [
            ("b =>", "b: Bool"),
            ("flag: Bool", "flag: Bool"),
            ("o: Option", "o: Option<Bool>"),
            ("v =>", "v: Bool"),
        ] {
            let start = source.find(needle).unwrap();
            let signatures = hovers
                .iter()
                .filter(|entry| entry.range.start == start)
                .map(|entry| entry.signature.as_str())
                .collect::<Vec<_>>();
            assert!(signatures.contains(&expected), "`{needle}`: {signatures:?}");
            assert!(
                signatures
                    .iter()
                    .all(|signature| !signature.contains("False | True")
                        && !signature.contains("None | Some")),
                "`{needle}`: {signatures:?}"
            );
        }
    }

    #[test]
    fn hover_shows_an_imported_alias_by_its_source_name() {
        let root = std::env::temp_dir().join(format!(
            "staple-hover-imported-alias-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(root.join("types")).unwrap();
        std::fs::write(root.join("root.sta"), "pub mod\n").unwrap();
        std::fs::write(
            root.join("types/flags.sta"),
            "pub mod\npub type Flag = Bool\n",
        )
        .unwrap();
        let source = "use types.flags.Flag\nlet value: Flag = True\n";
        let path = root.join("main.sta");
        let program = ProgramLoader::new()
            .with_module_root(&root)
            .with_package_root(&root.join("root.sta"))
            .with_package_name("example")
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let typed = TypeChecker::new()
            .check(crate::lsp::resolver().resolve_program(program).unwrap())
            .unwrap();
        let module = parse(source).unwrap();
        let hovers = entries(&module, &typed);
        let start = source.find("value: Flag").unwrap();
        let hover = hovers
            .iter()
            .find(|entry| entry.range.start == start)
            .unwrap_or_else(|| panic!("no imported alias hover: {hovers:?}"));
        assert_eq!(hover.signature, "let value: Flag");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn type_parameter_hovers_name_the_declaring_function_or_type() {
        let source = "type Box<T> = T\ndef identity = <T where Copy T> x: T => x\n";
        let path = std::env::temp_dir().join("staple-hover-type-parameter-owner.sta");
        let program = ProgramLoader::new()
            .with_standard_library_root(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .join("stdlib"),
            )
            .load_source_at(&path, source)
            .unwrap();
        let resolved = crate::lsp::resolver().resolve_program(program).unwrap();
        let typed = TypeChecker::new().check(resolved).unwrap();
        let module = parse(source).unwrap();
        let entries = entries(&module, &typed);

        let type_parameter = source.find("type Box<").unwrap() + "type Box<".len();
        let type_entry = entries
            .iter()
            .find(|entry| entry.range.start == type_parameter)
            .expect("no type-declaration parameter hover");
        assert_eq!(type_entry.signature, "T");
        assert!(
            type_entry
                .module
                .as_deref()
                .is_some_and(|module| module.ends_with(".Box")),
            "{type_entry:?}"
        );

        let declaration = source.rfind("<T").unwrap() + 1;
        let reference = source.rfind("T").unwrap();
        for start in [declaration, reference] {
            let entry = entries
                .iter()
                .find(|entry| entry.range.start == start)
                .unwrap_or_else(|| panic!("no type-parameter hover at {start}: {entries:?}"));
            assert_eq!(entry.signature, "T where Copy T");
            assert!(
                entry
                    .module
                    .as_deref()
                    .is_some_and(|module| module.ends_with(".identity")),
                "{entry:?}"
            );
        }
    }
}
