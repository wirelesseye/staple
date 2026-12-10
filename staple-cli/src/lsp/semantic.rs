use std::collections::HashMap;
use std::path::Path;

use lsp_types::{SemanticToken, SemanticTokenModifier, SemanticTokenType, SemanticTokensLegend};
use staple_compiler::*;
use staple_syntax::*;

pub const NAMESPACE: u32 = 0;
pub const TYPE: u32 = 1;
pub const TYPE_PARAMETER: u32 = 2;
pub const INTERFACE: u32 = 3;
pub const MACRO: u32 = 4;
pub const FUNCTION: u32 = 5;
pub const PARAMETER: u32 = 6;
pub const VARIABLE: u32 = 7;
pub const PROPERTY: u32 = 8;
// Keywords are left to the TextMate grammar, so no semantic token of this
// type is emitted any more; the slot is kept in the legend for protocol
// stability (renumbering would shift every following type) and the constant
// is still referenced by tests.
#[allow(dead_code)]
pub const KEYWORD: u32 = 9;
pub const COMMENT: u32 = 10;
pub const STRING: u32 = 11;
pub const NUMBER: u32 = 12;
pub const OPERATOR: u32 = 13;
pub const MODIFIER: u32 = 14;

const DECLARATION: u32 = 1 << 0;
const DEFINITION: u32 = 1 << 1;
const READONLY: u32 = 1 << 2;
const MODIFICATION: u32 = 1 << 3;
const MUTABLE: u32 = 1 << 4;

pub fn legend() -> SemanticTokensLegend {
    SemanticTokensLegend {
        token_types: vec![
            SemanticTokenType::NAMESPACE,
            SemanticTokenType::TYPE,
            SemanticTokenType::TYPE_PARAMETER,
            SemanticTokenType::INTERFACE,
            SemanticTokenType::MACRO,
            SemanticTokenType::FUNCTION,
            SemanticTokenType::PARAMETER,
            SemanticTokenType::VARIABLE,
            SemanticTokenType::PROPERTY,
            SemanticTokenType::KEYWORD,
            SemanticTokenType::COMMENT,
            SemanticTokenType::STRING,
            SemanticTokenType::NUMBER,
            SemanticTokenType::OPERATOR,
            SemanticTokenType::MODIFIER,
        ],
        token_modifiers: vec![
            SemanticTokenModifier::DECLARATION,
            SemanticTokenModifier::DEFINITION,
            SemanticTokenModifier::READONLY,
            SemanticTokenModifier::MODIFICATION,
            SemanticTokenModifier::new("mutable"),
        ],
    }
}

#[derive(Clone, Copy)]
struct RawToken {
    start: usize,
    end: usize,
    kind: u32,
    modifiers: u32,
    priority: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SemanticEntry {
    pub start: usize,
    pub end: usize,
    pub token_type: u32,
    pub modifiers: u32,
}

pub fn tokens(
    source: &str,
    module: Option<&Module>,
    resolved: Option<&ResolvedModule>,
    typed: Option<&TypedModule>,
) -> Vec<SemanticToken> {
    encode(source, &entries(source, module, resolved, typed))
}

pub fn entries(
    source: &str,
    module: Option<&Module>,
    resolved: Option<&ResolvedModule>,
    typed: Option<&TypedModule>,
) -> Vec<SemanticEntry> {
    let path = resolved
        .map(|resolved| &resolved.program().module(resolved.program().entry()).path)
        .map_or_else(|| Path::new(""), |path| path.as_path());
    entries_at_path(source, path, module, resolved, typed)
}

pub fn entries_at_path(
    source: &str,
    path: &Path,
    module: Option<&Module>,
    resolved: Option<&ResolvedModule>,
    typed: Option<&TypedModule>,
) -> Vec<SemanticEntry> {
    let mut classifier = Classifier::new(source, path, typed);
    if let Some(module) = module {
        classifier.module(module, resolved);
    }
    if let Some(resolved) = resolved {
        let expanded = resolved.syntax();
        if module.is_none_or(|surface| !std::ptr::eq(surface, expanded)) {
            classifier.priority_boost = 3;
            classifier.module(expanded, Some(resolved));
        }
    }
    classifier.finish()
}

fn lexical_kind(kind: TokenKind) -> Option<u32> {
    match kind {
        TokenKind::LineComment | TokenKind::BlockComment => Some(COMMENT),
        TokenKind::String | TokenKind::Char | TokenKind::Byte => Some(STRING),
        TokenKind::Integer | TokenKind::Float => Some(NUMBER),
        // Storage modifiers (`storage.modifier` in the TextMate grammar):
        // classified distinctly from control/declaration keywords so a theme
        // can colour them the same way it does under syntax highlighting.
        TokenKind::Pub | TokenKind::Mut | TokenKind::Move | TokenKind::Signal => Some(MODIFIER),
        // Control / declaration / import keywords (`use`, `def`, `let`,
        // `match`, `return`, `package`, ...) are deliberately *not* emitted
        // as semantic tokens. They are fully covered by the TextMate grammar,
        // and a theme that gives the semantic `keyword` type its own colour
        // (e.g. VS Code's "Dark 2026") would otherwise repaint them a
        // different colour from every other keyword the grammar highlights.
        // Leaving them to the grammar keeps syntax and semantic highlighting
        // in agreement.
        TokenKind::Operator
        | TokenKind::DoubleColon
        | TokenKind::Equals
        | TokenKind::Arrow
        | TokenKind::FatArrow
        | TokenKind::Ellipsis
        | TokenKind::Dollar
        | TokenKind::Bang
        | TokenKind::Star
        | TokenKind::Plus
        | TokenKind::Minus
        | TokenKind::Slash
        | TokenKind::Percent => Some(OPERATOR),
        _ => None,
    }
}

struct Classifier<'a> {
    tokens: HashMap<(usize, usize), RawToken>,
    symbols: HashMap<SymbolId, u32>,
    typed: Option<&'a TypedModule>,
    path: &'a Path,
    priority_boost: u8,
    source: &'a str,
}

impl<'a> Classifier<'a> {
    fn new(source: &'a str, path: &'a Path, typed: Option<&'a TypedModule>) -> Self {
        let mut this = Self {
            tokens: HashMap::new(),
            symbols: HashMap::new(),
            typed,
            path,
            priority_boost: 0,
            source,
        };
        for token in lex(source) {
            if let Some(kind) = lexical_kind(token.kind) {
                this.insert(token.span.start, token.span.end, kind, 0, 0);
            }
        }
        this
    }

    /// Re-lexes a sub-range of the source (e.g. the `1 + 2` inside a string
    /// template's `${1 + 2}`) so number/operator/keyword tokens that the
    /// outer lexer pass couldn't see - it treats the whole template literal
    /// as one opaque `String` token - still get their fallback highlighting.
    fn classify_lexically(&mut self, start: usize, end: usize) {
        for token in lex(&self.source[start..end]) {
            if let Some(kind) = lexical_kind(token.kind) {
                self.insert(start + token.span.start, start + token.span.end, kind, 0, 0);
            }
        }
    }

    fn module(&mut self, module: &Module, resolved: Option<&ResolvedModule>) {
        if let Some(resolved) = resolved {
            self.collect_global_symbols(module, resolved);
        }
        for item in &module.items {
            self.item(item, resolved);
        }
        if let Some(resolved) = resolved {
            self.resolved_references(module, resolved);
        }
    }

    fn collect_global_symbols(&mut self, module: &Module, resolved: &ResolvedModule) {
        for item in &module.items {
            match item {
                Item::ExternBlock(block) => {
                    for binding in &block.bindings {
                        self.collect_binding_symbol(binding, resolved);
                    }
                }
                Item::Binding(binding) => self.collect_binding_symbol(binding, resolved),
                Item::PatternBinding(binding) => {
                    self.collect_pattern_symbols(&binding.pattern, VARIABLE, resolved)
                }
                _ => {}
            }
        }
    }

    fn collect_binding_symbol(&mut self, binding: &Binding, resolved: &ResolvedModule) {
        if let Some(symbol) = resolved.symbol_for(binding.syntax.id) {
            let kind = self.value_symbol_kind(symbol);
            self.symbols.insert(symbol, kind);
        }
    }

    fn value_symbol_kind(&self, symbol: SymbolId) -> u32 {
        if self
            .typed
            .and_then(|typed| typed.declared_type_of_symbol(symbol))
            .is_some_and(|ty| matches!(ty, CheckedType::Function(_)))
        {
            FUNCTION
        } else {
            VARIABLE
        }
    }

    fn collect_pattern_symbols(&mut self, pattern: &Pattern, kind: u32, resolved: &ResolvedModule) {
        match pattern {
            Pattern::At(at) => {
                self.collect_pattern_symbols(
                    &Pattern::Binding(Box::new(at.binding.as_ref().clone())),
                    kind,
                    resolved,
                );
                self.collect_pattern_symbols(&at.pattern, kind, resolved);
            }
            Pattern::Binding(binding) => {
                if let Some(symbol) = resolved.symbol_for(binding.syntax.id) {
                    self.symbols.insert(symbol, kind);
                }
            }
            Pattern::Product(product) => {
                for element in &product.elements {
                    self.collect_pattern_symbols(element, kind, resolved);
                }
            }
            Pattern::Nominal(nominal) => {
                self.collect_pattern_symbols(&nominal.argument, kind, resolved)
            }
            Pattern::Wildcard(_)
            | Pattern::StringLiteral(_)
            | Pattern::CharLiteral(_)
            | Pattern::Splice(_) => {}
        }
    }

    fn item(&mut self, item: &Item, resolved: Option<&ResolvedModule>) {
        match item {
            Item::Modified(value) => {
                for modifier in &value.modifiers {
                    if let Some(namespace) = &modifier.namespace {
                        self.mark_first(&modifier.syntax, namespace, NAMESPACE, 0, 1);
                    }
                    self.mark_last(&modifier.syntax, &modifier.name, MACRO, 0, 1);
                    if let Some(expression) = modifier
                        .argument
                        .as_ref()
                        .and_then(|argument| argument.expression.as_ref())
                    {
                        self.expression(expression, resolved);
                    }
                }
                self.item(&value.item, resolved);
            }
            Item::VisibilityMacroInvocation(value) => {
                for modifier in &value.modifiers {
                    if let Some(namespace) = &modifier.namespace {
                        self.mark_first(&modifier.syntax, namespace, NAMESPACE, 0, 1);
                    }
                    self.mark_last(&modifier.syntax, &modifier.name, MACRO, 0, 1);
                    if let Some(expression) = modifier
                        .argument
                        .as_ref()
                        .and_then(|argument| argument.expression.as_ref())
                    {
                        self.expression(expression, resolved);
                    }
                }
                self.visibility(&value.visibility);
                self.expression(&value.expression, resolved);
            }
            Item::VisibilitySplice(value) => {
                self.mark_last(&value.syntax, &value.name, VARIABLE, 0, 1);
                self.item(&value.item, resolved);
            }
            Item::ItemSplice(value) => {
                self.mark_last(&value.syntax, &value.name, VARIABLE, 0, 1);
            }
            Item::UseDeclaration(value) => {
                for (index, part) in value.path.iter().enumerate() {
                    if part == "super" || (index == 0 && part == "package") {
                        // `package` / `super` path roots are reserved keywords
                        // the TextMate grammar already highlights; don't emit
                        // a semantic token for them. See `lexical_kind`.
                        continue;
                    }
                    self.mark_first(&value.syntax, part, NAMESPACE, 0, 1);
                }
                match resolved
                    .map(|resolved| resolved.program().use_kind(value))
                    .unwrap_or(&value.kind)
                {
                    UseKind::Renamed { item, alias } => {
                        let kind = self.import_kind(value, item, resolved);
                        self.mark_first(&value.syntax, item, kind, 0, 1);
                        self.mark_last(&value.syntax, alias, kind, DECLARATION, 1);
                    }
                    UseKind::Selected(names) => {
                        for import in names {
                            let kind = self.import_kind(value, &import.name, resolved);
                            match &import.alias {
                                Some(alias) => {
                                    self.mark_first(&value.syntax, &import.name, kind, 0, 1);
                                    self.mark_last(&value.syntax, alias, kind, DECLARATION, 1);
                                }
                                None => self.mark_last(&value.syntax, &import.name, kind, 0, 1),
                            }
                        }
                    }
                    _ => {}
                }
            }
            Item::Submodule(value) => {
                self.mark_first(
                    &value.syntax,
                    &value.name,
                    NAMESPACE,
                    DECLARATION | DEFINITION | READONLY,
                    1,
                );
                self.module(&value.module, resolved);
            }
            Item::ExternBlock(value) => {
                for binding in &value.bindings {
                    self.binding(binding, resolved);
                }
            }
            Item::TypeDeclaration(value) => {
                self.mark_declaration(&value.syntax, &value.name, TYPE, None, resolved);
                self.type_declaration_marker(value);
                for parameter in &value.type_parameters {
                    self.type_parameter(parameter, resolved);
                }
                for bound in &value.trait_bounds {
                    self.trait_bound(bound, resolved);
                }
                for bound in &value.equality_bounds {
                    self.ty(&bound.left, resolved);
                    self.ty(&bound.right, resolved);
                }
                if let Some(ty) = value.underlying() {
                    self.ty(ty, resolved);
                }
            }
            Item::MacroDeclaration(value) => {
                self.mark_first(
                    &value.syntax,
                    &value.name,
                    MACRO,
                    DECLARATION | DEFINITION | READONLY,
                    1,
                );
                for parameter in &value.type_parameters {
                    self.type_parameter(parameter, resolved);
                }
                for bound in &value.trait_bounds {
                    self.trait_bound(bound, resolved);
                }
                for bound in &value.equality_bounds {
                    self.ty(&bound.left, resolved);
                    self.ty(&bound.right, resolved);
                }
                if let Some(annotation) = &value.annotation {
                    self.ty(annotation, resolved);
                }
                if let Some(expression) = &value.value {
                    self.expression(expression, resolved);
                }
            }
            Item::TraitDeclaration(value) => {
                self.mark_first(
                    &value.syntax,
                    &value.name,
                    INTERFACE,
                    DECLARATION | DEFINITION | READONLY,
                    1,
                );
                for parameter in &value.type_parameters {
                    self.type_parameter(parameter, resolved);
                }
                for prerequisite in &value.prerequisites {
                    self.trait_bound(prerequisite, resolved);
                }
                for bound in &value.equality_bounds {
                    self.ty(&bound.left, resolved);
                    self.ty(&bound.right, resolved);
                }
                for member in &value.members {
                    self.mark_first(
                        &member.syntax,
                        &member.name,
                        FUNCTION,
                        DECLARATION | READONLY,
                        1,
                    );
                    self.ty(&member.annotation, resolved);
                    if let Some(default) = &member.default {
                        self.expression(default, resolved);
                    }
                }
            }
            Item::TraitImplementation(value) => {
                for parameter in &value.type_parameters {
                    self.type_parameter(parameter, resolved);
                }
                for bound in &value.trait_bounds {
                    self.trait_bound(bound, resolved);
                }
                for bound in &value.equality_bounds {
                    self.ty(&bound.left, resolved);
                    self.ty(&bound.right, resolved);
                }
                self.mark_last(
                    &value.trait_name.syntax,
                    &value.trait_name.name,
                    INTERFACE,
                    0,
                    1,
                );
                for argument in &value.arguments {
                    self.ty(argument, resolved);
                }
                for member in &value.members {
                    self.mark_first(
                        &member.syntax,
                        &member.name,
                        FUNCTION,
                        DEFINITION | READONLY,
                        1,
                    );
                    self.expression(&member.value, resolved);
                }
            }
            value @ (Item::Binding(_)
            | Item::PatternBinding(_)
            | Item::Assignment(_)
            | Item::Return(_)
            | Item::Break(_)
            | Item::Continue(_)
            | Item::Expression(_)) => self.block_item(value, resolved),
        }
    }

    fn block_item(&mut self, item: &Item, resolved: Option<&ResolvedModule>) {
        match item {
            Item::Binding(value) => self.binding(value, resolved),
            Item::PatternBinding(value) => {
                self.pattern(&value.pattern, VARIABLE, resolved);
                self.expression(&value.value, resolved);
            }
            Item::Assignment(value) => {
                self.expression_with_mod(&value.target, resolved, MODIFICATION);
                self.expression(&value.value, resolved);
            }
            Item::Return(value) => self.expression(&value.value, resolved),
            Item::Break(value) => {
                if let Some(expression) = &value.value {
                    self.expression(expression, resolved);
                }
            }
            Item::Continue(_) => {}
            Item::Expression(value) => self.expression(value, resolved),
            Item::Submodule(value) => {
                self.mark_first(
                    &value.syntax,
                    &value.name,
                    NAMESPACE,
                    DECLARATION | DEFINITION | READONLY,
                    1,
                );
                self.module(&value.module, resolved);
            }
            Item::TypeDeclaration(value) => {
                self.mark_declaration(&value.syntax, &value.name, TYPE, None, resolved);
                self.type_declaration_marker(value);
                for parameter in &value.type_parameters {
                    self.type_parameter(parameter, resolved);
                }
                for bound in &value.trait_bounds {
                    self.trait_bound(bound, resolved);
                }
                for bound in &value.equality_bounds {
                    self.ty(&bound.left, resolved);
                    self.ty(&bound.right, resolved);
                }
                if let Some(ty) = value.underlying() {
                    self.ty(ty, resolved);
                }
            }
            Item::UseDeclaration(value) => {
                for (index, part) in value.path.iter().enumerate() {
                    if part == "super" || (index == 0 && part == "package") {
                        // `package` / `super` path roots are reserved keywords
                        // the TextMate grammar already highlights; don't emit
                        // a semantic token for them. See `lexical_kind`.
                        continue;
                    }
                    self.mark_first(&value.syntax, part, NAMESPACE, 0, 1);
                }
                match resolved
                    .map(|resolved| resolved.program().use_kind(value))
                    .unwrap_or(&value.kind)
                {
                    UseKind::Renamed { item, alias } => {
                        let kind = self.import_kind(value, item, resolved);
                        self.mark_first(&value.syntax, item, kind, 0, 1);
                        self.mark_last(&value.syntax, alias, kind, DECLARATION, 1);
                    }
                    UseKind::Selected(names) => {
                        for import in names {
                            let kind = self.import_kind(value, &import.name, resolved);
                            match &import.alias {
                                Some(alias) => {
                                    self.mark_first(&value.syntax, &import.name, kind, 0, 1);
                                    self.mark_last(&value.syntax, alias, kind, DECLARATION, 1);
                                }
                                None => self.mark_last(&value.syntax, &import.name, kind, 0, 1),
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn import_kind(
        &self,
        declaration: &UseDeclaration,
        name: &str,
        resolved: Option<&ResolvedModule>,
    ) -> u32 {
        if declaration
            .syntax
            .tokens()
            .iter()
            .any(|token| token.text == name && token.kind != TokenKind::Identifier)
        {
            return OPERATOR;
        }
        let definitions = resolved
            .map(|resolved| resolved.import_definitions(declaration.syntax.id, name))
            .unwrap_or_default();
        if definitions
            .iter()
            .any(|definition| matches!(definition, DefinitionId::Macro(_)))
        {
            MACRO
        } else if definitions
            .iter()
            .any(|definition| matches!(definition, DefinitionId::Trait(_)))
        {
            INTERFACE
        } else if definitions.iter().any(|definition| {
            matches!(
                definition,
                DefinitionId::Type(_) | DefinitionId::TypeParameter(_)
            )
        }) {
            TYPE
        } else if definitions
            .iter()
            .any(|definition| matches!(definition, DefinitionId::TraitMethod(_)))
        {
            FUNCTION
        } else if let Some(symbol) = definitions.iter().find_map(|definition| match definition {
            DefinitionId::Symbol(symbol) => Some(*symbol),
            _ => None,
        }) {
            self.value_symbol_kind(symbol)
        } else if definitions
            .iter()
            .any(|definition| matches!(definition, DefinitionId::Module(_)))
        {
            NAMESPACE
        } else {
            VARIABLE
        }
    }

    fn binding(&mut self, binding: &Binding, resolved: Option<&ResolvedModule>) {
        let compile_time =
            resolved.and_then(|module| module.compile_time_binding_for(binding.syntax.id));
        let kind = compile_time
            .map(|info| match info.kind {
                CompileTimeBindingKind::Helper => FUNCTION,
                CompileTimeBindingKind::MacroParameter
                | CompileTimeBindingKind::HelperParameter => PARAMETER,
                CompileTimeBindingKind::Local => VARIABLE,
                CompileTimeBindingKind::Builtin => TYPE,
            })
            .or_else(|| {
                resolved
                    .and_then(|module| module.symbol_for(binding.syntax.id))
                    .map(|symbol| self.value_symbol_kind(symbol))
            })
            .unwrap_or(VARIABLE);
        let modifiers = DECLARATION
            | DEFINITION
            | if binding.mutable || binding.signal {
                MUTABLE
            } else if matches!(binding.kind, BindingKind::Let | BindingKind::Extern) {
                0
            } else {
                READONLY
            };
        self.mark_declaration(
            &binding.syntax,
            &binding.name,
            kind,
            Some(modifiers),
            resolved,
        );
        for parameter in &binding.all_type_parameters() {
            self.type_parameter(parameter, resolved);
        }
        for bound in &binding.all_trait_bounds() {
            self.trait_bound(bound, resolved);
        }
        for bound in &binding.all_equality_bounds() {
            self.ty(&bound.left, resolved);
            self.ty(&bound.right, resolved);
        }
        if let Some(annotation) = &binding.annotation {
            self.ty(annotation, resolved);
        }
        if let Some(value) = &binding.value {
            self.expression(value, resolved);
        }
    }

    fn mark_declaration(
        &mut self,
        syntax: &Syntax,
        name: &str,
        kind: u32,
        modifiers: Option<u32>,
        resolved: Option<&ResolvedModule>,
    ) {
        self.mark_first(
            syntax,
            name,
            kind,
            modifiers.unwrap_or(DECLARATION | DEFINITION | READONLY),
            1,
        );
        if let Some(symbol) = resolved.and_then(|module| module.symbol_for(syntax.id)) {
            self.symbols.insert(symbol, kind);
        }
    }

    fn expression(&mut self, expression: &Expression, resolved: Option<&ResolvedModule>) {
        self.expression_with_mod(expression, resolved, 0);
    }

    fn expression_with_mod(
        &mut self,
        expression: &Expression,
        resolved: Option<&ResolvedModule>,
        modifiers: u32,
    ) {
        match expression {
            Expression::Function(value) => {
                if let Some(g) = &value.generics {
                    for parameter in &g.parameters {
                        self.type_parameter(parameter, resolved);
                    }
                    for bound in &g.trait_bounds {
                        self.trait_bound(bound, resolved);
                    }
                    for bound in &g.equality_bounds {
                        self.ty(&bound.left, resolved);
                        self.ty(&bound.right, resolved);
                    }
                    for bound in &g.subtype_bounds {
                        self.ty(&bound.supertype, resolved);
                    }
                }
                self.pattern(&value.pattern, PARAMETER, resolved);
                if let Some(effects) = &value.effect_lower_bound {
                    for resource in &effects.resources {
                        self.ty(&resource.value_type, resolved);
                    }
                }
                self.expression(&value.body, resolved);
            }
            Expression::TypeApplication(application) => {
                self.expression(&application.value, resolved);
                for argument in &application.arguments {
                    self.ty(argument, resolved);
                }
            }
            Expression::TypeAscription(value) => {
                self.expression(&value.value, resolved);
                self.ty(&value.ty, resolved);
            }
            Expression::Match(value) => {
                self.expression(&value.subject, resolved);
                for arm in &value.arms {
                    self.pattern(&arm.pattern, VARIABLE, resolved);
                    self.expression(&arm.body, resolved);
                }
            }
            Expression::Loop(value) => {
                for item in &value.body.items {
                    self.item(item, resolved);
                }
            }
            Expression::Coro(value) => {
                // `coro` is a contextual keyword the TextMate grammar
                // highlights; nothing extra to emit here.
                for item in &value.body.items {
                    self.item(item, resolved);
                }
            }
            Expression::Await(value) => {
                // `await` is likewise handled by the TextMate grammar.
                self.expression(&value.operand, resolved);
            }
            Expression::Resource(value) => {
                // `resource` is a keyword the TextMate grammar already
                // highlights; see the note in `lexical_kind`.
                self.ty(&value.resource, resolved);
            }
            Expression::With(value) => {
                // `with` is a keyword the TextMate grammar already highlights;
                // see the note in `lexical_kind`.
                self.ty(&value.resource, resolved);
                self.expression(&value.value, resolved);
                for item in &value.body.items {
                    self.item(item, resolved);
                }
            }
            Expression::Block(value) => {
                for item in &value.items {
                    self.item(item, resolved);
                }
            }
            Expression::Product(value) => {
                for element in &value.elements {
                    if let Some(name) = &element.name {
                        self.mark_first(&element.syntax, name, PROPERTY, DECLARATION, 1);
                    }
                    self.expression(&element.value, resolved);
                }
            }
            Expression::RepeatedProduct(value) => {
                self.expression(&value.value, resolved);
                self.ty(&value.count, resolved);
            }
            Expression::StringTemplate(value) => {
                for part in &value.parts {
                    if let StringTemplatePart::Interpolation(value) = part {
                        if let Span::User { range, .. } = &value.expression.syntax().span {
                            self.classify_lexically(range.start, range.end);
                        }
                        self.expression(&value.expression, resolved);
                    }
                }
            }
            Expression::Call(value) => {
                self.expression(&value.callee, resolved);
                self.expression(&value.argument, resolved);
            }
            Expression::Access(value) => {
                if resolved
                    .and_then(|module| module.macro_invocation_for(value.syntax.id))
                    .is_some()
                {
                    if let Expression::Name(namespace) = value.value.as_ref() {
                        self.mark_last(&namespace.syntax, &namespace.name, NAMESPACE, 0, 2);
                    }
                    if let Accessor::Name(name) = &value.accessor {
                        self.mark_last(&value.syntax, name, MACRO, READONLY, 2);
                    }
                    return;
                }
                if let Accessor::Method(name) = &value.accessor {
                    self.mark_last(&value.syntax, name, FUNCTION, READONLY, 1);
                } else if resolved.is_some_and(|module| {
                    !module
                        .trait_methods_for_expression(value.syntax.id)
                        .is_empty()
                }) {
                    // A qualified trait member access, e.g.
                    // `ToString.to_string`: the receiver is a trait
                    // (INTERFACE), not a namespace/type/variable, and the
                    // member is always a function.
                    if let Expression::Name(trait_name) = value.value.as_ref() {
                        self.mark_last(
                            &trait_name.syntax,
                            &trait_name.name,
                            INTERFACE,
                            READONLY,
                            2,
                        );
                    } else {
                        self.expression_with_mod(&value.value, resolved, modifiers);
                    }
                    if let Accessor::Name(name) = &value.accessor {
                        self.mark_last(&value.syntax, name, FUNCTION, READONLY, 2);
                    }
                } else if let Some(symbol) =
                    resolved.and_then(|module| module.symbol_for(value.syntax.id))
                {
                    // A qualified path (namespace member or type companion
                    // member) rather than ordinary product/field access:
                    // classify the receiver chain (namespace/type segments)
                    // and the accessed member by what it actually resolved
                    // to, instead of painting everything as PROPERTY.
                    self.qualified_receiver(&value.value, resolved);
                    if let Accessor::Name(name) = &value.accessor {
                        let kind = self
                            .symbols
                            .get(&symbol)
                            .copied()
                            .unwrap_or_else(|| self.value_symbol_kind(symbol));
                        self.mark_last(&value.syntax, name, kind, READONLY, 2);
                    }
                } else {
                    self.expression_with_mod(&value.value, resolved, modifiers);
                    if let Accessor::Name(name) = &value.accessor {
                        self.mark_last(&value.syntax, name, PROPERTY, modifiers, 1);
                    }
                }
            }
            Expression::Index(value) => {
                self.expression_with_mod(&value.value, resolved, modifiers);
                self.expression(&value.index, resolved);
            }
            Expression::Unary(value) => {
                self.expression(&value.operand, resolved);
            }
            Expression::Try(value) => {
                self.expression(&value.operand, resolved);
            }
            Expression::Conversion(value) => {
                self.expression(&value.value, resolved);
                self.ty(&value.ty, resolved);
            }
            Expression::Binary(value) => {
                self.expression(&value.left, resolved);
                self.expression(&value.right, resolved);
            }
            Expression::Pipe(value) => {
                self.expression(&value.receiver, resolved);
                self.expression(&value.stage, resolved);
            }
            Expression::Logical(value) => {
                self.expression(&value.left, resolved);
                self.expression(&value.right, resolved);
            }
            Expression::SyntaxArgument(_) => {}
            Expression::VisibilityArgument(value) => self.visibility(value),
            Expression::Quote(value) => {
                self.mark_first(&value.syntax, value.kind.name(), MACRO, READONLY, 1);
                match &value.template {
                    QuoteTemplate::Expression(expression) => self.expression(expression, resolved),
                    QuoteTemplate::Item(item) => self.item(item, resolved),
                    QuoteTemplate::Items(items) => {
                        items.iter().for_each(|item| self.item(item, resolved))
                    }
                    QuoteTemplate::Raw => {}
                }
            }
            Expression::Splice(value) => {
                let kind = resolved
                    .and_then(|module| module.compile_time_binding_for(value.syntax.id))
                    .map(|info| match info.kind {
                        CompileTimeBindingKind::MacroParameter
                        | CompileTimeBindingKind::HelperParameter => PARAMETER,
                        CompileTimeBindingKind::Helper => FUNCTION,
                        CompileTimeBindingKind::Local => VARIABLE,
                        CompileTimeBindingKind::Builtin => TYPE,
                    })
                    .unwrap_or(VARIABLE);
                self.mark_last(&value.syntax, &value.name, kind, READONLY, 1);
            }
            Expression::Name(value) => {
                if value.name == "package" || value.name == "super" {
                    // `package` / `super` roots are reserved keywords the
                    // TextMate grammar highlights (see `lexical_kind`); emit
                    // nothing, but still return so they aren't classified as a
                    // value.
                    return;
                }
                if resolved
                    .and_then(|module| module.macro_invocation_for(value.syntax.id))
                    .is_some()
                {
                    self.mark_last(&value.syntax, &value.name, MACRO, READONLY, 2);
                    return;
                }
                if let Some(info) =
                    resolved.and_then(|module| module.compile_time_binding_for(value.syntax.id))
                {
                    let kind = match info.kind {
                        CompileTimeBindingKind::MacroParameter
                        | CompileTimeBindingKind::HelperParameter => PARAMETER,
                        CompileTimeBindingKind::Helper => FUNCTION,
                        CompileTimeBindingKind::Local => VARIABLE,
                        CompileTimeBindingKind::Builtin => TYPE,
                    };
                    self.mark_last(
                        &value.syntax,
                        &value.name,
                        kind,
                        modifiers | if info.mutable { MUTABLE } else { READONLY },
                        2,
                    );
                    return;
                }
                let symbol = resolved.and_then(|module| module.symbol_for(value.syntax.id));
                // A bare trait function reference, e.g. `to_string` used
                // unqualified: it has no ordinary symbol (trait methods
                // aren't materialized until an impl is picked at type-check
                // time), but it is always a function.
                let is_bare_trait_method = symbol.is_none()
                    && resolved.is_some_and(|module| {
                        !module
                            .trait_methods_for_expression(value.syntax.id)
                            .is_empty()
                    });
                let kind = symbol
                    .map(|symbol| {
                        self.symbols
                            .get(&symbol)
                            .copied()
                            .unwrap_or_else(|| self.value_symbol_kind(symbol))
                    })
                    .unwrap_or(if is_bare_trait_method {
                        FUNCTION
                    } else {
                        VARIABLE
                    });
                let usage_modifiers = symbol
                    .map(|symbol| {
                        let resolved = resolved.unwrap();
                        // `has_mutable_annotation` only sees a `mut` marker
                        // written directly on this binding; a binding inside
                        // a whole-`mut`-marked product pattern
                        // (`mut (x, y) => ...`) carries the permission on
                        // the enclosing pattern instead, so fall back to the
                        // checked parameter-mutation set too.
                        let mutated_parameter = self
                            .typed
                            .is_some_and(|typed| typed.is_mutated_parameter(symbol));
                        if resolved.has_mutable_annotation(symbol)
                            || resolved.is_signal_symbol(symbol)
                            || mutated_parameter
                        {
                            MUTABLE
                        } else if resolved.is_const_symbol(symbol) {
                            READONLY
                        } else {
                            0
                        }
                    })
                    .unwrap_or(if is_bare_trait_method { READONLY } else { 0 });
                self.mark_last(
                    &value.syntax,
                    &value.name,
                    kind,
                    modifiers | usage_modifiers,
                    2,
                );
            }
            Expression::String(_)
            | Expression::CString(_)
            | Expression::Char(_)
            | Expression::Byte(_)
            | Expression::Integer(_)
            | Expression::Float(_) => {}
        }
    }

    fn visibility(&mut self, visibility: &VisibilitySyntax) {
        self.mark_first(&visibility.syntax, "pub", MODIFIER, 0, 1);
        // `package` in `pub package` is a keyword the TextMate grammar
        // highlights; see the note in `lexical_kind`.
    }

    /// Marks the contextual `wrap`, `from`, or `opaque` marker of a type
    /// declaration body; an alias's `=` is an ordinary operator token. These are ordinary identifiers, so they need an
    /// explicit semantic token to match the TextMate grammar's modifier
    /// highlighting.
    fn type_declaration_marker(&mut self, declaration: &TypeDeclaration) {
        let Some(body) = &declaration.body else {
            return;
        };
        let text = match body.kind {
            TypeBodyKind::Alias => return,
            TypeBodyKind::Wrapper => "wrap",
            TypeBodyKind::From => "from",
            TypeBodyKind::Opaque => "opaque",
        };
        self.mark_first(&body.marker_syntax, text, MODIFIER, 0, 1);
    }

    fn pattern(&mut self, pattern: &Pattern, kind: u32, resolved: Option<&ResolvedModule>) {
        match pattern {
            Pattern::At(at) => {
                self.pattern(
                    &Pattern::Binding(Box::new(at.binding.as_ref().clone())),
                    kind,
                    resolved,
                );
                self.pattern(&at.pattern, kind, resolved);
            }
            Pattern::Binding(value) => {
                if resolved
                    .and_then(|module| module.type_for_pattern(value.syntax.id))
                    .is_some()
                {
                    self.mark_last(&value.syntax, &value.name, TYPE, READONLY, 1);
                    return;
                }
                let kind = resolved
                    .and_then(|module| module.compile_time_binding_for(value.syntax.id))
                    .map(|info| match info.kind {
                        CompileTimeBindingKind::MacroParameter
                        | CompileTimeBindingKind::HelperParameter => PARAMETER,
                        CompileTimeBindingKind::Helper => FUNCTION,
                        CompileTimeBindingKind::Local => VARIABLE,
                        CompileTimeBindingKind::Builtin => TYPE,
                    })
                    .unwrap_or(kind);
                // A binding inside a whole-`mut`-marked product pattern
                // (`mut (x, y) => ...`) carries the mutation permission on
                // the enclosing `Pattern::Product`, not on itself, so
                // `value.mutable` alone misses it — fall back to the
                // checked parameter-mutation set, which already flattens a
                // whole marker onto every destructured element.
                let mutable = value.mutable
                    || resolved
                        .and_then(|module| module.symbol_for(value.syntax.id))
                        .is_some_and(|symbol| {
                            self.typed
                                .is_some_and(|typed| typed.is_mutated_parameter(symbol))
                        });
                self.mark_last(
                    &value.syntax,
                    &value.name,
                    kind,
                    DECLARATION | DEFINITION | if mutable { MUTABLE } else { 0 },
                    1,
                );
                if let Some(symbol) = resolved.and_then(|module| module.symbol_for(value.syntax.id))
                {
                    self.symbols.insert(symbol, kind);
                }
                self.ty(&value.ty, resolved);
            }
            Pattern::Product(value) => {
                for element in &value.elements {
                    self.pattern(element, kind, resolved);
                }
                if let Some(annotation) = &value.annotation {
                    self.ty(annotation, resolved);
                }
            }
            Pattern::Nominal(value) => {
                self.mark_first(&value.syntax, &value.name, TYPE, 0, 1);
                if let Some(annotation) = &value.annotation {
                    self.ty(annotation, resolved);
                }
                self.pattern(&value.argument, kind, resolved);
            }
            Pattern::Wildcard(value) => self.ty(&value.ty, resolved),
            Pattern::StringLiteral(_) | Pattern::CharLiteral(_) | Pattern::Splice(_) => {}
        }
    }

    fn type_parameter(
        &mut self,
        parameter: &TypeParameterPattern,
        resolved: Option<&ResolvedModule>,
    ) {
        match parameter {
            TypeParameterPattern::Binding(value) => self.mark_last(
                &value.syntax,
                &value.name,
                TYPE_PARAMETER,
                DECLARATION | DEFINITION | READONLY,
                1,
            ),
            TypeParameterPattern::Effect(value) => self.mark_last(
                &value.syntax,
                &value.name,
                TYPE_PARAMETER,
                DECLARATION | DEFINITION | READONLY,
                1,
            ),
            TypeParameterPattern::Product(value) => {
                for element in &value.elements {
                    self.type_parameter(element, resolved);
                }
            }
            TypeParameterPattern::Splice(_) => {}
        }
        let _ = resolved;
    }

    fn trait_bound(&mut self, bound: &TraitBound, resolved: Option<&ResolvedModule>) {
        self.mark_last(
            &bound.trait_name.syntax,
            &bound.trait_name.name,
            INTERFACE,
            0,
            1,
        );
        for argument in &bound.arguments {
            self.ty(argument, resolved);
        }
    }

    fn ty(&mut self, ty: &Type, resolved: Option<&ResolvedModule>) {
        match ty {
            Type::Forall(ty) => {
                for parameter in &ty.generics.parameters {
                    self.type_parameter(parameter, resolved);
                }
                for bound in &ty.generics.trait_bounds {
                    self.trait_bound(bound, resolved);
                }
                for bound in &ty.generics.equality_bounds {
                    self.ty(&bound.left, resolved);
                    self.ty(&bound.right, resolved);
                }
                for bound in &ty.generics.subtype_bounds {
                    self.ty(&bound.supertype, resolved);
                }
                self.ty(&ty.body, resolved);
            }

            Type::Named(value) => {
                if let Some(namespace) = &value.namespace {
                    self.mark_first(&value.syntax, namespace, NAMESPACE, 0, 1);
                }
                self.mark_last(
                    &value.syntax,
                    &value.name,
                    if resolved
                        .and_then(|m| m.type_parameter_for(value.syntax.id))
                        .is_some()
                    {
                        TYPE_PARAMETER
                    } else {
                        TYPE
                    },
                    0,
                    1,
                );
            }
            Type::Product(value) => {
                for element in &value.elements {
                    if let Some(name) = &element.name {
                        self.mark_first(&element.syntax, name, PROPERTY, DECLARATION, 1);
                    }
                    self.ty(&element.ty, resolved);
                }
            }
            Type::Sum(value) => {
                for ty in &value.alternatives {
                    self.ty(ty, resolved);
                }
            }
            Type::Function(value) => {
                self.ty(&value.parameter, resolved);
                for resource in &value.effects.resources {
                    self.ty(&resource.value_type, resolved);
                }
                self.ty(&value.result, resolved);
            }
            Type::Application(value) => {
                self.ty(&value.callee, resolved);
                self.ty(&value.argument, resolved);
            }
            Type::EffectApplication(value) => {
                self.ty(&value.callee, resolved);
                for resource in &value.effects.resources {
                    self.ty(&resource.value_type, resolved);
                }
            }
            Type::Array(value) => {
                self.ty(&value.element, resolved);
                self.ty(&value.count, resolved);
            }
            Type::Inferred(_)
            | Type::NumberLiteral(_)
            | Type::StringLiteral(_)
            | Type::Splice(_) => {}
        }
    }

    fn resolved_references(&mut self, _module: &Module, _resolved: &ResolvedModule) {
        // References are classified during the recursive pass after declaration
        // symbols have been collected from source order. Forward global symbols
        // retain the syntax-aware fallback category in this first implementation.
    }

    /// Classifies the namespace/type segments of a resolved qualified
    /// access chain's receiver, e.g. `std` and `io` in `std.io.println`, or
    /// `List` in `List.push` (a companion access, classified as TYPE rather
    /// than NAMESPACE). Every node visited here is, by construction, part of
    /// a chain that already resolved as a qualified path — so even a
    /// segment without its own module (e.g. `std`, a virtual root with no
    /// backing module) is still structurally a namespace, and is painted
    /// NAMESPACE the same as `use std.io`'s path segments, rather than
    /// falling back to ordinary name classification.
    fn qualified_receiver(&mut self, expression: &Expression, resolved: Option<&ResolvedModule>) {
        let Some(resolved) = resolved else { return };
        match expression {
            Expression::Name(name) if name.name == "package" || name.name == "super" => {
                // `package` / `super` roots are keywords the TextMate grammar
                // highlights, not namespace segments; emit nothing.
            }
            Expression::Name(name) => match resolved.namespace_for(name.syntax.id) {
                Some(module) => {
                    let kind = if resolved.companion_type_for_module(module).is_some() {
                        TYPE
                    } else {
                        NAMESPACE
                    };
                    self.mark_last(&name.syntax, &name.name, kind, READONLY, 2);
                }
                None => self.mark_last(&name.syntax, &name.name, NAMESPACE, 0, 1),
            },
            Expression::Access(access) => {
                self.qualified_receiver(&access.value, Some(resolved));
                if let Accessor::Name(name) = &access.accessor {
                    match resolved.namespace_for(access.syntax.id) {
                        Some(module) => {
                            let kind = if resolved.companion_type_for_module(module).is_some() {
                                TYPE
                            } else {
                                NAMESPACE
                            };
                            self.mark_last(&access.syntax, name, kind, READONLY, 2);
                        }
                        None => self.mark_last(&access.syntax, name, NAMESPACE, 0, 1),
                    }
                }
            }
            _ => {}
        }
    }

    fn mark_first(&mut self, syntax: &Syntax, name: &str, kind: u32, modifiers: u32, priority: u8) {
        if let Some(range) =
            crate::lsp::source_projection::named_range(syntax, name, false, self.path)
        {
            self.insert(
                range.start,
                range.end,
                kind,
                modifiers,
                priority + self.priority_boost,
            );
        }
    }

    fn mark_last(&mut self, syntax: &Syntax, name: &str, kind: u32, modifiers: u32, priority: u8) {
        if let Some(range) =
            crate::lsp::source_projection::named_range(syntax, name, true, self.path)
        {
            self.insert(
                range.start,
                range.end,
                kind,
                modifiers,
                priority + self.priority_boost,
            );
        }
    }

    fn insert(&mut self, start: usize, end: usize, kind: u32, modifiers: u32, priority: u8) {
        let token = RawToken {
            start,
            end,
            kind,
            modifiers,
            priority,
        };
        self.tokens
            .entry((start, end))
            .and_modify(|current| {
                if priority >= current.priority {
                    *current = token;
                }
            })
            .or_insert(token);
    }

    fn finish(self) -> Vec<SemanticEntry> {
        let mut raw = self.tokens.into_values().collect::<Vec<_>>();
        // Narrower tokens (e.g. an interpolated `$name` inside a string
        // template) take precedence over wider tokens that merely contain
        // them (e.g. the string literal's own token). Placing narrow tokens
        // first lets wider ones be clipped around whatever already claimed
        // that range, instead of emitting overlapping ranges that clients
        // can't render.
        raw.sort_by_key(|token| (token.end - token.start, token.start));

        let mut result: Vec<RawToken> = Vec::new();
        for token in raw {
            let mut segments = vec![(token.start, token.end)];
            for placed in &result {
                if placed.start >= token.end || placed.end <= token.start {
                    continue;
                }
                segments = segments
                    .into_iter()
                    .flat_map(|(start, end)| clip(start, end, placed.start, placed.end))
                    .collect();
            }
            for (start, end) in segments {
                if start < end {
                    result.push(RawToken {
                        start,
                        end,
                        ..token
                    });
                }
            }
        }

        result.sort_by_key(|token| (token.start, token.end));
        result
            .into_iter()
            .map(|token| SemanticEntry {
                start: token.start,
                end: token.end,
                token_type: token.kind,
                modifiers: token.modifiers,
            })
            .collect()
    }
}

fn clip(start: usize, end: usize, hole_start: usize, hole_end: usize) -> Vec<(usize, usize)> {
    let mut parts = Vec::new();
    if start < hole_start {
        parts.push((start, hole_start.min(end)));
    }
    if hole_end < end {
        parts.push((hole_end.max(start), end));
    }
    parts
}

pub fn encode(source: &str, entries: &[SemanticEntry]) -> Vec<SemanticToken> {
    let lines = LineIndex::new(source);
    let mut absolute = Vec::new();
    for token in entries {
        for (start, end) in split_lines(source, token.start, token.end) {
            let (line, column) = lines.position(start);
            let length = source[start..end].encode_utf16().count() as u32;
            if length > 0 {
                absolute.push((line, column, length, token.token_type, token.modifiers));
            }
        }
    }
    absolute.sort_by_key(|token| (token.0, token.1));
    let mut previous_line = 0;
    let mut previous_column = 0;
    absolute
        .into_iter()
        .map(|(line, column, length, kind, modifiers)| {
            let delta_line = line - previous_line;
            let delta_start = if delta_line == 0 {
                column - previous_column
            } else {
                column
            };
            previous_line = line;
            previous_column = column;
            SemanticToken {
                delta_line,
                delta_start,
                length,
                token_type: kind,
                token_modifiers_bitset: modifiers,
            }
        })
        .collect()
}

fn split_lines(source: &str, mut start: usize, end: usize) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    while start < end {
        let tail = &source[start..end];
        let line_end = tail
            .find(['\r', '\n'])
            .map(|offset| start + offset)
            .unwrap_or(end);
        if line_end > start {
            ranges.push((start, line_end));
        }
        if line_end == end {
            break;
        }
        start = line_end + 1;
        if source.as_bytes().get(line_end) == Some(&b'\r')
            && source.as_bytes().get(start) == Some(&b'\n')
        {
            start += 1;
        }
    }
    ranges
}

/// The offsets where `source`'s lines start, to find many positions in it
/// without scanning it from the start each time. A line ends at `\r`, `\n` or
/// `\r\n`, as [`position`] counts them.
pub struct LineIndex<'a> {
    source: &'a str,
    starts: Vec<usize>,
}

impl<'a> LineIndex<'a> {
    pub fn new(source: &'a str) -> Self {
        let bytes = source.as_bytes();
        let mut starts = vec![0];
        for (offset, byte) in bytes.iter().enumerate() {
            match byte {
                b'\r' => starts.push(offset + 1),
                b'\n' if offset == 0 || bytes[offset - 1] != b'\r' => starts.push(offset + 1),
                _ => {}
            }
        }
        Self { source, starts }
    }

    /// The same as [`position`]`(source, offset)`.
    pub fn position(&self, offset: usize) -> (u32, u32) {
        // The last line starting at or before `offset`. In the line, a
        // character that starts before `offset` is counted, as `position`
        // counts it.
        let line = self
            .starts
            .partition_point(|start| *start <= offset)
            .saturating_sub(1);
        let start = self.starts[line];
        let mut column = 0;
        for (index, character) in self.source[start..].char_indices() {
            if start + index >= offset {
                break;
            }
            match character {
                // The `\n` of a `\r\n`, which starts this line.
                '\n' => column = 0,
                _ => column += character.len_utf16() as u32,
            }
        }
        (line as u32, column)
    }
}

pub fn position(source: &str, offset: usize) -> (u32, u32) {
    let mut line = 0;
    let mut column = 0;
    let mut bytes = 0;
    let mut previous_was_cr = false;
    for character in source.chars() {
        if bytes >= offset {
            break;
        }
        bytes += character.len_utf8();
        match character {
            '\n' => {
                if !previous_was_cr {
                    line += 1;
                }
                column = 0;
            }
            '\r' => {
                line += 1;
                column = 0;
            }
            _ => column += character.len_utf16() as u32,
        }
        previous_was_cr = character == '\r';
    }
    (line, column)
}

pub fn offset(source: &str, position: lsp_types::Position) -> Option<usize> {
    let mut line = 0;
    let mut column = 0;
    let mut end = 0;
    let mut characters = source.char_indices().peekable();
    while let Some((index, character)) = characters.next() {
        if line == position.line && column == position.character {
            return Some(index);
        }
        match character {
            '\r' => {
                line += 1;
                column = 0;
                end = index + 1;
                if characters.peek().is_some_and(|(_, next)| *next == '\n') {
                    end = characters
                        .next()
                        .map_or(source.len(), |(index, _)| index + 1);
                }
            }
            '\n' => {
                line += 1;
                column = 0;
                end = index + 1;
            }
            _ => {
                let width = character.len_utf16() as u32;
                if line == position.line && position.character < column + width {
                    return None;
                }
                column += width;
                end = index + character.len_utf8();
            }
        }
    }
    (line == position.line && column == position.character).then_some(end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn highlights_nominal_pattern_annotation_types() {
        let source = "type Clock wrap I32\ndef read = ((Clock value): Clock) => value\n";
        let module = parse(source).unwrap();
        let labels = labels(source, &tokens(source, Some(&module), None, None));
        assert_eq!(
            labels
                .iter()
                .filter(|label| **label == ("Clock", TYPE))
                .count(),
            3,
            "{labels:?}"
        );
    }

    #[test]
    fn highlights_function_effect_lower_bound_types() {
        let source = "type Clock wrap I32\ndef read = () =>{Clock} ()\n";
        let module = parse(source).unwrap();
        let labels = labels(source, &tokens(source, Some(&module), None, None));
        assert_eq!(
            labels
                .iter()
                .filter(|label| **label == ("Clock", TYPE))
                .count(),
            2,
            "{labels:?}"
        );
    }

    #[test]
    fn legend_order_is_stable() {
        let legend = legend();
        assert_eq!(
            legend.token_types[FUNCTION as usize],
            SemanticTokenType::FUNCTION
        );
        assert_eq!(
            legend.token_types[COMMENT as usize],
            SemanticTokenType::COMMENT
        );
        assert_eq!(legend.token_types[MACRO as usize], SemanticTokenType::MACRO);
        assert_eq!(
            legend.token_types[MODIFIER as usize],
            SemanticTokenType::MODIFIER
        );
        assert_eq!(
            legend.token_modifiers[0],
            SemanticTokenModifier::DECLARATION
        );
    }

    #[test]
    fn malformed_source_keeps_lexical_tokens() {
        // Keywords are left to the TextMate grammar (see `lexical_kind`), but
        // the lexical fallback still classifies strings/numbers/comments even
        // when the parse fails.
        let result = tokens("def broken = \"unterminated", None, None, None);
        assert!(result.iter().any(|token| token.token_type == STRING));
        assert!(result.iter().all(|token| token.token_type != KEYWORD));
    }

    #[test]
    fn positions_use_utf16_and_crlf_lines() {
        assert_eq!(position("😀x\r\ny", "😀".len()), (0, 2));
        assert_eq!(position("😀x\r\ny", "😀x\r\n".len()), (1, 0));
        assert_eq!(position("x\ry", "x\r".len()), (1, 0));
        let samples = [
            "",
            "x",
            "😀x\r\ny",
            "x\ry\n\nz\r\n\r\nw😀",
            "\n\r\r\n\n",
            "ab\r\n",
        ];
        for source in samples {
            let lines = LineIndex::new(source);
            for offset in 0..=source.len() + 1 {
                assert_eq!(
                    lines.position(offset),
                    position(source, offset),
                    "{source:?} at {offset}"
                );
            }
        }
        assert_eq!(
            offset("😀x\r\ny", lsp_types::Position::new(0, 2)),
            Some("😀".len())
        );
        assert_eq!(
            offset("😀x\r\ny", lsp_types::Position::new(1, 0)),
            Some("😀x\r\n".len())
        );
    }

    #[test]
    fn classifies_core_ast_roles() {
        let source = concat!(
            "use tools\n",
            "type Item = I32\n",
            "trait Show T { show: T -> String }\n",
            "macro identity: Expr -> Expr = value => parse_quote { $value }\n",
            "def project: <T> T -> T = <T> value => (field: value).field\n",
            "mod child { def nested = () => 1 }\n",
            "type Clock wrap I32\n",
            "def read: () ->{Clock} Clock = () => resource Clock\n",
            "with Clock = Clock 1 { read () }\n",
            "let signal counter = 0\n",
        );
        let module = parse(source).unwrap();
        let labels = labels(source, &tokens(source, Some(&module), None, None));
        for expected in [
            ("tools", NAMESPACE),
            ("Item", TYPE),
            ("Show", INTERFACE),
            ("identity", MACRO),
            ("project", VARIABLE),
            ("T", TYPE_PARAMETER),
            ("value", PARAMETER),
            ("field", PROPERTY),
            ("child", NAMESPACE),
            ("nested", VARIABLE),
            ("signal", MODIFIER),
        ] {
            assert!(
                labels.contains(&expected),
                "missing {expected:?} in {labels:?}"
            );
        }
        // Control / declaration keywords (`resource`, `with`, `use`, `def`,
        // ...) are left to the TextMate grammar and get no semantic token.
        for absent in [("resource", KEYWORD), ("with", KEYWORD), ("use", KEYWORD)] {
            assert!(
                !labels.contains(&absent),
                "unexpected {absent:?} in {labels:?}"
            );
        }
    }

    #[test]
    fn classifies_contextual_type_body_markers_as_modifiers() {
        let source = concat!(
            "type Alias = I32\n",
            "type Nominal wrap pub I32\n",
            "type Hidden opaque\n",
            "type Marker\n",
        );
        let module = parse(source).unwrap();
        let labels = labels(source, &tokens(source, Some(&module), None, None));
        for expected in [("wrap", MODIFIER), ("opaque", MODIFIER)] {
            assert!(
                labels.contains(&expected),
                "missing {expected:?} in {labels:?}"
            );
        }
        assert!(
            !labels.contains(&("Marker", MODIFIER)),
            "a singleton name is not a body marker: {labels:?}"
        );
    }

    #[test]
    fn classifies_quotation_calls_semantically() {
        let source = concat!(
            "macro bare = value: Expr => quote { $value }\n",
            "macro qualified = value: Expr => std.syntax.parse_quote { $value }\n",
        );
        let module = parse(source).unwrap();
        let labels = labels(source, &tokens(source, Some(&module), None, None));
        assert!(labels.contains(&("quote", MACRO)), "labels: {labels:?}");
        assert!(
            labels.contains(&("parse_quote", MACRO)),
            "labels: {labels:?}"
        );
    }

    #[test]
    fn resolution_propagates_forward_function_kinds() {
        let source = "def first = () => second ()\ndef second = () => 1\n";
        let path = std::env::temp_dir().join("staple-semantic-forward.sta");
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
        let labels = labels(
            source,
            &tokens(source, Some(&module), Some(typed.resolved()), Some(&typed)),
        );
        assert!(
            labels
                .iter()
                .filter(|token| **token == ("second", FUNCTION))
                .count()
                >= 2
        );
    }

    #[test]
    fn classifies_resolved_macro_invocations_and_qualifiers() {
        let root = std::env::temp_dir().join(format!(
            "staple-semantic-macro-invocations-{}",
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
            "macro @identity: Item -> Item = item: Item => item\n",
            "let selected = choose (discarded 0)\n",
            "let inferred_value = inferred 4\n",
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
        let labels = labels(
            source,
            &tokens(source, Some(&module), Some(typed.resolved()), Some(&typed)),
        );

        assert!(
            labels
                .iter()
                .filter(|token| **token == ("choose", MACRO))
                .count()
                >= 3,
            "labels: {labels:?}"
        );
        assert!(labels.contains(&("identity", MACRO)), "labels: {labels:?}");
        assert!(labels.contains(&("inferred", MACRO)), "labels: {labels:?}");
        assert!(
            labels.contains(&("dependency", NAMESPACE)),
            "labels: {labels:?}"
        );
        assert!(labels.contains(&("imported", MACRO)), "labels: {labels:?}");

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn classifies_generic_trait_implementation_generics() {
        let source = concat!(
            "trait Bound T { check: T -> Bool }\n",
            "trait Target T { act: move T -> T }\n",
            "impl Bound I32 { check = value => True }\n",
            "impl <T where Bound T> Target T { act = move value => value }\n",
        );
        let path = std::env::temp_dir().join("staple-semantic-generic-impl.sta");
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
        let labels = labels(
            source,
            &tokens(source, Some(&module), Some(typed.resolved()), Some(&typed)),
        );
        assert!(
            labels
                .iter()
                .filter(|token| **token == ("T", TYPE_PARAMETER))
                .count()
                >= 2,
            "labels: {labels:?}"
        );
        assert!(
            labels
                .iter()
                .filter(|token| **token == ("Bound", INTERFACE))
                .count()
                >= 2,
            "labels: {labels:?}"
        );
    }

    #[test]
    fn classifies_quotation_macro_declarations() {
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
        let labels = labels(
            &source,
            &tokens(&source, Some(&module), Some(typed.resolved()), Some(&typed)),
        );

        assert!(
            labels.contains(&("parse_quote", MACRO)),
            "labels: {labels:?}"
        );
        assert!(labels.contains(&("quote", MACRO)), "labels: {labels:?}");
    }

    #[test]
    fn binding_colour_follows_checked_type_instead_of_keyword() {
        let source = concat!(
            "def regular = 1\n",
            "let callable = () => 1\n",
            "let result = regular\n",
            "callable ()\n",
        );
        let path = std::env::temp_dir().join("staple-semantic-binding-types.sta");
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
        let labels = labels(
            source,
            &tokens(source, Some(&module), Some(typed.resolved()), Some(&typed)),
        );

        assert!(labels.contains(&("regular", VARIABLE)));
        assert!(labels.contains(&("callable", FUNCTION)));
        assert!(
            labels
                .iter()
                .filter(|token| **token == ("callable", FUNCTION))
                .count()
                >= 2
        );
    }

    #[test]
    fn classifies_at_pattern_aliases_and_nested_bindings() {
        let source = concat!(
            "def sum = pair@(left: I32, right: I32) => pair.0 + left + right\n",
            "sum (20, 22)\n",
        );
        let path = std::env::temp_dir().join("staple-semantic-at-patterns.sta");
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
        let labels = labels(
            source,
            &tokens(source, Some(&module), Some(typed.resolved()), Some(&typed)),
        );

        for name in ["pair", "left", "right"] {
            assert!(labels.contains(&(name, PARAMETER)), "labels: {labels:?}");
        }
    }

    #[test]
    fn imported_binding_references_follow_their_checked_type() {
        let root = std::env::temp_dir().join(format!(
            "staple-semantic-import-types-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("dependency.sta"),
            "pub mod\npub let imported_function = () => 1\npub def imported_value = 2\n",
        )
        .unwrap();
        let source = concat!(
            "use dependency.(imported_function, imported_value)\n",
            "imported_function ()\n",
            "imported_value\n",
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
        let labels = labels(
            source,
            &tokens(source, Some(&module), Some(typed.resolved()), Some(&typed)),
        );

        assert!(labels.contains(&("imported_function", FUNCTION)));
        assert!(labels.contains(&("imported_value", VARIABLE)));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn classifies_outer_references_inside_a_macros_own_body() {
        // A macro's body is never resolved or type-checked as ordinary code
        // (it runs as compiled macro code), so a reference to
        // an outer function made directly from within it (not inside a
        // `quote`/`parse_quote` template) used to have no symbol and no
        // checked type at all, leaving it classified as a plain unresolved
        // variable instead of the function it actually is.
        let source = "macro always_fail = e: Expr => panic \"internal error\"\n";
        let path = std::env::temp_dir().join("staple-semantic-macro-body-outer-ref.sta");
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
        let labels = labels(
            source,
            &tokens(source, Some(&module), Some(typed.resolved()), Some(&typed)),
        );

        assert!(
            labels.contains(&("panic", FUNCTION)),
            "expected `panic` to be classified as a function: {labels:?}"
        );
    }

    #[test]
    fn imported_items_are_classified_in_use_declarations() {
        let root =
            std::env::temp_dir().join(format!("staple-semantic-use-items-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("dependency.sta"),
            concat!(
                "pub mod\n",
                "pub let value = 1\n",
                "pub def callable = () => 1\n",
                "pub type Number = I32\n",
                "pub trait Printable T {}\n",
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
        let classified = entries(source, Some(&module), Some(typed.resolved()), Some(&typed))
            .into_iter()
            .map(|entry| (&source[entry.start..entry.end], entry.token_type))
            .collect::<Vec<_>>();

        for expected in [
            ("value", VARIABLE),
            ("Number", TYPE),
            ("Printable", INTERFACE),
            ("identity", MACRO),
            ("callable", FUNCTION),
            ("invoke", FUNCTION),
        ] {
            assert!(
                classified.contains(&expected),
                "missing {expected:?} in {classified:?}"
            );
        }

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn classifies_package_root_segments_as_namespaces() {
        let root = std::env::temp_dir().join(format!(
            "staple-semantic-package-root-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(root.join("outer")).unwrap();
        std::fs::write(root.join("outer.sta"), "pub mod\n").unwrap();
        std::fs::write(
            root.join("outer/inner.sta"),
            "pub mod\npub let answer = 42\n",
        )
        .unwrap();
        let source = concat!(
            "use package.outer.inner.answer\n",
            "let value: I32 = package.outer.inner.answer\n",
            "value\n",
        );
        let path = root.join("main.sta");
        let program = ProgramLoader::new()
            .with_module_root(&root)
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
        let labels = labels(
            source,
            &tokens(source, Some(&module), Some(typed.resolved()), Some(&typed)),
        );

        // The `package` path root is a keyword left to the TextMate grammar;
        // the classifier emits no semantic token for it (in particular it is
        // never misclassified as a namespace segment).
        assert!(
            !labels.iter().any(|token| token.0 == "package"),
            "labels: {labels:?}"
        );
        for segment in ["outer", "inner"] {
            assert!(
                labels.contains(&(segment, NAMESPACE)),
                "missing {segment:?} in {labels:?}"
            );
        }

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn classifies_macro_meta_locals_parameters_and_helpers() {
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
        let labels = labels(
            &source,
            &tokens(&source, Some(&module), Some(typed.resolved()), Some(&typed)),
        );

        assert!(
            labels
                .iter()
                .filter(|token| **token == ("body", PARAMETER))
                .count()
                >= 2,
            "{labels:?}"
        );
        assert!(
            labels
                .iter()
                .filter(|token| **token == ("otherwise", VARIABLE))
                .count()
                >= 2,
            "{labels:?}"
        );
        assert!(
            labels
                .iter()
                .any(|token| *token == ("when_clauses", FUNCTION)),
            "{labels:?}"
        );
    }

    #[test]
    fn string_template_interpolations_are_not_covered_by_the_string_token() {
        let source = "let count = 1\nlet doubled = 2\n\"count: $count, doubled: $doubled\"\n";
        let module = parse(source).unwrap();
        let classified = entries(source, Some(&module), None, None);

        for a in &classified {
            for b in &classified {
                if a.start == b.start && a.end == b.end {
                    continue;
                }
                assert!(
                    a.start >= b.end || b.start >= a.end,
                    "overlapping entries: {a:?} vs {b:?}"
                );
            }
        }

        let labels = classified
            .iter()
            .map(|entry| (&source[entry.start..entry.end], entry.token_type))
            .collect::<Vec<_>>();
        assert!(labels.contains(&("count", VARIABLE)), "labels: {labels:?}");
        assert!(
            labels.contains(&("doubled", VARIABLE)),
            "labels: {labels:?}"
        );
    }

    #[test]
    fn brace_interpolations_classify_their_inner_expression() {
        let source = "\"1 + 2 = ${1 + 2}\"\n";
        let module = parse(source).unwrap();
        let classified = entries(source, Some(&module), None, None);

        for a in &classified {
            for b in &classified {
                if a.start == b.start && a.end == b.end {
                    continue;
                }
                assert!(
                    a.start >= b.end || b.start >= a.end,
                    "overlapping entries: {a:?} vs {b:?}"
                );
            }
        }

        let labels = classified
            .iter()
            .map(|entry| (&source[entry.start..entry.end], entry.token_type))
            .collect::<Vec<_>>();
        assert!(labels.contains(&("1", NUMBER)), "labels: {labels:?}");
        assert!(labels.contains(&("2", NUMBER)), "labels: {labels:?}");
        assert!(labels.contains(&("+", OPERATOR)), "labels: {labels:?}");
    }

    #[test]
    fn classifies_trait_qualified_access() {
        let source = concat!(
            "trait ToString T { to_string: T -> String }\n",
            "impl ToString I32 { to_string = value => \"\" }\n",
            "def f: I32 -> String = ToString.to_string\n",
        );
        let path = std::env::temp_dir().join("staple-semantic-trait-access.sta");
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
        let classified = entries(source, Some(&module), Some(typed.resolved()), Some(&typed));

        let use_site = source.rfind("ToString.to_string").unwrap();
        let trait_start = use_site;
        let member_start = use_site + "ToString.".len();
        assert_eq!(
            classified
                .iter()
                .find(|entry| entry.start == trait_start)
                .map(|entry| entry.token_type),
            Some(INTERFACE),
            "entries: {classified:?}"
        );
        assert_eq!(
            classified
                .iter()
                .find(|entry| entry.start == member_start)
                .map(|entry| entry.token_type),
            Some(FUNCTION),
            "entries: {classified:?}"
        );
    }

    #[test]
    fn classifies_bare_trait_function() {
        let source = concat!(
            "type Wrapper wrap I32\n",
            "impl ToString Wrapper { to_string = value => \"\" }\n",
            "def f: Wrapper -> String = to_string\n",
        );
        let path = std::env::temp_dir().join("staple-semantic-trait-bare.sta");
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
        let classified = entries(source, Some(&module), Some(typed.resolved()), Some(&typed));

        let use_site = source.rfind("= to_string").unwrap() + "= ".len();
        assert_eq!(
            classified
                .iter()
                .find(|entry| entry.start == use_site)
                .map(|entry| entry.token_type),
            Some(FUNCTION),
            "entries: {classified:?}"
        );
    }

    #[test]
    fn classifies_companion_qualified_access() {
        let source = concat!(
            "type Box wrap I32\n",
            "companion Box {\n",
            "    pub def create = () => 1\n",
            "}\n",
            "let value = Box.create\n",
        );
        let path = std::env::temp_dir().join("staple-semantic-companion-access.sta");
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
        let classified = entries(source, Some(&module), Some(typed.resolved()), Some(&typed));

        let box_start = source.rfind("Box.create").unwrap();
        let create_start = box_start + "Box.".len();
        assert_eq!(
            classified
                .iter()
                .find(|entry| entry.start == box_start)
                .map(|entry| entry.token_type),
            Some(TYPE),
            "entries: {classified:?}"
        );
        assert_eq!(
            classified
                .iter()
                .find(|entry| entry.start == create_start)
                .map(|entry| entry.token_type),
            Some(FUNCTION),
            "entries: {classified:?}"
        );
    }

    #[test]
    fn classifies_namespace_qualified_access() {
        // `println`'s module (`io`) is resolved directly. `std` itself is a
        // virtual root with no backing module of its own, so it can't be
        // resolved the same way — but since it's still structurally part of
        // a resolved qualified path, it's painted NAMESPACE too, matching
        // `use std.io`'s path segments rather than falling back to ordinary
        // name classification.
        let source = "let f = std.io.println\n";
        let path = std::env::temp_dir().join("staple-semantic-namespace-access.sta");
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
        let classified = entries(source, Some(&module), Some(typed.resolved()), Some(&typed));

        let std_start = source.find("std").unwrap();
        let io_start = source.find(".io").unwrap() + 1;
        let println_start = source.find("println").unwrap();

        for (start, expected) in [
            (std_start, NAMESPACE),
            (io_start, NAMESPACE),
            (println_start, FUNCTION),
        ] {
            assert_eq!(
                classified
                    .iter()
                    .find(|entry| entry.start == start)
                    .map(|entry| entry.token_type),
                Some(expected),
                "entries: {classified:?}"
            );
        }
    }

    #[test]
    fn mutable_parameter_is_underlined_at_every_usage() {
        let source = "def foo = (mut x: I32, mut y: Bool) => {\n    x\n}\n";
        let path = std::env::temp_dir().join("staple-semantic-mutable-parameter.sta");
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
        let classified = entries(source, Some(&module), Some(typed.resolved()), Some(&typed));

        let declaration_start = source.find("x:").unwrap();
        let usage_start = source.rfind('x').unwrap();
        for start in [declaration_start, usage_start] {
            let entry = classified
                .iter()
                .find(|entry| entry.start == start)
                .unwrap_or_else(|| panic!("no entry at {start}: {classified:?}"));
            assert_eq!(
                entry.modifiers & MUTABLE,
                MUTABLE,
                "expected `x` at {start} to be marked mutable: {classified:?}"
            );
        }
    }

    #[test]
    fn whole_mut_product_pattern_underlines_every_destructured_element() {
        let source = "def foo = mut (x: I32, y: I32) => {\n    x = 32\n    y = 64\n}\n";
        let path = std::env::temp_dir().join("staple-semantic-whole-mut-product.sta");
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
        let classified = entries(source, Some(&module), Some(typed.resolved()), Some(&typed));

        for (declaration_needle, usage_needle) in [("x: I32", "x = 32"), ("y: I32", "y = 64")] {
            let declaration_start = source.find(declaration_needle).unwrap();
            let usage_start = source.find(usage_needle).unwrap();
            for start in [declaration_start, usage_start] {
                let entry = classified
                    .iter()
                    .find(|entry| entry.start == start)
                    .unwrap_or_else(|| panic!("no entry at {start}: {classified:?}"));
                assert_eq!(
                    entry.modifiers & MUTABLE,
                    MUTABLE,
                    "expected the binding at {start} to be marked mutable: {classified:?}"
                );
            }
        }
    }

    #[test]
    fn as_conversion_does_not_leak_synthesized_tokens() {
        let source = "use std.cinterop.CString\nlet x = 1 as I64\n";
        let module = parse(source).unwrap();
        let labels = labels(source, &tokens(source, Some(&module), None, None));

        assert_eq!(labels[0], ("std", NAMESPACE), "labels: {labels:?}");
        assert_eq!(labels[1], ("cinterop", NAMESPACE), "labels: {labels:?}");
    }

    fn labels<'a>(source: &'a str, tokens: &[SemanticToken]) -> Vec<(&'a str, u32)> {
        let lines = source.split('\n').collect::<Vec<_>>();
        let mut line = 0;
        let mut column = 0;
        let mut result = Vec::new();
        for token in tokens {
            line += token.delta_line;
            column = if token.delta_line == 0 {
                column + token.delta_start
            } else {
                token.delta_start
            };
            let text = &lines[line as usize][column as usize..(column + token.length) as usize];
            result.push((text, token.token_type));
        }
        result
    }
    #[test]
    fn classifies_function_value_generic_declarations() {
        let source = "def identity = <T> move x: T => T :: x\n";
        let module = parse(source).unwrap();
        let labels = labels(source, &tokens(source, Some(&module), None, None));
        assert!(labels.contains(&("T", TYPE_PARAMETER)), "{labels:?}");
    }
}
