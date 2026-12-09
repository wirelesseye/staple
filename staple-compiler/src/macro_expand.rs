use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
    sync::Arc,
};

pub(crate) mod check_program;
use crate::macro_runtime::args::ArgTree;
mod arg_trees;
mod closure;
pub(crate) mod compiled_call;
mod constants;
mod fast_constants;
pub(crate) mod lower_quote;
mod parse;
mod scan;
mod stage_items;
mod staged;
pub(crate) mod syntax_ops;
mod templates;
mod traits;

use syntax_ops::{
    LeafKind, ParsedLeaf, append_syntax_tokens, fill_quote, is_structured_product_type, item_syntax,
    matches_single_token, matching_angle_close, matching_close, parse_leaf, root_hygiene,
    skip_trivia, syntax_slice,
};

use crate::program::source_location_at;
use crate::{FloatType, IntegerType, ModuleId, Program, ResolvedMacro};
pub(crate) use parse::is_macro_runtime_intrinsic;
use closure::{ClosureIndex, Lookup, MacroClosure};
use parse::SyntaxIntrinsic;
use staple_syntax::{
    Accessor, BinaryOperator, Binding, BindingKind, BlockExpression, Diagnostic, Expression, Item,
    LogicalOperator, MacroDeclaration, ModifierArgument, ModifierInvocation, Pattern,
    SelectedImport, Span, Syntax, SyntaxId, Type, UseDeclaration, UseKind, Visibility,
    VisibilityKind, VisibilitySyntax,
};

const MAX_EXPANSION_DEPTH: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct MacroKey {
    module: ModuleId,
    name: String,
    modifier: bool,
    syntax: SyntaxId,
}

#[derive(Clone)]
enum MacroKind {
    User(Expression),
    CString,
    /// `std.source.line`, `std.source.column`, and `std.source.file`.
    SourceLocation(SourceLocationMacro),
    Doc,
    Feature,
    NoPrelude,
    TrackCaller,
    SizedOpaque,
    RecursiveConstructor,
    SyntaxNode,
    Quote,
    ParseQuote,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SourceLocationMacro {
    Line,
    Column,
    File,
}

impl SourceLocationMacro {
    fn name(self) -> &'static str {
        match self {
            Self::Line => "line",
            Self::Column => "column",
            Self::File => "file",
        }
    }
}

/// A file-backed module's source, used to answer `std.source` macros.
struct SourceFile {
    /// The path reported by `file`.
    path: String,
    /// The path a `panic` names, which also puts a standard-library file under
    /// the `std` directory the way a compiled panic does.
    panic_path: String,
    /// The lossless token stream of the whole file.
    tokens: Arc<[staple_syntax::SyntaxToken]>,
    /// The file text, reconstructed from `tokens` on first use.
    text: Option<String>,
}

#[derive(Clone)]
struct MacroDefinition {
    key: MacroKey,
    declaration: MacroDeclaration,
    arity: usize,
    parameters: Vec<MetaType>,
    result: MetaType,
    kind: MacroKind,
    /// Whether this overload's body only fills in a quotation or returns a
    /// parameter, so it can be instantiated without evaluating anything.
    is_template: bool,
    /// The overload's place among the macro declarations of its name in its
    /// module, in the order they are written.
    overload: usize,
}

impl MacroDefinition {
    fn overload_id(&self) -> compiled_call::OverloadId {
        compiled_call::OverloadId {
            module: self.key.module,
            name: self.key.name.clone(),
            index: self.overload,
        }
    }
}

#[derive(Clone)]
enum MacroArgument {
    /// An optional parameter's argument, or `None` when it matched nothing.
    Optional(Option<Expression>),
    Expression(Expression),
    Visibility(VisibilitySyntax),
    Metadata(MacroCallMetadata),
    Sequence(Vec<Expression>),
}

/// A modifier's explicit argument: the tree templates and compiled code take,
/// when one could be built.
#[derive(Clone)]
struct MatchedModifierArgument {
    tree: Option<ArgTree>,
}

#[derive(Clone)]
struct MacroCallMetadata {
    modifiers: Vec<ModifierInvocation>,
    visibility: VisibilitySyntax,
}

#[derive(Clone)]
struct SelectedMacro {
    definition: MacroDefinition,
    arguments: Vec<MacroArgument>,
    consumed: usize,
    effective_parameters: Vec<(MetaType, bool)>,
}

enum ModifierChainResult {
    Item(Item),
    Items(Vec<Item>),
}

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
    fn is_expression(&self) -> bool {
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

#[derive(Clone, Default)]
struct ModuleScope {
    macros: HashMap<String, Vec<MacroKey>>,
    modifiers: HashMap<String, Vec<MacroKey>>,
    namespaces: HashMap<String, ModuleId>,
    helpers: HashMap<String, HelperDefinition>,
}

#[derive(Clone)]
struct HelperDefinition {
    module: ModuleId,
    binding: Rc<Binding>,
}

#[derive(Clone)]
enum SyntaxValue {
    Raw(Syntax),
    Ident(staple_syntax::NameExpression),
    Call(staple_syntax::CallExpression),
    Unstructured(Expression),
    Type(Type),
    Pattern(Pattern),
    Item(Box<Item>),
    Items(Vec<Item>),
    Modifier(OpaqueModifier),
    Visibility(VisibilitySyntax),
    Comma(Syntax),
    Equals(Syntax),
    FatArrow(Syntax),
    Delimited(DelimitedSyntaxValue),
    /// A type parameter or a declaration's type parameters.
    Parameters {
        syntax: Syntax,
    },
}

#[derive(Clone)]
struct OpaqueModifier {
    invocation: staple_syntax::ModifierInvocation,
}

#[derive(Clone)]
struct DelimitedSyntaxValue {
    kind: DelimiterKind,
    syntax: Syntax,
    contents: DelimitedValueContents,
    generated: Vec<Syntax>,
    expression: Option<Box<Expression>>,
}

#[derive(Clone)]
enum DelimitedValueContents {
    Slotted(Vec<(Option<String>, MatchedValue)>),
    Product(Vec<(Option<String>, MatchedValue)>),
    Sequence(Vec<MatchedValue>),
    Separated {
        elements: Vec<MatchedValue>,
        trailing: bool,
    },
}

impl SyntaxValue {
    fn from_expression(expression: Expression) -> Self {
        match expression {
            Expression::Name(name) => Self::Ident(name),
            Expression::Call(call) => Self::Call(call),
            Expression::VisibilityArgument(visibility) => Self::Visibility(visibility),
            expression => Self::Unstructured(expression),
        }
    }

    fn to_expression(&self) -> Option<Expression> {
        self.clone().into_expression()
    }

    fn into_expression(self) -> Option<Expression> {
        match self {
            Self::Raw(_) | Self::Parameters { .. } => None,
            Self::Ident(name) => Some(Expression::Name(name)),
            Self::Call(call) => Some(Expression::Call(call)),
            Self::Unstructured(expression) => Some(expression),
            Self::Delimited(delimited) => delimited.into_expression(),
            Self::Type(_)
            | Self::Pattern(_)
            | Self::Item(_)
            | Self::Items(_)
            | Self::Modifier(_)
            | Self::Visibility(_)
            | Self::Comma(_)
            | Self::Equals(_)
            | Self::FatArrow(_) => None,
        }
    }

    fn syntax(&self) -> Option<&Syntax> {
        match self {
            Self::Parameters { syntax, .. } => Some(syntax),
            Self::Raw(syntax)
            | Self::Comma(syntax)
            | Self::Equals(syntax)
            | Self::FatArrow(syntax) => Some(syntax),
            Self::Ident(value) => Some(&value.syntax),
            Self::Call(value) => Some(&value.syntax),
            Self::Unstructured(value) => Some(value.syntax()),
            Self::Type(value) => Some(value.syntax()),
            Self::Pattern(value) => Some(value.syntax()),
            Self::Item(value) => Some(item_syntax(value)),
            Self::Visibility(value) => Some(&value.syntax),
            Self::Delimited(value) => Some(&value.syntax),
            Self::Modifier(value) => Some(&value.invocation.syntax),
            Self::Items(_) => None,
        }
    }
}

impl DelimitedSyntaxValue {
    fn into_expression(self) -> Option<Expression> {
        if let Some(expression) = self.expression {
            return Some(*expression);
        }
        let mut generated = self.generated.into_iter();
        match self.kind {
            DelimiterKind::Bracketed | DelimiterKind::Angled => None,
            DelimiterKind::Parenthesized => {
                let values = match self.contents {
                    DelimitedValueContents::Slotted(values) => values,
                    DelimitedValueContents::Sequence(values) => {
                        values.into_iter().map(|value| (None, value)).collect()
                    }
                    DelimitedValueContents::Separated {
                        elements, trailing, ..
                    } => {
                        return separated_parenthesized(
                            self.syntax,
                            elements,
                            trailing,
                            &mut generated,
                        );
                    }
                    DelimitedValueContents::Product(values) => {
                        let elements = values.into_iter().map(|(_, value)| value).collect();
                        return separated_parenthesized(
                            self.syntax,
                            elements,
                            true,
                            &mut generated,
                        );
                    }
                };
                let mut expressions = values
                    .into_iter()
                    .map(|(_, value)| match value {
                        MatchedValue::Syntax(value) => value.into_expression(),
                        _ => None,
                    })
                    .collect::<Option<Vec<_>>>()?;
                if expressions.is_empty() {
                    return Some(Expression::Product(staple_syntax::ProductExpression {
                        slotted: false,
                        syntax: self.syntax,
                        elements: Vec::new(),
                    }));
                }
                let first = expressions.remove(0);
                let expression = expressions.into_iter().fold(first, |callee, argument| {
                    Expression::Call(staple_syntax::CallExpression {
                        spread: false,
                        syntax: generated.next().unwrap_or_else(Syntax::compiler),
                        callee: Box::new(callee),
                        argument: Box::new(argument),
                    })
                });
                Some(Expression::Product(staple_syntax::ProductExpression {
                    slotted: false,
                    syntax: self.syntax,
                    elements: vec![staple_syntax::ProductElement {
                        syntax: generated.next().unwrap_or_else(Syntax::compiler),
                        name: None,
                        designated: false,
                        value: expression,
                        spread: false,
                        named_spread: false,
                    }],
                }))
            }
            DelimiterKind::Braced => {
                let values = match self.contents {
                    DelimitedValueContents::Slotted(values) => values
                        .into_iter()
                        .map(|(_, value)| value)
                        .collect::<Vec<_>>(),
                    DelimitedValueContents::Sequence(values) => values.to_vec(),
                    DelimitedValueContents::Separated { .. }
                    | DelimitedValueContents::Product(_) => {
                        return None;
                    }
                };
                let items = values
                    .into_iter()
                    .map(|value| match value {
                        MatchedValue::Syntax(value) => value.into_expression().map(Item::Expression),
                        _ => None,
                    })
                    .collect::<Option<Vec<_>>>()?;
                Some(Expression::Block(BlockExpression {
                    syntax: self.syntax,
                    items,
                }))
            }
        }
    }
}

fn syntax_category(value: &SyntaxValue) -> &'static str {
    match value {
        SyntaxValue::Raw(_) => "syntax fragment",
        SyntaxValue::Parameters { .. } => "type parameter syntax",
        SyntaxValue::Ident(_) | SyntaxValue::Call(_) | SyntaxValue::Unstructured(_) => "expression",
        SyntaxValue::Type(_) => "type",
        SyntaxValue::Pattern(_) => "pattern",
        SyntaxValue::Item(_) => "item",
        SyntaxValue::Items(_) => "item sequence",
        SyntaxValue::Modifier(_) => "modifier",
        SyntaxValue::Visibility(_) => "visibility",
        SyntaxValue::Comma(syntax) => {
            let _ = syntax.id;
            "comma"
        }
        SyntaxValue::Equals(syntax) => {
            let _ = syntax.id;
            "equals"
        }
        SyntaxValue::FatArrow(syntax) => {
            let _ = syntax.id;
            "fat arrow"
        }
        SyntaxValue::Delimited(value) => match value.kind {
            DelimiterKind::Parenthesized => "parenthesized",
            DelimiterKind::Bracketed => "bracketed",
            DelimiterKind::Angled => "angle-bracketed",
            DelimiterKind::Braced => "braced",
        },
    }
}

#[derive(Clone)]
enum MatchedValue {
    Syntax(SyntaxValue),
    /// A product, an optional, a type body or a separated list. Matching
    /// needs only to know that the fragment has the shape; nothing reads what
    /// it holds.
    Structured,
    Sequence(Vec<MatchedValue>),
}

fn separated_parenthesized(
    syntax: Syntax,
    elements: Vec<MatchedValue>,
    trailing: bool,
    generated: &mut impl Iterator<Item = Syntax>,
) -> Option<Expression> {
    let mut elements = elements
        .into_iter()
        .map(|value| match value {
            MatchedValue::Syntax(value) => Some(staple_syntax::ProductElement {
                syntax: generated.next().unwrap_or_else(Syntax::compiler),
                name: None,
                designated: false,
                value: value.into_expression()?,
                spread: false,
                named_spread: false,
            }),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    if elements.len() == 1 && !trailing {
        return Some(elements.remove(0).value);
    }
    Some(Expression::Product(staple_syntax::ProductExpression {
        slotted: false,
        syntax,
        elements,
    }))
}

/// The module whose quotation wrote `syntax`, if a macro generated it. A
/// node parsed from a filled raw quotation records it only on its tokens.
fn written_in(syntax: &Syntax) -> Option<usize> {
    syntax.definition_module().or_else(|| {
        syntax
            .tokens()
            .iter()
            .find(|token| !token.kind.is_trivia())
            .and_then(|token| token.hygiene)
            .map(|(module, _)| module)
    })
}

/// Collects the source of every file-backed module, keyed by the source name
/// its spans carry, for the `std.source` macros. `file` reports a path relative
/// to the containing package's directory (or the module root when there is no
/// package) when the file lies inside it.
fn source_files(program: &Program) -> HashMap<Arc<str>, SourceFile> {
    let mut files = HashMap::new();
    let library = program
        .standard_library_syntax()
        .and_then(|module| program.package_of(module));
    for module in program.modules() {
        let syntax = &module.syntax.syntax;
        let Span::User {
            source: Some(name), ..
        } = &syntax.span
        else {
            continue;
        };
        files.entry(name.clone()).or_insert_with(|| SourceFile {
            path: program.module_source_path(module.id),
            panic_path: if library.is_some() && program.package_of(module.id) == library {
                format!("std/{}", program.module_source_path(module.id))
            } else {
                program.module_source_path(module.id)
            },
            tokens: syntax.tokens.clone(),
            text: None,
        });
    }
    files
}

/// Whether `inner` lies within `outer` in the same source.
fn span_contains(outer: &Span, inner: &Span) -> bool {
    match (outer, inner) {
        (
            Span::User {
                source: Some(outer_source),
                range: outer_range,
                ..
            },
            Span::User {
                source: Some(inner_source),
                range: inner_range,
                ..
            },
        ) => {
            outer_source == inner_source
                && outer_range.start <= inner_range.start
                && inner_range.end <= outer_range.end
        }
        _ => false,
    }
}

/// Which kind of declaration member a modifier is written on.
#[derive(Clone, Copy)]
enum MemberKind {
    TraitFunction,
    TraitType,
    Implementation,
    Other,
}

impl MacroAnalysis {
    /// The analysis of a program that is already expanded.
    pub(crate) fn expanded(next_syntax_id: usize) -> Self {
        Self {
            definitions: HashMap::new(),
            invocations: HashMap::new(),
            helpers: Vec::new(),
            checked_binding_types: HashMap::new(),
            compile_time_items: HashSet::new(),
            caller_location_spans: HashMap::new(),
            closures: HashMap::new(),
            templates: HashSet::new(),
            macro_ready_order: Vec::new(),
            cycles: Vec::new(),
            closure_misses: Vec::new(),
            check: None,
            next_syntax_id,
        }
    }
}

/// A modifier that was still pending on a modifier application's input.
///
/// Compiled code returns its result as tokens, which are parsed again with new
/// syntax IDs, so a pending modifier it passed through is also recognized by
/// where it was written: its source and the line and column it starts at. A
/// modifier the macro quoted or built was written in the macro, or nowhere.
#[derive(Clone, Debug)]
pub(crate) struct PendingModifier {
    id: SyntaxId,
    written_at: Option<(Arc<str>, staple_syntax::SourceLocation)>,
}

impl PendingModifier {
    fn new(syntax: &Syntax) -> Self {
        Self {
            id: syntax.id,
            written_at: written_at(&syntax.span),
        }
    }

    fn is(&self, syntax: &Syntax) -> bool {
        self.id == syntax.id
            || self
                .written_at
                .as_ref()
                .is_some_and(|written| written_at(&syntax.span).as_ref() == Some(written))
    }
}

fn written_at(span: &Span) -> Option<(Arc<str>, staple_syntax::SourceLocation)> {
    match span {
        Span::User {
            source: Some(source),
            location: Some(location),
            ..
        } => Some((Arc::clone(source), *location)),
        _ => None,
    }
}

pub(crate) struct MacroAnalysis {
    pub definitions: HashMap<SyntaxId, ResolvedMacro>,
    pub invocations: HashMap<SyntaxId, ResolvedMacro>,
    pub helpers: Vec<(ModuleId, Binding)>,
    /// The types of bindings in compile-time code that a check program
    /// checked, by where the binding is written: its source file and byte
    /// range.
    pub checked_binding_types: HashMap<(String, usize, usize), String>,
    /// Functions that exist only during macro expansion (the `std.syntax`
    /// intrinsics), so importing one is not an error.
    pub compile_time_items: HashSet<(ModuleId, String)>,
    /// Macro-generated references mapped to the span of the outermost macro
    /// invocation that produced them.
    pub caller_location_spans: HashMap<SyntaxId, Span>,
    /// What each macro needs to run, keyed by the syntax id of its declaration,
    /// for the macros that were invoked.
    pub closures: HashMap<SyntaxId, MacroClosure>,
    /// The macro overloads whose body only fills in a quotation or returns a
    /// parameter, by the syntax id of their declaration.
    pub templates: HashSet<SyntaxId>,
    /// The order macros became ready in.
    pub macro_ready_order: Vec<String>,
    /// Chains of items and macros that depend on themselves.
    pub cycles: Vec<Vec<String>>,
    /// Items that compile-time code reached although the running macro's
    /// closure did not include them, as `(macro, item)` labels.
    pub closure_misses: Vec<(String, String)>,
    /// What the compile-time code check needs, when it was asked for.
    pub check: Option<check_program::CheckSnapshot>,
    pub next_syntax_id: usize,
}

/// The standard-library modules operator syntax resolves against, independent
/// of the imports and names in the calling module.
#[derive(Clone, Copy, Default)]
pub(crate) struct StdModules {
    /// `std.ops`, defining the operator traits.
    pub ops: Option<ModuleId>,
    /// `std.try`, defining `Try`.
    pub try_: Option<ModuleId>,
    /// `std.result`, defining `Ok`.
    pub result: Option<ModuleId>,
    /// `std.cmp`, defining `Eq` and `PartialOrd`.
    pub cmp: Option<ModuleId>,
    /// `std.convert`, defining `Convert`.
    pub convert: Option<ModuleId>,
    /// `std.range`, defining `range` and `range_inclusive`.
    pub range: Option<ModuleId>,
    /// `std.boolean`, defining `Bool`.
    pub boolean: Option<ModuleId>,
    /// `std.fmt`, defining the `Display` and `Debug` that string interpolation
    /// uses.
    pub fmt: Option<ModuleId>,
    /// `std.index`, defining `Index` and `MutateIndex`.
    pub index: Option<ModuleId>,
    /// `std.syntax`, defining `__quote`, `Parse`, `Splice`, and `Sequence`.
    pub syntax: Option<ModuleId>,
    /// `std.drop`, defining `Drop`.
    pub drop: Option<ModuleId>,
    /// `std.coroutine`, defining the types `coro` and `await` work with.
    pub coroutine: Option<ModuleId>,
}

/// The `@compiled_only` items every closure library carries.
pub(crate) struct CompiledOnlyItems {
    /// The closure items they need.
    closure: std::collections::BTreeSet<closure::ItemId>,
    /// The items, expanded, with their modules.
    items: Vec<(ModuleId, Item)>,
}

fn freshened_syntax(syntax: &Syntax, next_syntax_id: &mut usize) -> Syntax {
    let mut syntax = syntax.clone();
    syntax.id = SyntaxId(*next_syntax_id);
    *next_syntax_id += 1;
    syntax
}

fn lower_binary_expression(
    binary: staple_syntax::BinaryExpression,
    next_syntax_id: &mut usize,
    ops_module: StdModules,
) -> Expression {
    let staple_syntax::BinaryExpression {
        syntax,
        operator_syntax,
        operator,
        left,
        right,
    } = binary;
    if matches!(operator, BinaryOperator::And | BinaryOperator::Or) {
        let bool_type = Type::Named(staple_syntax::NamedType {
            syntax: {
                let mut syntax = freshened_syntax(&operator_syntax, next_syntax_id);
                syntax.definition_module = ops_module.boolean.map(|module| module.0);
                syntax
            },
            namespace: None,
            name: "Bool".to_owned(),
        });
        return Expression::Logical(staple_syntax::LogicalExpression {
            syntax,
            operator: if operator == BinaryOperator::And {
                LogicalOperator::And
            } else {
                LogicalOperator::Or
            },
            left,
            right,
            bool_type,
        });
    }
    if matches!(
        operator,
        BinaryOperator::Range | BinaryOperator::RangeInclusive
    ) {
        let name = Expression::Name(staple_syntax::NameExpression {
            syntax: {
                let mut syntax = freshened_syntax(&operator_syntax, next_syntax_id);
                syntax.definition_module = ops_module.range.map(|module| module.0);
                syntax
            },
            name: if operator == BinaryOperator::Range {
                "range"
            } else {
                "range_inclusive"
            }
            .to_owned(),
        });
        let inner = Expression::Call(staple_syntax::CallExpression {
            spread: false,
            syntax: freshened_syntax(&syntax, next_syntax_id),
            callee: Box::new(name),
            argument: left,
        });
        return Expression::Call(staple_syntax::CallExpression {
            spread: false,
            syntax,
            callee: Box::new(inner),
            argument: right,
        });
    }
    let (trait_name, method_name) = match operator {
        BinaryOperator::Add => ("Add", "add"),
        BinaryOperator::Subtract => ("Subtract", "subtract"),
        BinaryOperator::Multiply => ("Multiply", "multiply"),
        BinaryOperator::Divide => ("Divide", "divide"),
        BinaryOperator::Remainder => ("Remainder", "remainder"),
        BinaryOperator::Equal => ("Eq", "eq"),
        BinaryOperator::NotEqual => ("Eq", "ne"),
        BinaryOperator::Less => ("PartialOrd", "lt"),
        BinaryOperator::LessEqual => ("PartialOrd", "le"),
        BinaryOperator::Greater => ("PartialOrd", "gt"),
        BinaryOperator::GreaterEqual => ("PartialOrd", "ge"),
        BinaryOperator::Range
        | BinaryOperator::RangeInclusive
        | BinaryOperator::And
        | BinaryOperator::Or => unreachable!(),
    };
    let name = Expression::Name(staple_syntax::NameExpression {
        syntax: {
            let mut syntax = freshened_syntax(&operator_syntax, next_syntax_id);
            // Operator syntax resolves at the standard trait definition,
            // independently of imports and names in the calling module.
            let module = if matches!(trait_name, "Eq" | "PartialOrd") {
                ops_module.cmp
            } else {
                ops_module.ops
            };
            syntax.definition_module = module.map(|module| module.0);
            syntax
        },
        name: trait_name.to_owned(),
    });
    let access = Expression::Access(staple_syntax::AccessExpression {
        syntax: freshened_syntax(&operator_syntax, next_syntax_id),
        value: Box::new(name),
        accessor: Accessor::Name(method_name.to_owned()),
    });
    let element = |value, next_syntax_id: &mut usize| staple_syntax::ProductElement {
        syntax: freshened_syntax(&syntax, next_syntax_id),
        name: None,
        designated: false,
        value,
        spread: false,
        named_spread: false,
    };
    let argument = Expression::Product(staple_syntax::ProductExpression {
        // Every binary operator trait declares a slotted parameter, so the
        // operands fill separate slots.
        slotted: true,
        syntax: freshened_syntax(&syntax, next_syntax_id),
        elements: vec![
            element(*left, next_syntax_id),
            element(*right, next_syntax_id),
        ],
    });
    Expression::Call(staple_syntax::CallExpression {
        spread: false,
        syntax,
        callee: Box::new(access),
        argument: Box::new(argument),
    })
}

fn lower_unary_expression(
    unary: staple_syntax::UnaryExpression,
    next_syntax_id: &mut usize,
    ops_module: StdModules,
) -> Expression {
    let staple_syntax::UnaryExpression {
        syntax,
        operator_syntax,
        operator,
        operand,
    } = unary;
    let (trait_name, method_name) = operator.trait_method();
    let name = Expression::Name(staple_syntax::NameExpression {
        syntax: {
            let mut syntax = freshened_syntax(&operator_syntax, next_syntax_id);
            syntax.definition_module = ops_module.ops.map(|module| module.0);
            syntax
        },
        name: trait_name.to_owned(),
    });
    let access = Expression::Access(staple_syntax::AccessExpression {
        syntax: freshened_syntax(&operator_syntax, next_syntax_id),
        value: Box::new(name),
        accessor: Accessor::Name(method_name.to_owned()),
    });
    Expression::Call(staple_syntax::CallExpression {
        spread: false,
        syntax,
        callee: Box::new(access),
        argument: operand,
    })
}

/// Rewrites `operand ?` into
/// `match (Try.branch operand) { Ok output => output, residual => return residual }`,
/// resolving `Try` and `Ok` at their standard-library definitions. The arm
/// binders use names no source can spell, so nothing in scope can capture them.
fn lower_try_expression(
    try_: staple_syntax::TryExpression,
    next_syntax_id: &mut usize,
    std_modules: StdModules,
) -> Expression {
    let staple_syntax::TryExpression {
        syntax,
        operator_syntax,
        operand,
    } = try_;
    let defined_in = |module: Option<ModuleId>, next_syntax_id: &mut usize| {
        let mut syntax = freshened_syntax(&operator_syntax, next_syntax_id);
        syntax.definition_module = module.map(|module| module.0);
        syntax
    };
    let name = |text: &str, next_syntax_id: &mut usize| {
        Expression::Name(staple_syntax::NameExpression {
            syntax: freshened_syntax(&operator_syntax, next_syntax_id),
            name: text.to_owned(),
        })
    };
    let binding = |text: &str, next_syntax_id: &mut usize| {
        Pattern::Binding(staple_syntax::BindingPattern {
            syntax: freshened_syntax(&operator_syntax, next_syntax_id),
            mutable: false,
            moved: false,
            name: text.to_owned(),
            resolution_name: None,
            ty: Type::Inferred(staple_syntax::InferredType {
                syntax: freshened_syntax(&operator_syntax, next_syntax_id),
            }),
        })
    };
    let branch = Expression::Access(staple_syntax::AccessExpression {
        syntax: freshened_syntax(&operator_syntax, next_syntax_id),
        value: Box::new(Expression::Name(staple_syntax::NameExpression {
            syntax: defined_in(std_modules.try_, next_syntax_id),
            name: "Try".to_owned(),
        })),
        accessor: Accessor::Name("branch".to_owned()),
    });
    let subject = Expression::Call(staple_syntax::CallExpression {
        spread: false,
        syntax: freshened_syntax(&syntax, next_syntax_id),
        callee: Box::new(branch),
        argument: operand,
    });
    // Use the same residual-aware path as `let ?Ok output = value`.
    // A catch-all match binding retains the entire source sum and would
    // incorrectly require the success type to match the enclosing result.
    let pattern = Pattern::Nominal(staple_syntax::NominalPattern {
        syntax: defined_in(std_modules.result, next_syntax_id),
        namespace: None,
        name: "Ok".to_owned(),
        moved: false,
        argument: Box::new(binding("$output", next_syntax_id)),
        annotation: None,
    });
    Expression::Block(staple_syntax::BlockExpression {
        syntax: syntax.clone(),
        items: vec![
            Item::PatternBinding(staple_syntax::PatternBinding {
                syntax: freshened_syntax(&syntax, next_syntax_id),
                kind: staple_syntax::PatternBindingKind::Propagating,
                pattern,
                value: subject,
            }),
            Item::Expression(name("$output", next_syntax_id)),
        ],
    })
}

/// Rewrites `value as Type` into `Convert.convert.<_, Type> value`, resolving
/// `Convert` at its standard-library definition.
fn lower_conversion_expression(
    conversion: staple_syntax::ConversionExpression,
    next_syntax_id: &mut usize,
    std_modules: StdModules,
) -> Expression {
    let staple_syntax::ConversionExpression {
        syntax,
        operator_syntax,
        value,
        ty,
    } = conversion;
    let name = Expression::Name(staple_syntax::NameExpression {
        syntax: {
            let mut syntax = freshened_syntax(&operator_syntax, next_syntax_id);
            syntax.definition_module = std_modules.convert.map(|module| module.0);
            syntax
        },
        name: "Convert".to_owned(),
    });
    let access = Expression::Access(staple_syntax::AccessExpression {
        syntax: freshened_syntax(&operator_syntax, next_syntax_id),
        value: Box::new(name),
        accessor: Accessor::Name("convert".to_owned()),
    });
    let source = Type::Inferred(staple_syntax::InferredType {
        syntax: freshened_syntax(&operator_syntax, next_syntax_id),
    });
    let callee = Expression::TypeApplication(Box::new(staple_syntax::TypeApplicationExpression {
        syntax: freshened_syntax(&operator_syntax, next_syntax_id),
        value: Box::new(access),
        arguments: vec![source, ty],
    }));
    Expression::Call(staple_syntax::CallExpression {
        spread: false,
        syntax,
        callee: Box::new(callee),
        argument: value,
    })
}

/// Rewrites `receiver |> stage` into nested calls of the stage's method with
/// the receiver as the first argument: `value |> method a b` becomes
/// `((().method value) a) b`, whose method head carries `Syntax::pipe_stage` so
/// checking selects a companion or trait method for the receiver's type. The
/// selector's empty value carries no receiver copy, so the receiver occurs
/// once and keeps its syntax identity and single evaluation.
fn lower_pipe_expression(
    pipe: staple_syntax::PipeExpression,
    next_syntax_id: &mut usize,
) -> Expression {
    fn ungroup(expression: Expression) -> Expression {
        match expression {
            Expression::Product(mut product) if product.is_grouping() => {
                ungroup(product.elements.remove(0).value)
            }
            expression => expression,
        }
    }
    fn split(stage: Expression, arguments: &mut Vec<(Expression, bool)>) -> Expression {
        match ungroup(stage) {
            Expression::Call(call) => {
                let head = split(*call.callee, arguments);
                arguments.push((*call.argument, call.spread));
                head
            }
            head => head,
        }
    }
    fn select(head: Expression, empty: Expression) -> Expression {
        match head {
            Expression::Name(name) => {
                let mut syntax = name.syntax;
                syntax.pipe_stage = true;
                Expression::Access(staple_syntax::AccessExpression {
                    syntax,
                    value: Box::new(empty),
                    accessor: Accessor::Method(name.name),
                })
            }
            Expression::Access(mut access) => {
                access.syntax.pipe_stage = true;
                Expression::Access(access)
            }
            Expression::TypeApplication(mut application) => {
                application.value = Box::new(select(*application.value, empty));
                application.syntax.pipe_stage = true;
                Expression::TypeApplication(application)
            }
            // The parser only accepts method stages.
            head => head,
        }
    }
    let staple_syntax::PipeExpression {
        syntax,
        receiver,
        stage,
        ..
    } = pipe;
    let mut arguments = Vec::new();
    let head = split(*stage, &mut arguments);
    let empty = Expression::Product(staple_syntax::ProductExpression {
        slotted: false,
        syntax: Syntax::synthetic(SyntaxId(*next_syntax_id), head.syntax().span.clone()),
        elements: Vec::new(),
    });
    *next_syntax_id += 1;
    let head = select(head, empty);
    let mut result = Expression::Call(staple_syntax::CallExpression {
        spread: false,
        syntax: freshened_syntax(&syntax, next_syntax_id).ending_at(head.syntax()),
        callee: Box::new(head),
        argument: receiver,
    });
    for (argument, spread) in arguments {
        result = Expression::Call(staple_syntax::CallExpression {
            spread,
            syntax: freshened_syntax(&syntax, next_syntax_id).ending_at(argument.syntax()),
            callee: Box::new(result),
            argument: Box::new(argument),
        });
    }
    if let Expression::Call(call) = &mut result {
        call.syntax = syntax;
    }
    result
}

/// Moves the annotation of a parenthesized nominal pattern, `(Box value): T`,
/// onto the nominal pattern it annotates.
fn desugar_pattern(pattern: &mut Pattern) {
    match pattern {
        Pattern::Product(product) if product.annotation.is_some() => {
            let moved = product.moved;
            let annotation = product.annotation.take();
            let Some(Pattern::Nominal(mut nominal)) = product.elements.pop() else {
                unreachable!("the parser only annotates a single nominal pattern")
            };
            nominal.moved |= moved;
            nominal.annotation = annotation;
            *pattern = Pattern::Nominal(nominal);
            desugar_pattern(pattern);
        }
        Pattern::Product(product) => {
            for element in &mut product.elements {
                desugar_pattern(element);
            }
        }
        Pattern::Nominal(nominal) => desugar_pattern(&mut nominal.argument),
        Pattern::At(at) => desugar_pattern(&mut at.pattern),
        Pattern::Binding(_)
        | Pattern::Wildcard(_)
        | Pattern::StringLiteral(_)
        | Pattern::CharLiteral(_)
        | Pattern::Splice(_) => {}
    }
}

pub(crate) fn desugar_program(
    program: &mut Program,
    next_syntax_id: &mut usize,
    ops_module: StdModules,
) {
    for module in program.modules_mut() {
        for item in &mut module.syntax.items {
            desugar_item(item, next_syntax_id, ops_module);
        }
    }
}

pub(crate) fn desugar_macro_analysis(
    analysis: &mut MacroAnalysis,
    next_syntax_id: &mut usize,
    ops_module: StdModules,
) {
    for (_, binding) in &mut analysis.helpers {
        if let Some(value) = &mut binding.value {
            desugar_expression(value, next_syntax_id, ops_module);
        }
    }
}

fn desugar_item(item: &mut Item, next_syntax_id: &mut usize, ops_module: StdModules) {
    match item {
        Item::Modified(modified) => {
            for modifier in &mut modified.modifiers {
                if let Some(expression) = modifier
                    .argument
                    .as_mut()
                    .and_then(|argument| argument.expression.as_mut())
                {
                    desugar_expression(expression, next_syntax_id, ops_module);
                }
            }
            desugar_item(&mut modified.item, next_syntax_id, ops_module);
        }
        Item::VisibilityMacroInvocation(invocation) => {
            for modifier in &mut invocation.modifiers {
                if let Some(expression) = modifier
                    .argument
                    .as_mut()
                    .and_then(|argument| argument.expression.as_mut())
                {
                    desugar_expression(expression, next_syntax_id, ops_module);
                }
            }
            desugar_expression(&mut invocation.expression, next_syntax_id, ops_module);
        }
        Item::VisibilitySplice(splice) => {
            desugar_item(&mut splice.item, next_syntax_id, ops_module)
        }
        Item::ExternBlock(block) => {
            for binding in &mut block.bindings {
                if let Some(value) = &mut binding.value {
                    desugar_expression(value, next_syntax_id, ops_module);
                }
            }
        }
        Item::TraitDeclaration(declaration) => {
            // Each associated type is a hidden trailing trait parameter
            // determined by the explicit parameters; its `where` constraints
            // become the trait's. The hidden parameter shares the associated
            // type's syntax (see `TraitDeclaration::explicit_type_parameters`).
            for associated in &mut declaration.associated_types {
                declaration
                    .type_parameters
                    .push(staple_syntax::TypeParameterPattern::Binding(
                        staple_syntax::TypeParameterBinding {
                            syntax: associated.syntax.clone(),
                            name: associated.name.clone(),
                        },
                    ));
                declaration
                    .prerequisites
                    .append(&mut associated.trait_bounds);
                declaration
                    .subtype_bounds
                    .append(&mut associated.subtype_bounds);
                declaration
                    .equality_bounds
                    .append(&mut associated.equality_bounds);
                declaration
                    .sized_relaxations
                    .append(&mut associated.sized_relaxations);
            }
            for member in &mut declaration.members {
                if let Some(default) = &mut member.default {
                    desugar_expression(default, next_syntax_id, ops_module);
                }
            }
        }
        Item::TraitImplementation(implementation) => {
            for member in &mut implementation.members {
                desugar_expression(&mut member.value, next_syntax_id, ops_module);
            }
        }
        Item::MacroDeclaration(declaration) => {
            if let Some(value) = &mut declaration.value {
                desugar_expression(value, next_syntax_id, ops_module);
            }
        }
        Item::Binding(binding) => {
            if let Some(value) = &mut binding.value {
                desugar_expression(value, next_syntax_id, ops_module);
            }
        }
        Item::PatternBinding(binding) => {
            desugar_pattern(&mut binding.pattern);
            desugar_expression(&mut binding.value, next_syntax_id, ops_module)
        }
        Item::Assignment(assignment) => {
            desugar_expression(&mut assignment.target, next_syntax_id, ops_module);
            desugar_expression(&mut assignment.value, next_syntax_id, ops_module);
        }
        Item::Return(return_) => desugar_expression(&mut return_.value, next_syntax_id, ops_module),
        Item::Break(break_) => {
            if let Some(value) = &mut break_.value {
                desugar_expression(value, next_syntax_id, ops_module);
            }
        }
        Item::Expression(expression) => desugar_expression(expression, next_syntax_id, ops_module),
        Item::Submodule(submodule) => {
            for item in &mut submodule.module.items {
                desugar_item(item, next_syntax_id, ops_module);
            }
        }
        Item::ItemSplice(_)
        | Item::Continue(_)
        | Item::TypeDeclaration(_)
        | Item::UseDeclaration(_) => {}
    }
}

fn desugar_expression(
    expression: &mut Expression,
    next_syntax_id: &mut usize,
    ops_module: StdModules,
) {
    match expression {
        Expression::Binary(_) => {
            let Expression::Binary(mut binary) = std::mem::replace(
                expression,
                Expression::Name(staple_syntax::NameExpression {
                    syntax: Syntax::compiler(),
                    name: String::new(),
                }),
            ) else {
                unreachable!()
            };
            desugar_expression(&mut binary.left, next_syntax_id, ops_module);
            desugar_expression(&mut binary.right, next_syntax_id, ops_module);
            *expression = lower_binary_expression(binary, next_syntax_id, ops_module);
        }
        Expression::Unary(_) => {
            let Expression::Unary(mut unary) = std::mem::replace(
                expression,
                Expression::Name(staple_syntax::NameExpression {
                    syntax: Syntax::compiler(),
                    name: String::new(),
                }),
            ) else {
                unreachable!()
            };
            desugar_expression(&mut unary.operand, next_syntax_id, ops_module);
            *expression = lower_unary_expression(unary, next_syntax_id, ops_module);
        }
        Expression::Pipe(_) => {
            let Expression::Pipe(mut pipe) = std::mem::replace(
                expression,
                Expression::Name(staple_syntax::NameExpression {
                    syntax: Syntax::compiler(),
                    name: String::new(),
                }),
            ) else {
                unreachable!()
            };
            desugar_expression(&mut pipe.receiver, next_syntax_id, ops_module);
            desugar_expression(&mut pipe.stage, next_syntax_id, ops_module);
            *expression = lower_pipe_expression(pipe, next_syntax_id);
        }
        Expression::Function(function) => {
            desugar_pattern(&mut function.pattern);
            // A single-slot parameter `(a;) => body` takes the same argument
            // as `a => body`.
            if let Pattern::Product(product) = &mut function.pattern
                && product.slotted
                && product.elements.len() == 1
                && !product.mutable
                && !product.moved
            {
                function.pattern = product.elements.remove(0);
            }
            desugar_expression(&mut function.body, next_syntax_id, ops_module)
        }
        Expression::TypeApplication(application) => {
            desugar_expression(&mut application.value, next_syntax_id, ops_module)
        }
        Expression::TypeAscription(ascription) => {
            desugar_expression(&mut ascription.value, next_syntax_id, ops_module)
        }
        Expression::Match(match_) => {
            desugar_expression(&mut match_.subject, next_syntax_id, ops_module);
            for arm in &mut match_.arms {
                desugar_pattern(&mut arm.pattern);
                desugar_expression(&mut arm.body, next_syntax_id, ops_module);
            }
        }
        Expression::Loop(loop_) => {
            for item in &mut loop_.body.items {
                desugar_item(item, next_syntax_id, ops_module);
            }
        }
        Expression::Coro(coro) => {
            for item in &mut coro.body.items {
                desugar_item(item, next_syntax_id, ops_module);
            }
        }
        Expression::Await(await_) => {
            desugar_expression(&mut await_.operand, next_syntax_id, ops_module)
        }
        Expression::Try(_) => {
            let Expression::Try(mut try_) = std::mem::replace(
                expression,
                Expression::Name(staple_syntax::NameExpression {
                    syntax: Syntax::compiler(),
                    name: String::new(),
                }),
            ) else {
                unreachable!()
            };
            desugar_expression(&mut try_.operand, next_syntax_id, ops_module);
            *expression = lower_try_expression(try_, next_syntax_id, ops_module);
        }
        Expression::Conversion(_) => {
            let Expression::Conversion(mut conversion) = std::mem::replace(
                expression,
                Expression::Name(staple_syntax::NameExpression {
                    syntax: Syntax::compiler(),
                    name: String::new(),
                }),
            ) else {
                unreachable!()
            };
            desugar_expression(&mut conversion.value, next_syntax_id, ops_module);
            *expression = lower_conversion_expression(*conversion, next_syntax_id, ops_module);
        }
        Expression::With(with) => {
            desugar_expression(&mut with.value, next_syntax_id, ops_module);
            for item in &mut with.body.items {
                desugar_item(item, next_syntax_id, ops_module);
            }
        }
        Expression::Block(block) => {
            for item in &mut block.items {
                desugar_item(item, next_syntax_id, ops_module);
            }
        }
        Expression::Product(product) => {
            for element in &mut product.elements {
                desugar_expression(&mut element.value, next_syntax_id, ops_module);
            }
        }
        Expression::RepeatedProduct(repeated) => {
            desugar_expression(&mut repeated.value, next_syntax_id, ops_module);
        }
        Expression::Call(call) => {
            desugar_expression(&mut call.callee, next_syntax_id, ops_module);
            desugar_expression(&mut call.argument, next_syntax_id, ops_module);
        }
        Expression::Access(access) => {
            desugar_expression(&mut access.value, next_syntax_id, ops_module)
        }
        Expression::Index(index) => {
            desugar_expression(&mut index.value, next_syntax_id, ops_module);
            desugar_expression(&mut index.index, next_syntax_id, ops_module);
        }
        Expression::Logical(logical) => {
            desugar_expression(&mut logical.left, next_syntax_id, ops_module);
            desugar_expression(&mut logical.right, next_syntax_id, ops_module);
        }
        Expression::StringTemplate(template) => {
            for part in &mut template.parts {
                if let staple_syntax::StringTemplatePart::Interpolation(interpolation) = part {
                    desugar_expression(&mut interpolation.expression, next_syntax_id, ops_module);
                }
            }
        }
        Expression::Quote(quote) => match &mut quote.template {
            staple_syntax::QuoteTemplate::Expression(expression) => {
                desugar_expression(expression, next_syntax_id, ops_module)
            }
            staple_syntax::QuoteTemplate::Item(item) => {
                desugar_item(item, next_syntax_id, ops_module)
            }
            staple_syntax::QuoteTemplate::Items(items) => {
                for item in items {
                    desugar_item(item, next_syntax_id, ops_module);
                }
            }
            staple_syntax::QuoteTemplate::Raw => {}
        },
        Expression::Resource(_)
        | Expression::SyntaxArgument(_)
        | Expression::VisibilityArgument(_)
        | Expression::Splice(_)
        | Expression::Name(_)
        | Expression::String(_)
        | Expression::CString(_)
        | Expression::Char(_)
        | Expression::Byte(_)
        | Expression::Integer(_)
        | Expression::Float(_) => {}
    }
}

/// Expand every macro invocation in `program`, returning the program with its
/// syntax trees rewritten in place. This is the same expansion pass name
/// resolution runs, exposed on its own for tooling that wants to inspect the
/// result (for example `staple expand`).
///
/// Runs on a dedicated thread with a large stack for the same reason
/// [`crate::NameResolver::resolve_program`] does: expansion is a deep recursive
/// walk over the whole program, standard library included.
pub fn expand_macros(program: Program) -> Result<Program, Vec<Diagnostic>> {
    // The expansion thread makes compiled calls through this thread's backend,
    // as name resolution's thread does.
    let backend = compiled_call::take_backend();
    let (expanded, backend) = std::thread::Builder::new()
        .stack_size(256 * 1024 * 1024)
        .spawn(move || {
            compiled_call::restore_backend(backend);
            let expanded = expand_program(program).map(|(program, _)| program);
            (expanded, compiled_call::take_backend())
        })
        .expect("macro expansion thread should spawn")
        .join()
        .expect("macro expansion should not panic");
    compiled_call::restore_backend(backend);
    expanded
}

pub(crate) fn expand_program(
    program: Program,
) -> Result<(Program, MacroAnalysis), Vec<Diagnostic>> {
    let (program, analysis, diagnostics) = expand_program_recovering(program, false)?;
    if diagnostics.is_empty() {
        Ok((program, analysis))
    } else {
        Err(diagnostics)
    }
}

/// Expands `program` and returns it alongside every expansion diagnostic.
/// With `recovering`, invalid macro definitions do not stop expansion, so the
/// result always carries a program; otherwise they fail fast with `Err`.
pub(crate) fn expand_program_recovering(
    program: Program,
    recovering: bool,
) -> Result<(Program, MacroAnalysis, Vec<Diagnostic>), Vec<Diagnostic>> {
    expand_program_checked(program, recovering, None, true)
}

/// Like [`expand_program_recovering`], with the closure check chosen by the
/// caller. Without `run_check`, the material for the check stays in the
/// analysis. With no backend installed, one is started for this expansion
/// alone.
pub(crate) fn expand_program_checked(
    program: Program,
    recovering: bool,
    check_mode: Option<check_program::CheckMode>,
    run_check: bool,
) -> Result<(Program, MacroAnalysis, Vec<Diagnostic>), Vec<Diagnostic>> {
    if compiled_call::compiling() {
        return expand_program_with_backend(program, recovering, check_mode, run_check);
    }
    let backend = crate::macro_build::MacroBuildConfig::for_embedding()
        .and_then(crate::macro_build::CompiledMacroBackend::new)
        .map_err(|message| vec![Diagnostic::new(Span::Compiler, message)])?;
    compiled_call::with_macro_backend(Box::new(backend), || {
        expand_program_with_backend(program, recovering, check_mode, run_check)
    })
}

fn expand_program_with_backend(
    mut program: Program,
    recovering: bool,
    check_mode: Option<check_program::CheckMode>,
    run_check: bool,
) -> Result<(Program, MacroAnalysis, Vec<Diagnostic>), Vec<Diagnostic>> {
    let stages = stage_items::separate(&mut program);
    let mut expander = MacroExpander::new(&program);
    // Dependency package libraries are ready before anything expands, so no
    // macro of a dependency needs a closure library of its own.
    let dependencies = compiled_call::begin_compiled_libraries(&program);
    if !dependencies.is_empty() {
        expander.diagnostics.extend(dependencies);
        if !recovering {
            return Err(expander.diagnostics);
        }
    }
    expander.compiled_only_items = stages.compiled.clone();
    expander.interpreted_only_items = stages.interpreted.clone();
    expander.validate_definitions();
    for module in program.modules() {
        for item in &module.syntax.items {
            if let Item::Binding(binding) = item
                && binding.kind == BindingKind::Def
                && binding_uses_macro_call_metadata(binding)
            {
                expander.diagnostics.push(Diagnostic::new(
                    binding.syntax.span.clone(),
                    "`MacroCallMetadata` may only be the first parameter of a function-style macro",
                ));
            }
        }
    }
    if !recovering && !expander.diagnostics.is_empty() {
        return Err(expander.diagnostics);
    }

    // The index takes each module's written items; a module with module-level
    // modifiers keeps its own list, which the modifiers rewrite.
    for source_module in program.modules_mut() {
        let written = if source_module.syntax.modifiers.is_empty() {
            std::mem::take(&mut source_module.syntax.items)
        } else {
            source_module.syntax.items.clone()
        };
        expander.closure.load_raw(source_module.id, written);
    }
    let mut walked = Vec::new();
    for (module_index, source_module) in program.modules_mut().iter_mut().enumerate() {
        let module = source_module.id;
        if !source_module.syntax.modifiers.is_empty() {
            let declaration = staple_syntax::Submodule {
                syntax: source_module
                    .syntax
                    .declaration_syntax
                    .clone()
                    .unwrap_or_else(|| source_module.syntax.syntax.clone()),
                docs: source_module.syntax.docs.clone(),
                visibility: source_module.syntax.visibility,
                name: String::new(),
                module: source_module.syntax.clone(),
                companion: false,
                generics_syntax: None,
                type_parameters: Vec::new(),
                trait_bounds: Vec::new(),
                subtype_bounds: Vec::new(),
                equality_bounds: Vec::new(),
                sized_relaxations: Vec::new(),
                companion_target: None,
            };
            let modified = staple_syntax::ModifiedItem {
                syntax: declaration.syntax.clone(),
                modifiers: std::mem::take(&mut source_module.syntax.modifiers),
                item: Box::new(Item::Submodule(declaration)),
            };
            match expander.apply_modifier_chain(module, modified, 0) {
                Some(ModifierChainResult::Item(Item::Submodule(result)))
                    if result.name.is_empty() =>
                {
                    let whole_file_syntax = source_module.syntax.syntax.clone();
                    source_module.syntax = result.module;
                    source_module.syntax.syntax = whole_file_syntax;
                    source_module.syntax.docs = result.docs;
                    source_module.syntax.visibility = result.visibility;
                    source_module.syntax.modifiers.clear();
                    source_module.visibility = result.visibility;
                }
                Some(_) => expander.diagnostics.push(Diagnostic::new(
                    source_module.syntax.syntax.span.clone(),
                    "a current-module modifier must return exactly one current module",
                )),
                None => {}
            }
        }
        let mut parts = Vec::new();
        if source_module.syntax.items.is_empty() {
            for position in 0..expander.closure.raw_len(module) {
                if let Some(item) = expander.closure.take_raw(module, position) {
                    parts.push(expander.expand_in_walk(module, item));
                }
            }
        } else {
            for item in std::mem::take(&mut source_module.syntax.items) {
                parts.push(expander.expand_in_walk(module, item));
            }
        }
        walked.push((module_index, parts));
    }
    // Compiled code checks what no library checked as ordinary code. A check
    // program of every or of the invoked macros does that check itself.
    if !matches!(
        check_mode,
        Some(check_program::CheckMode::All | check_program::CheckMode::Invoked)
    ) {
        expander.check_unchecked_code();
    }
    let own_package = program.package_of(program.entry());
    let mut check = check_mode
        .map(|mode| expander.check_snapshot(mode, own_package, program.modules().len()));
    if check.is_some() {
        // A check program keeps helper and macro bodies as code. Normal
        // expansion leaves them as written, because a macro's library expands
        // its closure itself, so their macro calls are expanded here, now that
        // every macro is ready. Dependencies are included whole; of the
        // program's own package, a check of the invoked macros holds only
        // their closures.
        for (module_index, parts) in &mut walked {
            let module = program.modules()[*module_index].id;
            if check_mode == Some(check_program::CheckMode::Invoked)
                && program.package_of(module) == own_package
            {
                continue;
            }
            for part in parts {
                let items = Rc::make_mut(part);
                for item in items {
                    expander.expand_compile_time_helper(module, item);
                    expander.expand_macro_declaration_for_check(module, item);
                }
            }
        }
    }
    let mut compiled_items = vec![Vec::new(); program.modules().len()];
    if check.is_some() {
        for (module, mut item) in stages.compiled {
            expander.expand_item(module, &mut item, 1);
            expander.expand_compile_time_helper(module, &mut item);
            compiled_items[module.0].push(item);
        }
    }
    expander.closure.release();
    expander.item_expansions.clear();
    for (module_index, parts) in walked {
        let source_module = &mut program.modules_mut()[module_index];
        let module = source_module.id;
        let mut items = Vec::new();
        for part in parts {
            items.extend(Rc::try_unwrap(part).unwrap_or_else(|part| (*part).clone()));
        }
        if let Some(check) = &mut check {
            let mut snapshot = Vec::new();
            for item in &items {
                if expander.expanded_check_items.contains(&item.syntax().id) {
                    snapshot.push(item.clone());
                    continue;
                }
                match check.compile_time.get(&item.syntax().id) {
                    Some(expanded) => snapshot.extend(expanded.iter().cloned()),
                    None => snapshot.push(item.clone()),
                }
            }
            snapshot.retain(|item| !stages.interpreted.contains(&item.syntax().id));
            expander.expand_compile_time_items(module, &mut snapshot);
            // Compiled `Parse` implementations go before the shared items.
            // Appending them puts the generic `Option`, `Sequence`,
            // `Separated` and product impls before the concrete leaf impls;
            // obligations with inferred arguments then revisit the standard
            // library's functions and the check becomes several times slower.
            let mut compiled = std::mem::take(&mut compiled_items[module_index]);
            let (mut parse_impls, rest): (Vec<_>, Vec<_>) = compiled.drain(..).partition(|item| {
                matches!(item, Item::TraitImplementation(implementation)
                    if implementation.trait_name.name == "Parse")
            });
            parse_impls.append(&mut snapshot);
            parse_impls.extend(rest);
            check.modules[module_index] = parse_impls;
        }
        items.retain(|item| {
            !matches!(item,
                Item::Binding(binding) if binding_is_compile_time_helper(binding)
            ) && !expander.is_compile_time_parse_item(module, item)
        });
        if Some(module) == expander.syntax_module {
            // The default `parse_all` calls intrinsics that no longer exist
            // after expansion, so the trait keeps only its signatures.
            for item in &mut items {
                if let Item::TraitDeclaration(declaration) = item
                    && declaration.name == "Parse"
                {
                    for member in &mut declaration.members {
                        member.default = None;
                    }
                }
            }
        }
        let declared = items
            .iter()
            .filter_map(|item| match item {
                Item::TypeDeclaration(declaration) => Some(declaration.name.as_str()),
                _ => None,
            })
            .collect::<std::collections::HashSet<_>>();
        for item in &items {
            if let Item::Binding(binding) = item
                && binding.kind != BindingKind::Def
                && binding
                    .annotation
                    .as_ref()
                    .is_some_and(|ty| type_contains_unshadowed_syntax(ty, &declared))
            {
                expander.diagnostics.push(Diagnostic::new(
                    binding.syntax.span.clone(),
                    "`Syntax` values are compile-time-only",
                ));
            }
        }
        source_module.syntax.items = items;
    }
    program.rebuild_generated_inline_modules(&mut expander.next_syntax_id);
    program.reattach_expanded_inline_modules();
    for source_module in program.modules() {
        for item in &source_module.syntax.items {
            if let Item::UseDeclaration(declaration) = item
                && program.imported_module(declaration.syntax.id).is_none()
            {
                expander.diagnostics.push(Diagnostic::new(
                    declaration.syntax.span.clone(),
                    format!("could not resolve module `{}`", declaration.path.join(".")),
                ));
            }
        }
    }
    if std::env::var_os("STAPLE_MACRO_CYCLES").is_some() {
        for chain in &expander.cycles {
            eprintln!("macro cycle: {}", chain.join(" -> "));
        }
        for (name, item) in &expander.closure_misses {
            eprintln!("macro closure miss: macro `{name}` reached {item}");
        }
    }
    let mut analysis = expander.analysis();
    analysis.check = check;
    if run_check && expander.diagnostics.is_empty() && analysis.check.is_some() {
        let checked = check_program::check_closures(&program, &mut analysis);
        expander.diagnostics.extend(checked);
    }
    let mut unknown_modifiers = Vec::new();
    expander.diagnostics.retain(|diagnostic| {
        if !diagnostic.message.starts_with("unknown modifier macro `") {
            return true;
        }
        let key = (diagnostic.span.clone(), diagnostic.message.clone());
        if unknown_modifiers.contains(&key) {
            false
        } else {
            unknown_modifiers.push(key);
            true
        }
    });
    Ok((program, analysis, expander.diagnostics))
}

struct MacroExpander {
    definitions: HashMap<MacroKey, MacroDefinition>,
    scopes: Vec<ModuleScope>,
    imported_modules: HashMap<SyntaxId, ModuleId>,
    use_kinds: HashMap<SyntaxId, UseKind>,
    child_modules: HashMap<SyntaxId, ModuleId>,
    parent_modules: Vec<Option<ModuleId>>,
    /// Whether each module is a `companion` submodule. A companion is an
    /// extension of its declaring module's namespace (`Staple.md`'s "Type
    /// companions" section: "Its body therefore sees the parent's
    /// declarations without spelling `use super.*`"), so macro/name lookup
    /// for a companion falls back to its parent's scope — see the walk in
    /// `resolve_macro`.
    companion_modules: Vec<bool>,
    diagnostics: Vec<Diagnostic>,
    next_syntax_id: usize,
    next_annotation_id: usize,
    /// While set, freshening takes each node's hygiene from its first
    /// token instead of the module and mark it is given; see
    /// [`staple_syntax::SyntaxToken::hygiene`].
    token_hygiene: bool,
    /// While set, freshening gives a node that came from no source file this
    /// span: a constant's value, written back as text, is reported at the
    /// `const`.
    anchor_span: Option<Span>,
    next_mark: u64,
    expansion_stack: Vec<MacroKey>,
    /// One entry per active modifier application: its key and the modifiers
    /// that were still pending on its input item.
    modifier_frames: Vec<(MacroKey, Vec<PendingModifier>)>,
    emitted_items: Option<Vec<Item>>,
    invocations: HashMap<SyntaxId, ResolvedMacro>,
    module_packages: Vec<Option<staple_project::PackageId>>,
    active_features: staple_project::ActiveFeatures,
    declared_features: HashMap<staple_project::PackageId, HashSet<String>>,
    /// Call-site spans of the macro/modifier invocations currently being
    /// expanded, innermost last. A diagnostic raised while running a macro
    /// (such as a compile-time `panic`) should point at where
    /// the macro was *called*, not at the line inside its definition that
    /// happened to trigger the error.
    invocation_spans: Vec<Span>,
    /// The function-style macro calls being expanded, with the span each
    /// reports at.
    active_calls: Vec<(MacroKey, Span)>,
    /// Call-site span of the most recent macro or modifier invocation written
    /// directly in source (expansion depth 0). Expansion of its result runs at
    /// a greater depth, so this names the outermost invocation that led to any
    /// nested `std.source` macro call.
    root_invocation_span: Option<Span>,
    /// See `MacroAnalysis::caller_location_spans`.
    caller_location_spans: HashMap<SyntaxId, Span>,
    /// File-backed module sources, keyed by the source name their spans carry.
    source_files: HashMap<Arc<str>, SourceFile>,
    /// Set when a compile-time `panic` call has just produced a
    /// diagnostic that already names the panicking macro; consumed by the
    /// nearest enclosing macro-invocation call site so it doesn't also
    /// append a redundant "while expanding macro" trailer.
    suppress_expansion_trailer: bool,
    /// The `std.syntax` module, which defines `Parse` and its intrinsics.
    syntax_module: Option<ModuleId>,
    /// The `companion F32` and `companion F64` modules. Their tier-1 float
    /// intrinsics are compile-time items, and a reified non-finite float
    /// constant is rebuilt as a call to their `from_bits` intrinsic.
    float_companion_modules: [Option<ModuleId>; 2],
    /// The namespaces of `F32` and `F64`, which their names reach.
    float_namespaces: [Option<ModuleId>; 2],
    /// The companions of all ten integer types, whose width-aware intrinsics
    /// fold at compile time.
    integer_companion_modules: [Option<ModuleId>; 10],
    /// The namespaces of the ten integer types, in `IntegerType::ALL` order.
    integer_namespaces: [Option<ModuleId>; 10],
    /// Every top-level item by syntax id, with the names it defines, the
    /// names it refers to and the compile-time closure of each macro.
    closure: ClosureIndex,
    /// The closure of each macro whose invocation has needed one.
    macro_closures: HashMap<closure::ItemId, MacroClosure>,
    /// Each closure unit's source hash, with the expansion it was taken
    /// from, for `closure_inputs`.
    unit_hashes: HashMap<closure::ItemId, (Option<Rc<Vec<Item>>>, u64)>,
    /// The declarations of the template overloads.
    template_items: HashSet<closure::ItemId>,
    /// The macro each declaration item defines.
    macro_by_item: HashMap<closure::ItemId, MacroKey>,
    /// The scope entries each helper binding appears in, by syntax id.
    helper_slots: HashMap<SyntaxId, Vec<(usize, String)>>,
    /// What top-level items expanded to ahead of the module walk.
    item_expansions: HashMap<closure::ItemId, Rc<Vec<Item>>>,
    /// The macros being made ready and the items being expanded, outermost first.
    stage_stack: Vec<staged::StageNode>,
    macros_ready: HashSet<MacroKey>,
    /// Macros whose readiness failed with a cycle, already reported.
    macros_failed: HashSet<MacroKey>,
    /// Pre-walk snapshot of `Program` used to build closure-only check
    /// programs and library manifests when a [`MacroBackend`] is active.
    program_shell: Option<Arc<Program>>,
    /// Macro declarations whose closure libraries have already been prepared
    /// by the active [`MacroBackend`].
    prepared_macros: HashSet<SyntaxId>,
    /// Closure units some closure or constant library's check program held,
    /// whether or not the library built. The code check after expansion
    /// skips them.
    checked_units: HashSet<closure::ItemId>,
    /// `@compiled_only` items separated before the walk, spliced into closure
    /// check programs when a [`MacroBackend`] is active.
    compiled_only_items: Vec<(ModuleId, Item)>,
    /// Set while a check snapshot makes macros ready; their libraries are
    /// not built, since the check program checks them.
    readying_for_check: bool,
    /// `@interpreted_only` item IDs separated before the walk, excluded from
    /// closure check programs when a [`MacroBackend`] is active.
    interpreted_only_items: HashSet<SyntaxId>,
    /// `@compiled_only` items as expanded, with the closure items they
    /// need, worked out for the first closure library and reused by the rest.
    compiled_only_expanded: Option<Rc<CompiledOnlyItems>>,
    /// What computed `const` bindings folded to, by binding.
    constant_values: HashMap<SyntaxId, Expression>,
    /// Computed `const` bindings that failed, whose failure is already
    /// reported.
    constant_failures: HashSet<SyntaxId>,
    /// The modules collecting their computed `const` bindings for one
    /// library, innermost last, each with the bindings collected so far.
    constant_batches: Vec<(ModuleId, Vec<constants::PendingConstant>)>,
    /// Top-level `const` bindings whose initializers are ready and wait for
    /// their module's library. Reaching one while it is still expanding is no
    /// cycle: a later library reads its value.
    constants_collected: HashSet<SyntaxId>,
    /// The `const` bindings whose initializers are being made ready, innermost
    /// last, so a cycle found on the way is reported as one of a `const`.
    constants_readying: Vec<String>,
    /// The members of each cycle reported so far, sorted, so a cycle that
    /// another of its members finds again is not reported twice.
    reported_cycles: Vec<Vec<String>>,
    /// Helpers and macro declarations the check-program pass expanded, whose
    /// module items replace the raw forms in `CheckSnapshot::compile_time`.
    expanded_check_items: HashSet<SyntaxId>,
    /// Chains of macros and items that each needed the next, back to the first.
    cycles: Vec<Vec<String>>,
    /// The order macros became ready in.
    macro_ready_order: Vec<String>,
    /// The declarations of the user macros whose bodies are running,
    /// innermost last.
    running_macros: Vec<closure::ItemId>,
    /// The local bindings in scope where expansion is, one frame per scope,
    /// innermost last. A block-level `const` that has folded is recorded with
    /// its binding, so a later `const` can read its value.
    local_scopes: Vec<Vec<(String, Option<SyntaxId>)>>,
    /// See `MacroAnalysis::closure_misses`.
    closure_misses: Vec<(String, String)>,
    module_names: Vec<String>,
    /// Non-zero while expanding compile-time code (a macro body or helper),
    /// where syntax constructors and quotations are expected.
    compile_time_depth: usize,
    /// Non-zero while expanding items only because a name might be defined
    /// there, when a cycle is recorded but not reported.
    soft_stage: usize,
    /// The macros and modifiers that have been called, which the closure check
    /// selects by.
    invoked_macros: HashSet<MacroKey>,
    trait_registry: traits::Registry,
}

fn provisional_use_kind(program: &Program, declaration: &UseDeclaration) -> UseKind {
    if declaration.kind != UseKind::Dotted {
        return declaration.kind.clone();
    }
    let Some(candidates) = program.dotted_import(declaration.syntax.id) else {
        return UseKind::Dotted;
    };
    if candidates.namespace.is_some() {
        UseKind::Namespace
    } else if candidates.item_module.is_some() {
        UseKind::Selected(vec![SelectedImport::new(
            declaration
                .path
                .last()
                .expect("dotted import has a final component")
                .clone(),
        )])
    } else {
        UseKind::Dotted
    }
}

impl MacroExpander {
    fn new(program: &Program) -> Self {
        let mut definitions = HashMap::new();
        let mut scopes = vec![ModuleScope::default(); program.modules().len()];
        let core = program.standard_library_core();
        let standard_library_directory = core.and_then(|id| {
            program
                .module(id)
                .path
                .parent()
                .map(std::path::Path::to_path_buf)
        });
        let prelude = program.standard_library_prelude();
        let syntax = program.standard_library_syntax();
        let number_types = program
            .modules()
            .iter()
            .find(|module| {
                module
                    .path
                    .ends_with(std::path::Path::new("std/number/types.sta"))
            })
            .map(|module| module.id);
        // The companion block written beside each float type declares its
        // intrinsics.
        let float_companion = |name: &str| {
            let module = number_types?;
            let namespace = program.child_named(module, name)?;
            program
                .companion_blocks(namespace)
                .into_iter()
                .find(|block| program.module(*block).parent == Some(module) && *block != namespace)
        };
        let float_companion_modules = [float_companion("F32"), float_companion("F64")];
        let integer_companion_modules = crate::IntegerType::ALL.map(|integer| {
            let Some(module) = number_types else {
                return None;
            };
            let namespace = program.child_named(module, integer.name())?;
            program
                .companion_blocks(namespace)
                .into_iter()
                .find(|block| program.module(*block).parent == Some(module) && *block != namespace)
        });
        let float_namespaces = [
            number_types.and_then(|module| program.child_named(module, "F32")),
            number_types.and_then(|module| program.child_named(module, "F64")),
        ];
        let integer_namespaces = crate::IntegerType::ALL.map(|integer| {
            number_types.and_then(|module| program.child_named(module, integer.name()))
        });
        let cinterop = program.standard_library_cinterop();

        let mut next_syntax_id = program
            .modules()
            .iter()
            .map(|module| module.syntax.syntax.id.0 + 1)
            .chain([program.next_syntax_id()])
            .max()
            .unwrap_or(0);
        for source_module in program.modules() {
            let mut overloads = HashMap::<&str, usize>::new();
            for item in &source_module.syntax.items {
                let item = traits::plain_item(item);
                match item {
                    Item::MacroDeclaration(declaration) => {
                        let overload = overloads.entry(declaration.name.as_str()).or_insert(0);
                        let overload = std::mem::replace(overload, *overload + 1);
                        let declaration =
                            &with_curried_macro_value(declaration, &mut next_syntax_id);
                        let key = MacroKey {
                            module: source_module.id,
                            name: declaration.name.clone(),
                            modifier: declaration.modifier,
                            syntax: declaration.syntax.id,
                        };
                        let kind =
                            if Some(source_module.id) == syntax && declaration.name == "quote" {
                                MacroKind::Quote
                            } else if Some(source_module.id) == syntax
                                && declaration.name == "parse_quote"
                            {
                                MacroKind::ParseQuote
                            } else if Some(source_module.id) == cinterop
                                && declaration.name == "__c_string_literal"
                            {
                                MacroKind::CString
                            } else if source_module
                                .path
                                .ends_with(std::path::Path::new("std/source.sta"))
                                && !declaration.modifier
                                && declaration.value.is_none()
                                && let Some(primitive) = match declaration.name.as_str() {
                                    "line" => Some(SourceLocationMacro::Line),
                                    "column" => Some(SourceLocationMacro::Column),
                                    "file" => Some(SourceLocationMacro::File),
                                    _ => None,
                                }
                            {
                                MacroKind::SourceLocation(primitive)
                            } else if source_module
                                .path
                                .ends_with(std::path::Path::new("std/annotation.sta"))
                                && declaration.modifier
                                && declaration.name == "doc"
                            {
                                MacroKind::Doc
                            } else if source_module
                                .path
                                .ends_with(std::path::Path::new("std/annotation.sta"))
                                && declaration.modifier
                                && declaration.name == "feature"
                            {
                                MacroKind::Feature
                            } else if source_module
                                .path
                                .ends_with(std::path::Path::new("std/annotation.sta"))
                                && declaration.modifier
                                && declaration.name == "no_prelude"
                            {
                                MacroKind::NoPrelude
                            } else if source_module
                                .path
                                .ends_with(std::path::Path::new("std/source.sta"))
                                && declaration.modifier
                                && declaration.name == "track_caller"
                            {
                                MacroKind::TrackCaller
                            } else if standard_library_directory.as_ref().is_some_and(|root| {
                                source_module.path == root.join("annotation.sta")
                            }) && declaration.modifier
                                && declaration.name == "sized_opaque"
                            {
                                MacroKind::SizedOpaque
                            } else if standard_library_directory.as_ref().is_some_and(|root| {
                                source_module.path == root.join("annotation.sta")
                            }) && declaration.modifier
                                && declaration.name == "recursive_constructor"
                            {
                                MacroKind::RecursiveConstructor
                            } else if standard_library_directory.as_ref().is_some_and(|root| {
                                source_module.path == root.join("annotation.sta")
                            }) && declaration.modifier
                                && declaration.name == "syntax_node"
                            {
                                MacroKind::SyntaxNode
                            } else if let Some(value) = &declaration.value {
                                MacroKind::User(value.clone())
                            } else {
                                MacroKind::User(Expression::Product(
                                    staple_syntax::ProductExpression::empty(),
                                ))
                            };
                        let (arity, mut parameters, mut result) =
                            if matches!(kind, MacroKind::Quote | MacroKind::ParseQuote) {
                                let (parameters, result) = declaration
                                    .annotation
                                    .as_ref()
                                    .and_then(compiler_macro_signature)
                                    .unwrap_or((Vec::new(), MetaType::Syntax));
                                (parameters.len(), parameters, result)
                            } else {
                                let arity = declaration
                                    .annotation
                                    .as_ref()
                                    .map(macro_annotation_arity)
                                    .unwrap_or_else(|| {
                                        declaration
                                            .value
                                            .as_ref()
                                            .map(expression_arity)
                                            .unwrap_or(0)
                                    });
                                let (parameters, result) = declaration
                                    .annotation
                                    .as_ref()
                                    .and_then(macro_signature)
                                    .unwrap_or_else(|| {
                                        let (parameters, result, _) =
                                            inferred_macro_signature(declaration.value.as_ref());
                                        (parameters, result)
                                    });
                                (arity, parameters, result)
                            };
                        // An explicit argument is typed `Parenthesized<X>` on
                        // the parameter, as in an annotation.
                        if declaration.modifier && declaration.annotation.is_none() {
                            if let Some(last) = parameters.last_mut() {
                                *last = MetaType::Item;
                            }
                            result = MetaType::Item;
                        }
                        let is_template = matches!(&kind, MacroKind::User(value)
                            if templates::template_parts(value).is_some());
                        definitions.insert(
                            key.clone(),
                            MacroDefinition {
                                key: key.clone(),
                                declaration: declaration.clone(),
                                arity,
                                parameters,
                                result,
                                kind,
                                is_template,
                                overload,
                            },
                        );
                        let namespace = if declaration.modifier {
                            &mut scopes[source_module.id.0].modifiers
                        } else {
                            &mut scopes[source_module.id.0].macros
                        };
                        namespace
                            .entry(declaration.name.clone())
                            .or_default()
                            .push(key);
                    }
                    // `Parse` and the `std.syntax` intrinsics are scope entries
                    // so they import, re-export, and rename like helpers do.
                    Item::TraitDeclaration(declaration) => {
                        scopes[source_module.id.0].helpers.insert(
                            declaration.name.clone(),
                            HelperDefinition {
                                module: source_module.id,
                                binding: Rc::new(Binding {
                                    syntax: declaration.syntax.clone(),
                                    docs: Vec::new(),
                                    member_modifiers: Vec::new(),
                                    visibility: declaration.visibility,
                                    kind: BindingKind::Extern,
                                    mutable: false,
                                    signal: false,
                                    name: declaration.name.clone(),
                                    annotation: None,
                                    companion_target: None,
                                    companion_generics: None,
                                    track_caller: false,
                                    value: None,
                                }),
                            },
                        );
                    }
                    Item::ExternBlock(block) if block.abi == "\"staple-intrinsic\"" => {
                        for binding in &block.bindings {
                            let intrinsic = if Some(source_module.id) == syntax {
                                SyntaxIntrinsic::from_name(&binding.name)
                            } else {
                                SyntaxIntrinsic::from_float_name(&binding.name)
                            };
                            if intrinsic.is_some() || binding.kind == BindingKind::Extern {
                                let mut binding = binding.clone();
                                if block.visibility == Visibility::Public {
                                    binding.visibility = Visibility::Public;
                                }
                                scopes[source_module.id.0].helpers.insert(
                                    binding.name.clone(),
                                    HelperDefinition {
                                        module: source_module.id,
                                        binding: Rc::new(binding),
                                    },
                                );
                            }
                        }
                    }
                    Item::Binding(binding) => {
                        if binding.value.is_some() {
                            scopes[source_module.id.0].helpers.insert(
                                binding.name.clone(),
                                HelperDefinition {
                                    module: source_module.id,
                                    binding: Rc::new(binding.clone()),
                                },
                            );
                        }
                    }
                    // `@doc` and `@track_caller` leave a binding's value
                    // unchanged, so it stays usable at compile time.
                    Item::Modified(modified)
                        if modified.modifiers.iter().all(|modifier| {
                            modifier.namespace.is_none()
                                && matches!(modifier.name.as_str(), "doc" | "track_caller")
                        }) =>
                    {
                        if let Item::Binding(binding) = modified.item.as_ref()
                            && binding.value.is_some()
                        {
                            scopes[source_module.id.0].helpers.insert(
                                binding.name.clone(),
                                HelperDefinition {
                                    module: source_module.id,
                                    binding: Rc::new(binding.clone()),
                                },
                            );
                        }
                    }
                    _ => {}
                }
            }
        }

        // A type's namespace offers the macros and helpers of all its
        // companion blocks; each block itself sees only its own and those of
        // the module it is written in.
        for namespace in program.modules().iter().filter(|module| module.namespace) {
            let mut shared = ModuleScope::default();
            for block in program.companion_blocks(namespace.id) {
                let scope = &scopes[block.0];
                for (name, keys) in &scope.macros {
                    shared
                        .macros
                        .entry(name.clone())
                        .or_default()
                        .extend(keys.iter().cloned());
                }
                for (name, keys) in &scope.modifiers {
                    shared
                        .modifiers
                        .entry(name.clone())
                        .or_default()
                        .extend(keys.iter().cloned());
                }
                for (name, helper) in &scope.helpers {
                    shared
                        .helpers
                        .entry(name.clone())
                        .or_insert_with(|| helper.clone());
                }
            }
            let scope = &mut scopes[namespace.id.0];
            scope.macros = shared.macros;
            scope.modifiers = shared.modifiers;
            scope.helpers = shared.helpers;
        }

        let mut public_macros = HashMap::<(ModuleId, String, bool), Vec<MacroKey>>::new();
        for definition in definitions
            .values()
            .filter(|definition| definition.declaration.visibility == Visibility::Public)
        {
            public_macros
                .entry((
                    program.companion_primary(definition.key.module),
                    definition.key.name.clone(),
                    definition.key.modifier,
                ))
                .or_default()
                .push(definition.key.clone());
        }
        let mut public_helpers = program
            .modules()
            .iter()
            .flat_map(|module| {
                scopes[module.id.0]
                    .helpers
                    .iter()
                    .filter(|(_, helper)| helper.binding.visibility == Visibility::Public)
                    .map(move |(name, helper)| ((module.id, name.clone()), helper.clone()))
            })
            .collect::<HashMap<_, _>>();
        // A companion (or ordinary `pub mod`) submodule is a macro-callable
        // namespace, e.g. `Box.make(...)` for a macro `make` declared inside
        // `companion<T> Box<T> { ... }`. Seeded here and carried through the
        // same re-export fixed point as `public_macros`/`public_helpers`
        // below, so `pub use Module.(Name)` re-exports the namespace the
        // same way it re-exports a value or type — mirroring how
        // `resolve.rs`'s `export_interface_item` treats `namespaces` as just
        // another kind of interface entry.
        let mut public_namespaces = HashMap::<(ModuleId, String), ModuleId>::new();
        for source_module in program.modules() {
            for item in &source_module.syntax.items {
                if let Item::Submodule(submodule) = item
                    && submodule.visibility == Visibility::Public
                    && let Some(child) = program.namespace_child(submodule.syntax.id)
                {
                    public_namespaces.insert((source_module.id, submodule.name.clone()), child);
                }
            }
            for (name, namespace, visibility) in program.type_namespaces(source_module.id) {
                if visibility == Visibility::Public {
                    public_namespaces.insert((source_module.id, name), namespace);
                }
            }
        }

        loop {
            let previous_macros = public_macros.clone();
            let previous_helpers = public_helpers.clone();
            let previous_namespaces = public_namespaces.clone();
            let mut changed = false;
            for source_module in program.modules() {
                for item in &source_module.syntax.items {
                    let Item::UseDeclaration(use_) = item else {
                        continue;
                    };
                    if use_.visibility != Visibility::Public {
                        continue;
                    }
                    let Some(imported) = program.imported_module(use_.syntax.id) else {
                        continue;
                    };
                    let names = match provisional_use_kind(program, use_) {
                        UseKind::Dotted => Vec::new(),
                        UseKind::Namespace => Vec::new(),
                        UseKind::Glob => previous_macros
                            .keys()
                            .filter(|(module, _, _)| *module == imported)
                            .map(|(_, name, _)| (name.clone(), name.clone()))
                            .chain(
                                previous_helpers
                                    .keys()
                                    .filter(|(module, _)| *module == imported)
                                    .map(|(_, name)| (name.clone(), name.clone())),
                            )
                            .chain(
                                previous_namespaces
                                    .keys()
                                    .filter(|(module, _)| *module == imported)
                                    .map(|(_, name)| (name.clone(), name.clone())),
                            )
                            .collect(),
                        UseKind::Selected(names) => names
                            .iter()
                            .map(|import| (import.name.clone(), import.alias().to_owned()))
                            .collect(),
                        UseKind::Renamed { item, alias } => {
                            vec![(item.clone(), alias.clone())]
                        }
                    };
                    for (item, alias) in names {
                        for modifier in [false, true] {
                            if let Some(keys) =
                                previous_macros.get(&(imported, item.clone(), modifier))
                            {
                                changed |= public_macros
                                    .insert(
                                        (source_module.id, alias.clone(), modifier),
                                        keys.clone(),
                                    )
                                    .is_none();
                            }
                        }
                        if let Some(helper) = previous_helpers.get(&(imported, item.clone())) {
                            changed |= public_helpers
                                .insert((source_module.id, alias.clone()), helper.clone())
                                .is_none();
                        }
                        if let Some(namespace) = previous_namespaces.get(&(imported, item)) {
                            changed |= public_namespaces
                                .insert((source_module.id, alias), *namespace)
                                .is_none();
                        }
                    }
                }
            }
            if !changed {
                break;
            }
        }

        let mut package_macros = public_macros.clone();
        for definition in definitions
            .values()
            .filter(|definition| definition.declaration.visibility == Visibility::Package)
        {
            package_macros
                .entry((
                    program.companion_primary(definition.key.module),
                    definition.key.name.clone(),
                    definition.key.modifier,
                ))
                .or_default()
                .push(definition.key.clone());
        }
        let mut package_helpers = public_helpers.clone();
        for module in program.modules() {
            for (name, helper) in &scopes[module.id.0].helpers {
                if helper.binding.visibility == Visibility::Package {
                    package_helpers.insert((module.id, name.clone()), helper.clone());
                }
            }
        }
        let mut package_namespaces = public_namespaces.clone();
        for module in program.modules() {
            for item in &module.syntax.items {
                if let Item::Submodule(submodule) = item
                    && submodule.visibility == Visibility::Package
                    && let Some(child) = program.namespace_child(submodule.syntax.id)
                {
                    package_namespaces.insert((module.id, submodule.name.clone()), child);
                }
            }
            for (name, namespace, visibility) in program.type_namespaces(module.id) {
                if visibility == Visibility::Package {
                    package_namespaces.insert((module.id, name), namespace);
                }
            }
        }
        loop {
            let previous_macros = package_macros.clone();
            let previous_helpers = package_helpers.clone();
            let previous_namespaces = package_namespaces.clone();
            let mut changed = false;
            for source_module in program.modules() {
                for item in &source_module.syntax.items {
                    let Item::UseDeclaration(use_) = item else {
                        continue;
                    };
                    let Some(imported) = program.imported_module(use_.syntax.id) else {
                        continue;
                    };
                    let same_package = macro_same_package(program, source_module.id, imported);
                    // A plain `pub use` glob also re-exports package-visible
                    // macros, helpers, and namespaces, but only at package
                    // visibility; the public maps never gain them.
                    let exports_package_items = match use_.visibility {
                        Visibility::Package => same_package,
                        Visibility::Public => {
                            same_package && provisional_use_kind(program, use_) == UseKind::Glob
                        }
                        Visibility::Private => false,
                    };
                    if !exports_package_items {
                        continue;
                    }
                    let names = match provisional_use_kind(program, use_) {
                        UseKind::Dotted | UseKind::Namespace => Vec::new(),
                        UseKind::Glob => previous_macros
                            .keys()
                            .filter(|(module, _, _)| *module == imported)
                            .map(|(_, name, _)| (name.clone(), name.clone()))
                            .chain(
                                previous_helpers
                                    .keys()
                                    .filter(|(module, _)| *module == imported)
                                    .map(|(_, name)| (name.clone(), name.clone())),
                            )
                            .chain(
                                previous_namespaces
                                    .keys()
                                    .filter(|(module, _)| *module == imported)
                                    .map(|(_, name)| (name.clone(), name.clone())),
                            )
                            .collect(),
                        UseKind::Selected(names) => names
                            .iter()
                            .map(|import| (import.name.clone(), import.alias().to_owned()))
                            .collect(),
                        UseKind::Renamed { item, alias } => vec![(item.clone(), alias.clone())],
                    };
                    for (item, alias) in names {
                        for modifier in [false, true] {
                            if let Some(keys) =
                                previous_macros.get(&(imported, item.clone(), modifier))
                            {
                                changed |= package_macros
                                    .insert(
                                        (source_module.id, alias.clone(), modifier),
                                        keys.clone(),
                                    )
                                    .is_none();
                            }
                        }
                        if let Some(helper) = previous_helpers.get(&(imported, item.clone())) {
                            changed |= package_helpers
                                .insert((source_module.id, alias.clone()), helper.clone())
                                .is_none();
                        }
                        if let Some(namespace) = previous_namespaces.get(&(imported, item)) {
                            changed |= package_namespaces
                                .insert((source_module.id, alias), *namespace)
                                .is_none();
                        }
                    }
                }
            }
            if !changed {
                break;
            }
        }

        let mut all_macros = HashMap::<(ModuleId, String, bool), Vec<MacroKey>>::new();
        for definition in definitions.values() {
            all_macros
                .entry((
                    definition.key.module,
                    definition.key.name.clone(),
                    definition.key.modifier,
                ))
                .or_default()
                .push(definition.key.clone());
        }
        let all_helpers = program
            .modules()
            .iter()
            .flat_map(|module| {
                scopes[module.id.0]
                    .helpers
                    .iter()
                    .map(move |(name, helper)| ((module.id, name.clone()), helper.clone()))
            })
            .collect::<HashMap<_, _>>();
        let all_namespaces = program
            .modules()
            .iter()
            .flat_map(|module| {
                module.syntax.items.iter().filter_map(move |item| {
                    let Item::Submodule(submodule) = item else {
                        return None;
                    };
                    let child = program.namespace_child(submodule.syntax.id)?;
                    Some(((module.id, submodule.name.clone()), child))
                })
            })
            .chain(program.modules().iter().flat_map(|module| {
                program
                    .type_namespaces(module.id)
                    .into_iter()
                    .map(move |(name, namespace, _)| ((module.id, name), namespace))
            }))
            .collect::<HashMap<_, _>>();

        for source_module in program.modules() {
            if let Some(core) = core
                && source_module.id != core
            {
                // The implicit import behaves like a private `use std.core.*`, so
                // same-package modules also see its package-visible items.
                let (macros, helpers, namespaces) =
                    if macro_same_package(program, core, source_module.id) {
                        (&package_macros, &package_helpers, &package_namespaces)
                    } else {
                        (&public_macros, &public_helpers, &public_namespaces)
                    };
                for ((module, name, modifier), keys) in macros {
                    if *module != core {
                        continue;
                    }
                    let namespace = if *modifier {
                        &mut scopes[source_module.id.0].modifiers
                    } else {
                        &mut scopes[source_module.id.0].macros
                    };
                    namespace
                        .entry(name.clone())
                        .or_insert_with(|| keys.clone());
                }
                for ((module, name), binding) in helpers {
                    if *module == core {
                        scopes[source_module.id.0]
                            .helpers
                            .entry(name.clone())
                            .or_insert_with(|| binding.clone());
                    }
                }
                for ((module, name), target) in namespaces {
                    if *module == core {
                        scopes[source_module.id.0]
                            .namespaces
                            .entry(name.clone())
                            .or_insert_with(|| *target);
                    }
                }
            }
            if program.module_uses_prelude(source_module.id)
                && let Some(prelude) = prelude
                && source_module.id != prelude
            {
                for ((module, name, modifier), keys) in &public_macros {
                    if *module != prelude {
                        continue;
                    }
                    let namespace = if *modifier {
                        &mut scopes[source_module.id.0].modifiers
                    } else {
                        &mut scopes[source_module.id.0].macros
                    };
                    namespace
                        .entry(name.clone())
                        .or_insert_with(|| keys.clone());
                }
                for ((module, name), binding) in &public_helpers {
                    let scope = &mut scopes[source_module.id.0];
                    // As for a glob: the module's own macro of the same name
                    // must not be hidden by a prelude value.
                    if *module == prelude
                        && !scope.macros.contains_key(name)
                        && !scope.modifiers.contains_key(name)
                    {
                        scope
                            .helpers
                            .entry(name.clone())
                            .or_insert_with(|| binding.clone());
                    }
                }
                for ((module, name), target) in &public_namespaces {
                    if *module == prelude {
                        scopes[source_module.id.0]
                            .namespaces
                            .entry(name.clone())
                            .or_insert_with(|| *target);
                    }
                }
            }
            for (namespace, target) in program.root_qualified_modules(source_module.id) {
                scopes[source_module.id.0]
                    .namespaces
                    .insert(namespace.to_owned(), target);
            }
            for item in &source_module.syntax.items {
                if let Item::Submodule(submodule) = item
                    && let Some(child) = program.namespace_child(submodule.syntax.id)
                {
                    scopes[source_module.id.0]
                        .namespaces
                        .insert(submodule.name.clone(), child);
                }
            }
            for (name, namespace, _) in program.type_namespaces(source_module.id) {
                scopes[source_module.id.0]
                    .namespaces
                    .insert(name, namespace);
            }
            for item in &source_module.syntax.items {
                let Item::UseDeclaration(use_) = item else {
                    continue;
                };
                let Some(imported) = program.imported_module(use_.syntax.id) else {
                    continue;
                };
                let (macros, helpers, namespaces) = if use_.visibility == Visibility::Private
                    && macro_is_ancestor(program, imported, source_module.id)
                {
                    (&all_macros, &all_helpers, &all_namespaces)
                } else if use_.visibility != Visibility::Public
                    && macro_same_package(program, imported, source_module.id)
                {
                    (&package_macros, &package_helpers, &package_namespaces)
                } else {
                    (&public_macros, &public_helpers, &public_namespaces)
                };
                match provisional_use_kind(program, use_) {
                    UseKind::Dotted => {}
                    UseKind::Namespace => {
                        if let Some(name) = use_.path.last() {
                            scopes[source_module.id.0]
                                .namespaces
                                .insert(name.clone(), imported);
                        }
                    }
                    UseKind::Glob => {
                        for ((_, name, modifier), keys) in macros
                            .iter()
                            .filter(|((module, _, _), _)| *module == imported)
                        {
                            let namespace = if *modifier {
                                &mut scopes[source_module.id.0].modifiers
                            } else {
                                &mut scopes[source_module.id.0].macros
                            };
                            namespace
                                .entry(name.clone())
                                .or_insert_with(|| keys.clone());
                        }
                        for ((module, name), binding) in helpers {
                            let scope = &mut scopes[source_module.id.0];
                            // A glob never shadows a name the scope already
                            // has. Helpers are looked up before macros, so a
                            // glob-imported value would otherwise hide the
                            // module's own macro of the same name.
                            if *module == imported
                                && !scope.macros.contains_key(name)
                                && !scope.modifiers.contains_key(name)
                            {
                                scope
                                    .helpers
                                    .entry(name.clone())
                                    .or_insert_with(|| binding.clone());
                            }
                        }
                        for ((module, name), target) in namespaces {
                            if *module == imported {
                                scopes[source_module.id.0]
                                    .namespaces
                                    .entry(name.clone())
                                    .or_insert_with(|| *target);
                            }
                        }
                    }
                    UseKind::Selected(names) => {
                        for import in names {
                            Self::install_selected(
                                &mut scopes[source_module.id.0],
                                imported,
                                &import.name,
                                import.alias(),
                                macros,
                                helpers,
                                namespaces,
                            );
                        }
                    }
                    UseKind::Renamed { item, alias } => Self::install_selected(
                        &mut scopes[source_module.id.0],
                        imported,
                        &item,
                        &alias,
                        macros,
                        helpers,
                        namespaces,
                    ),
                }
            }
        }

        let use_kinds: HashMap<SyntaxId, UseKind> = program
            .modules()
            .iter()
            .flat_map(|module| {
                module.syntax.items.iter().filter_map(|item| match item {
                    Item::UseDeclaration(declaration) => Some((
                        declaration.syntax.id,
                        provisional_use_kind(program, declaration),
                    )),
                    _ => None,
                })
            })
            .collect();
        let find_module = |dotted: &str| {
            program
                .modules()
                .iter()
                .find(|module| program.module_dotted_name(module.id).as_deref() == Some(dotted))
                .map(|module| module.id)
        };
        let std_modules = StdModules {
            ops: find_module("std.ops"),
            try_: find_module("std.try"),
            result: find_module("std.result"),
            cmp: find_module("std.cmp"),
            convert: find_module("std.convert"),
            range: find_module("std.range"),
            boolean: find_module("std.boolean"),
            fmt: find_module("std.fmt"),
            index: find_module("std.index"),
            syntax: find_module("std.syntax"),
            drop: find_module("std.drop"),
            coroutine: find_module("std.coroutine"),
        };
        let closure =
            ClosureIndex::build(program, &use_kinds, program.imported_modules(), std_modules);
        let macro_by_item = definitions
            .keys()
            .map(|key| (key.syntax, key.clone()))
            .collect();
        let mut expander = Self {
            definitions,
            scopes,
            imported_modules: program.imported_modules().clone(),
            use_kinds,
            closure,
            macro_closures: HashMap::new(),
            unit_hashes: HashMap::new(),
            template_items: HashSet::new(),
            macro_by_item,
            helper_slots: HashMap::new(),
            item_expansions: HashMap::new(),
            stage_stack: Vec::new(),
            macros_ready: HashSet::new(),
            macros_failed: HashSet::new(),
            program_shell: Some(Arc::new(program.clone())),
            prepared_macros: HashSet::new(),
            checked_units: HashSet::new(),
            compiled_only_items: Vec::new(),
            readying_for_check: false,
            interpreted_only_items: HashSet::new(),
            compiled_only_expanded: None,
            constant_values: HashMap::new(),
            constant_failures: HashSet::new(),
            constant_batches: Vec::new(),
            constants_collected: HashSet::new(),
            constants_readying: Vec::new(),
            reported_cycles: Vec::new(),
            expanded_check_items: HashSet::new(),
            cycles: Vec::new(),
            macro_ready_order: Vec::new(),
            running_macros: Vec::new(),
            local_scopes: Vec::new(),
            closure_misses: Vec::new(),
            module_names: program
                .modules()
                .iter()
                .map(|module| {
                    program
                        .module_dotted_name(module.id)
                        .unwrap_or_else(|| module.path.display().to_string())
                })
                .collect(),
            compile_time_depth: 0,
            soft_stage: 0,
            invoked_macros: HashSet::new(),
            child_modules: program.child_modules().clone(),
            parent_modules: program
                .modules()
                .iter()
                .map(|module| program.parent_module(module.id))
                .collect(),
            companion_modules: program
                .modules()
                .iter()
                .map(|module| module.companion)
                .collect(),
            diagnostics: Vec::new(),
            next_syntax_id,
            next_annotation_id: 0,
            token_hygiene: false,
            anchor_span: None,
            next_mark: 1,
            expansion_stack: Vec::new(),
            modifier_frames: Vec::new(),
            emitted_items: None,
            invocations: HashMap::new(),
            module_packages: program
                .modules()
                .iter()
                .map(|module| program.package_of(module.id))
                .collect(),
            active_features: program.active_features().clone(),
            declared_features: program
                .package_graph()
                .map(|graph| {
                    graph
                        .packages
                        .iter()
                        .enumerate()
                        .map(|(index, package)| {
                            (
                                staple_project::PackageId(index),
                                package.features.keys().cloned().collect(),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default(),
            suppress_expansion_trailer: false,
            invocation_spans: Vec::new(),
            active_calls: Vec::new(),
            root_invocation_span: None,
            caller_location_spans: HashMap::new(),
            source_files: source_files(program),
            syntax_module: syntax,
            float_companion_modules,
            float_namespaces,
            integer_companion_modules,
            integer_namespaces,
            trait_registry: traits::Registry::default(),
        };
        let mut helper_slots: HashMap<SyntaxId, Vec<(usize, String)>> = HashMap::new();
        for (scope, entry) in expander.scopes.iter().enumerate() {
            for (name, helper) in &entry.helpers {
                helper_slots
                    .entry(helper.binding.syntax.id)
                    .or_default()
                    .push((scope, name.clone()));
            }
        }
        expander.helper_slots = helper_slots;
        expander.template_items = expander
            .definitions
            .values()
            .filter(|definition| definition.is_template)
            .map(|definition| definition.declaration.syntax.id)
            .collect();
        expander.trait_registry = traits::Registry::collect(program);
        expander
    }

    /// The compile-time closure of the macro declared by the item `id`.
    fn macro_closure(&mut self, id: closure::ItemId) -> MacroClosure {
        let templates = &self.template_items;
        let lookup = Lookup {
            scopes: &self.scopes,
            parents: &self.parent_modules,
            companions: &self.companion_modules,
        };
        self.closure
            .closure(&lookup, id, &|item| templates.contains(&item))
    }

    fn analysis(&mut self) -> MacroAnalysis {
        MacroAnalysis {
            closures: self.macro_closures.clone(),
            macro_ready_order: self.macro_ready_order.clone(),
            cycles: self.cycles.clone(),
            closure_misses: self.closure_misses.clone(),
            templates: self
                .definitions
                .values()
                .filter(|definition| definition.is_template)
                .map(|definition| definition.declaration.syntax.id)
                .collect(),
            definitions: self
                .definitions
                .values()
                .map(|definition| (definition.declaration.syntax.id, resolved_macro(definition)))
                .collect(),
            invocations: self.invocations.clone(),
            helpers: self
                .scopes
                .iter()
                .flat_map(|scope| scope.helpers.values())
                .filter(|helper| binding_is_compile_time_helper(&helper.binding))
                .map(|helper| (helper.module, (*helper.binding).clone()))
                .collect(),
            checked_binding_types: compiled_call::checked_binding_types()
                .into_iter()
                .map(|binding| ((binding.source, binding.start, binding.end), binding.ty))
                .collect(),
            compile_time_items: self
                .syntax_module
                .map(|module| {
                    self.scopes[module.0]
                        .helpers
                        .values()
                        .filter(|helper| self.helper_intrinsic(helper).is_some())
                        .map(|helper| (module, helper.binding.name.clone()))
                        .collect()
                })
                .unwrap_or_default(),
            caller_location_spans: self.caller_location_spans.clone(),
            check: None,
            next_syntax_id: self.next_syntax_id,
        }
    }

    fn record_invoked(&mut self, definition: &MacroDefinition) {
        if !self.invoked_macros.contains(&definition.key) {
            self.invoked_macros.insert(definition.key.clone());
        }
    }

    fn record_invocation(&mut self, syntax: SyntaxId, definition: &MacroDefinition) {
        self.invocations.insert(syntax, resolved_macro(definition));
    }

    fn install_selected(
        scope: &mut ModuleScope,
        imported: ModuleId,
        item: &str,
        local: &str,
        public_macros: &HashMap<(ModuleId, String, bool), Vec<MacroKey>>,
        public_helpers: &HashMap<(ModuleId, String), HelperDefinition>,
        public_namespaces: &HashMap<(ModuleId, String), ModuleId>,
    ) {
        for modifier in [false, true] {
            if let Some(keys) = public_macros.get(&(imported, item.to_owned(), modifier)) {
                let namespace = if modifier {
                    &mut scope.modifiers
                } else {
                    &mut scope.macros
                };
                namespace
                    .entry(local.to_owned())
                    .or_insert_with(|| keys.clone());
            }
        }
        if let Some(helper) = public_helpers.get(&(imported, item.to_owned())) {
            scope
                .helpers
                .entry(local.to_owned())
                .or_insert_with(|| helper.clone());
        }
        if let Some(target) = public_namespaces.get(&(imported, item.to_owned())) {
            scope
                .namespaces
                .entry(local.to_owned())
                .or_insert_with(|| *target);
        }
    }

    fn validate_definitions(&mut self) {
        // In declaration order, so the diagnostics come out the same every run.
        let mut ordered = self.definitions.values().collect::<Vec<_>>();
        ordered.sort_by_key(|definition| definition.key.syntax.0);
        let mut groups =
            std::collections::BTreeMap::<(usize, String, bool), Vec<MacroDefinition>>::new();
        for definition in ordered.iter().copied() {
            if !definition.declaration.type_parameters.is_empty()
                && !matches!(definition.kind, MacroKind::ParseQuote)
            {
                self.diagnostics.push(Diagnostic::new(
                    definition.declaration.syntax.span.clone(),
                    "generic user-defined macros are not supported",
                ));
            }
            if let (MacroKind::User(value), None) =
                (&definition.kind, definition.declaration.annotation.as_ref())
            {
                let mut untyped = Vec::new();
                untyped_macro_parameters(value, &mut untyped);
                for (name, syntax) in untyped {
                    self.diagnostics.push(Diagnostic::new(
                        syntax.span.clone(),
                        format!(
                            "parameter `{name}` of macro `{}` has no type; annotate the macro (`macro {}: Expr -> Expr = …`) or give the parameter a type (`{name}: Expr`)",
                            definition.key.name, definition.key.name
                        ),
                    ));
                }
            }
            groups
                .entry((
                    definition.key.module.0,
                    definition.key.name.clone(),
                    definition.key.modifier,
                ))
                .or_default()
                .push(definition.clone());
        }
        for ((_, name, modifier), mut definitions) in groups {
            definitions.sort_by_key(|definition| definition.key.syntax.0);
            for (index, definition) in definitions.iter().enumerate() {
                if let Some(previous) = definitions[..index]
                    .iter()
                    .find(|previous| previous.parameters == definition.parameters)
                {
                    self.diagnostics.push(Diagnostic::new(
                        definition.declaration.syntax.span.clone(),
                        format!(
                            "duplicate {}macro overload `{}{name}: {}`",
                            if modifier { "modifier " } else { "" },
                            if modifier { "@" } else { "" },
                            format_meta_signature(&definition.parameters)
                        ),
                    ));
                    self.diagnostics.push(Diagnostic::new(
                        previous.declaration.syntax.span.clone(),
                        "previous overload defined here",
                    ));
                }
            }
        }
        for definition in ordered {
            if let Some(annotation) = &definition.declaration.annotation {
                let before = self.diagnostics.len();
                reject_compile_forall(annotation, &mut self.diagnostics);
                if self.diagnostics.len() != before {
                    continue;
                }
            }
            if definition.declaration.annotation.is_none()
                && definition
                    .declaration
                    .value
                    .as_ref()
                    .is_some_and(invalid_separated_parameter)
            {
                self.diagnostics.push(Diagnostic::new(
                    definition.declaration.syntax.span.clone(),
                    "`Separated` may only be the entire contents of `Parenthesized`, `Bracketed`, or `Braced`",
                ));
            }
            if let Some(annotation) = &definition.declaration.annotation
                && !matches!(definition.kind, MacroKind::ParseQuote)
                && !valid_macro_annotation(annotation)
            {
                self.diagnostics.push(Diagnostic::new(
                    annotation.syntax().span.clone(),
                    if type_contains_named(annotation, "Separated")
                    {
                        "`Separated` may only be the entire contents of `Parenthesized`, `Bracketed`, or `Braced`"
                    } else {
                        "a macro annotation must accept one or more syntax-category parameters and return a syntax category"
                    },
                ));
            }
            if definition
                .parameters
                .iter()
                .any(|parameter| matches!(parameter, MetaType::SlottedProduct(_)))
            {
                self.diagnostics.push(Diagnostic::new(
                    definition.declaration.syntax.span.clone(),
                    "slotted product syntax shapes may only appear inside delimited contents",
                ));
            }
            if let Some(entries) = &definition.declaration.modifier_vocabulary {
                if definition.key.modifier
                    || definition.parameters.first() != Some(&MetaType::MacroCallMetadata)
                {
                    self.diagnostics.push(Diagnostic::new(definition.declaration.syntax.span.clone(), "a modifier vocabulary requires a function-style macro whose first parameter is `MacroCallMetadata`"));
                }
                for entry in entries {
                    if entry
                        .argument
                        .as_ref()
                        .is_some_and(|ty| vocabulary_argument_meta(ty).is_none())
                    {
                        self.diagnostics.push(Diagnostic::new(
                            entry.syntax.span.clone(),
                            "invalid modifier vocabulary argument type",
                        ));
                    }
                }
            }
            validate_top_level_sequence(definition, &mut self.diagnostics);
            if definition.parameters.iter().any(invalid_raw_syntax_shape) {
                self.diagnostics.push(Diagnostic::new(
                    definition.declaration.syntax.span.clone(),
                    "opaque `Syntax` may be a top-level argument or the entire contents of a delimiter, but cannot be partitioned by `Sequence`, `Separated`, `Option`, or product shapes",
                ));
            }
            if let (Some(annotation), Some(body)) = (
                definition.declaration.annotation.as_ref(),
                definition.declaration.value.as_ref(),
            ) && let Some((parameters, _)) = macro_signature(annotation)
            {
                for (index, (declared, body_parameter)) in parameters
                    .iter()
                    .zip(macro_body_parameter_types(body))
                    .enumerate()
                {
                    let implicit_modifier_item = definition.key.modifier
                        && index + 1 == parameters.len()
                        && *declared == MetaType::Item
                        && body_parameter == Some(MetaType::SyntaxNode);
                    let effective_declared =
                        if definition.key.modifier && index + 1 != parameters.len() {
                            modifier_argument_meta_type(declared).unwrap_or(declared)
                        } else {
                            declared
                        };
                    if !implicit_modifier_item
                        && body_parameter.is_some_and(|body_parameter| {
                            body_parameter != *effective_declared
                                && !(effective_declared == &MetaType::MacroCallMetadata
                                    && matches!(
                                        body_parameter,
                                        MetaType::SlottedProduct(_) | MetaType::Product(_)
                                    ))
                        })
                    {
                        self.diagnostics.push(Diagnostic::new(
                            body.syntax().span.clone(),
                            format!(
                                "macro `{}` parameter {} conflicts with its annotation",
                                definition.key.name,
                                index + 1
                            ),
                        ));
                    }
                }
            }
            if definition.key.modifier {
                if matches!(
                    definition.key.name.as_str(),
                    "recursive_constructor"
                        | "syntax_node"
                        | "doc"
                        | "feature"
                        | "no_prelude"
                        | "track_caller"
                        | "sized_opaque"
                ) && !matches!(
                    definition.kind,
                    MacroKind::Doc
                        | MacroKind::Feature
                        | MacroKind::NoPrelude
                        | MacroKind::TrackCaller
                        | MacroKind::SizedOpaque
                        | MacroKind::RecursiveConstructor
                        | MacroKind::SyntaxNode
                ) {
                    self.diagnostics.push(Diagnostic::new(
                        definition.declaration.syntax.span.clone(),
                        format!(
                            "modifier name `@{}` is reserved by the compiler",
                            definition.key.name
                        ),
                    ));
                }
                let valid_parameters = match definition.parameters.as_slice() {
                    [MetaType::Item] => true,
                    [leading, MetaType::Item] => {
                        modifier_argument_meta_type(leading).is_some_and(valid_modifier_argument)
                    }
                    _ => false,
                };
                let valid_result = matches!(definition.result, MetaType::Item | MetaType::Syntax)
                    || matches!(&definition.result, MetaType::Sequence(inner) if **inner == MetaType::Item);
                if !valid_parameters || !valid_result {
                    self.diagnostics.push(Diagnostic::new(
                        definition.declaration.syntax.span.clone(),
                        format!(
                            "modifier macro `@{}` must have signature `Item -> Item`, `Item -> Sequence<Item>`, or `Item -> Syntax`, optionally with a leading `Parenthesized<Expr | Type | Pattern> ->` argument",
                            definition.key.name
                        ),
                    ));
                }
            } else if definition.parameters.contains(&MetaType::Item) {
                self.diagnostics.push(Diagnostic::new(
                    definition.declaration.syntax.span.clone(),
                    format!(
                        "function-style macro `{}` cannot accept `Item`; define a modifier macro with `macro @{}` instead",
                        definition.key.name, definition.key.name
                    ),
                ));
            }
            if definition.key.modifier
                && definition.parameters.iter().any(|parameter| {
                    *parameter == MetaType::Visibility
                        || meta_type_contains_macro_call_metadata(parameter)
                })
            {
                self.diagnostics.push(Diagnostic::new(
                    definition.declaration.syntax.span.clone(),
                    "modifier macros do not accept visibility or macro-call metadata parameters",
                ));
            }
            if !definition.key.modifier
                && (definition
                    .parameters
                    .iter()
                    .enumerate()
                    .any(|(index, parameter)| {
                        meta_type_contains_macro_call_metadata(parameter)
                            && (index != 0 || *parameter != MetaType::MacroCallMetadata)
                    })
                    || meta_type_contains_macro_call_metadata(&definition.result))
            {
                self.diagnostics.push(Diagnostic::new(
                    definition.declaration.syntax.span.clone(),
                    format!(
                        "macro `{}` may use `MacroCallMetadata` only as its first parameter",
                        definition.key.name
                    ),
                ));
            }
            match &definition.kind {
                MacroKind::CString
                    if definition.parameters != [MetaType::Expr]
                        || definition.result != MetaType::Expr =>
                {
                    self.diagnostics.push(Diagnostic::new(
                        definition.declaration.syntax.span.clone(),
                        "compiler-provided macro `c_string` must have signature `Expr -> Expr`",
                    ));
                }
                MacroKind::SourceLocation(primitive)
                    if definition.parameters != [MetaType::Product(Vec::new())]
                        || definition.result != MetaType::Expr =>
                {
                    self.diagnostics.push(Diagnostic::new(
                        definition.declaration.syntax.span.clone(),
                        format!(
                            "compiler-provided macro `{}` must have signature `() -> Expr`",
                            primitive.name()
                        ),
                    ));
                }
                MacroKind::SizedOpaque
                | MacroKind::RecursiveConstructor
                | MacroKind::SyntaxNode
                | MacroKind::TrackCaller
                    if definition.parameters != [MetaType::Item]
                        || definition.result != MetaType::Item
                        || definition.declaration.value.is_some() =>
                {
                    self.diagnostics.push(Diagnostic::new(
                        definition.declaration.syntax.span.clone(),
                        format!(
                            "compiler-provided modifier `@{}` must be bodyless with signature `Item -> Item`",
                            definition.key.name
                        ),
                    ));
                }
                MacroKind::Doc
                | MacroKind::Feature
                | MacroKind::NoPrelude
                | MacroKind::TrackCaller
                | MacroKind::SizedOpaque
                | MacroKind::RecursiveConstructor
                | MacroKind::SyntaxNode => {}
                MacroKind::User(_) if definition.declaration.value.is_none() => {
                    self.diagnostics.push(Diagnostic::new(
                        definition.declaration.syntax.span.clone(),
                        format!(
                            "macro `{}` requires a body; only compiler-provided macros may be bodyless",
                            definition.key.name
                        ),
                    ));
                }
                MacroKind::User(_) if definition.arity == 0 => {
                    self.diagnostics.push(Diagnostic::new(
                        definition.declaration.syntax.span.clone(),
                        format!(
                            "macro `{}` must accept at least one parameter",
                            definition.key.name
                        ),
                    ))
                }
                MacroKind::User(body) if directly_evaluates_resource(body, definition.arity) => {
                    self.diagnostics.push(Diagnostic::new(
                        body.syntax().span.clone(),
                        "resources are not available during compile-time macro evaluation",
                    ));
                }
                MacroKind::User(body) if obviously_not_syntax(body, definition.arity) => {
                    self.diagnostics.push(Diagnostic::new(
                        body.syntax().span.clone(),
                        format!("macro `{}` must return `Syntax`", definition.key.name),
                    ));
                }
                MacroKind::User(body)
                    if quote_result_type(&definition.result)
                        && quote_at_tail(body, definition.arity) =>
                {
                    self.diagnostics.push(Diagnostic::new(
                        body.syntax().span.clone(),
                        format!(
                            "macro `{}` declares result `{}`, but its body ends in `quote`, which always returns opaque `Syntax`; use `parse_quote` instead",
                            definition.key.name,
                            format_meta_type(&definition.result)
                        ),
                    ));
                }
                MacroKind::User(body)
                    if !valid_macro_parameter_patterns(body, definition.arity) =>
                {
                    self.diagnostics.push(Diagnostic::new(
                        body.syntax().span.clone(),
                        format!(
                            "macro `{}` parameters must match atomic syntax values",
                            definition.key.name
                        ),
                    ));
                }
                _ => {}
            }
        }
    }

    fn expand_item(&mut self, module: ModuleId, item: &mut Item, depth: usize) {
        if let Item::VisibilityMacroInvocation(invocation) = item {
            let invocation = invocation.clone();
            if let Some(expanded) =
                self.expand_macro_call_metadata_invocation(module, invocation, depth)
            {
                *item = expanded;
                self.expand_item(module, item, depth + 1);
            }
            return;
        }
        if let Item::VisibilitySplice(splice) = item {
            self.diagnostics.push(Diagnostic::new(
                splice.syntax.span.clone(),
                "visibility splices are only available while evaluating `quote`",
            ));
            return;
        }
        if let Item::ItemSplice(splice) = item {
            self.diagnostics.push(Diagnostic::new(
                splice.syntax.span.clone(),
                "item splices are only available while evaluating `quote`",
            ));
            return;
        }
        if let Item::Modified(modified) = item {
            let modified = modified.clone();
            if depth == 0 {
                self.root_invocation_span = Some(modified.syntax.span.clone());
            }
            match self.apply_modifier_chain(module, modified, depth) {
                Some(ModifierChainResult::Item(expanded)) => {
                    *item = expanded;
                    self.expand_item(module, item, depth + 1);
                }
                Some(ModifierChainResult::Items(items)) => {
                    self.emitted_items = Some(items);
                }
                None => {}
            }
            return;
        }
        if let Item::Expression(expression) = item {
            let expression = expression.clone();
            if self.expand_top_level_macro(module, item, expression, depth) {
                return;
            }
        }
        match item {
            Item::Binding(binding) if binding_is_compile_time_helper(binding) => {}
            item @ (Item::Binding(_)
            | Item::PatternBinding(_)
            | Item::Assignment(_)
            | Item::Return(_)
            | Item::Break(_)
            | Item::Continue(_)
            | Item::Expression(_)) => self.expand_block_item_contents(module, item, depth),
            // `Parse` implementations are compile-time code, like macro bodies:
            // they run as compiled macro code and are dropped after expansion.
            Item::TraitImplementation(implementation)
                if self.names_parse_trait(module, &implementation.trait_name)
                    || implementation.arguments.iter().any(type_contains_syntax) => {}
            Item::TraitImplementation(implementation) => {
                // An implementation of a trait with syntax in a member's
                // signature, such as `Lift`, is compile-time code too, so it
                // may quote. It is expanded here, as normal code is, so the
                // macros it calls are ready when a macro's closure reaches it.
                let compile_time = self.is_syntax_trait(module, &implementation.trait_name);
                self.compile_time_depth += usize::from(compile_time);
                for associated in &mut implementation.associated_types {
                    self.apply_member_modifiers(
                        &mut associated.modifiers,
                        &mut associated.docs,
                        MemberKind::Implementation,
                    );
                }
                for member in &mut implementation.members {
                    self.apply_member_modifiers(
                        &mut member.modifiers,
                        &mut member.docs,
                        MemberKind::Implementation,
                    );
                    member.value = self.expand_expression(module, member.value.clone(), depth);
                }
                self.compile_time_depth -= usize::from(compile_time);
            }
            Item::TraitDeclaration(declaration) => {
                for associated in &mut declaration.associated_types {
                    self.apply_member_modifiers(
                        &mut associated.modifiers,
                        &mut associated.docs,
                        MemberKind::TraitType,
                    );
                }
                for member in &mut declaration.members {
                    member.track_caller |= self.apply_member_modifiers(
                        &mut member.modifiers,
                        &mut member.docs,
                        MemberKind::TraitFunction,
                    );
                    if let Some(default) = member.default.take() {
                        member.default = Some(self.expand_expression(module, default, depth));
                    }
                }
            }
            Item::ExternBlock(block) => {
                for binding in &mut block.bindings {
                    self.apply_member_modifiers(
                        &mut binding.member_modifiers,
                        &mut binding.docs,
                        MemberKind::Other,
                    );
                }
            }
            Item::Submodule(submodule) if submodule.syntax.definition_module().is_some() => {
                let items = std::mem::take(&mut submodule.module.items);
                submodule.module.items = self.expand_generated_items(module, items, depth + 1);
            }
            Item::MacroDeclaration(_)
            | Item::Modified(_)
            | Item::VisibilityMacroInvocation(_)
            | Item::VisibilitySplice(_)
            | Item::ItemSplice(_)
            | Item::Submodule(_)
            | Item::UseDeclaration(_)
            | Item::TypeDeclaration(_) => {}
        }
    }

    /// Interprets the `@doc` and `@track_caller` modifiers written on a trait,
    /// implementation, or `extern` member: `@doc` text joins the member's
    /// `///` documentation, and the result reports `@track_caller`. The
    /// modifiers are consumed, so reapplying is a no-op.
    fn apply_member_modifiers(
        &mut self,
        modifiers: &mut Vec<staple_syntax::ModifierInvocation>,
        docs: &mut Vec<String>,
        kind: MemberKind,
    ) -> bool {
        let mut track_caller = false;
        for modifier in std::mem::take(modifiers) {
            let span = modifier.syntax.span.clone();
            if modifier.namespace.is_none() && modifier.name == "track_caller" {
                let message = match kind {
                    MemberKind::TraitFunction if modifier.argument.is_none() => {
                        track_caller = true;
                        continue;
                    }
                    MemberKind::TraitFunction => Some("`@track_caller` takes no argument"),
                    MemberKind::TraitType => {
                        Some("`@track_caller` may only modify a trait member function")
                    }
                    MemberKind::Implementation => Some(
                        "`@track_caller` belongs on the trait member; implementation members inherit it",
                    ),
                    MemberKind::Other => None,
                };
                if let Some(message) = message {
                    self.diagnostics.push(Diagnostic::new(span, message));
                    continue;
                }
            }
            if modifier.namespace.is_some() || modifier.name != "doc" {
                self.diagnostics.push(Diagnostic::new(
                    span,
                    match kind {
                        MemberKind::TraitFunction | MemberKind::TraitType => {
                            "only `@doc` and `@track_caller` may modify a trait member"
                        }
                        _ => "only `@doc` may modify a declaration member",
                    },
                ));
                continue;
            }
            let Some(argument) = modifier.argument else {
                self.diagnostics.push(Diagnostic::new(
                    span,
                    "`@doc` requires a parenthesized string literal",
                ));
                continue;
            };
            let Some(Expression::String(literal)) = argument.expression else {
                self.diagnostics.push(Diagnostic::new(
                    span,
                    "`@doc` requires a string literal argument",
                ));
                continue;
            };
            match staple_syntax::string_literal::decode(&literal.literal) {
                Ok(doc) => docs.push(doc),
                Err(message) => self.diagnostics.push(Diagnostic::new(span, message)),
            }
        }
        track_caller
    }

    fn expand_macro_call_metadata_invocation(
        &mut self,
        module: ModuleId,
        invocation: staple_syntax::VisibilityMacroInvocation,
        depth: usize,
    ) -> Option<Item> {
        if depth == 0 {
            self.root_invocation_span = Some(invocation.syntax.span.clone());
        }
        let (head, arguments) = flatten_call(&invocation.expression);
        let Some(keys) = self.resolve_macro(module, head) else {
            self.diagnostics.push(Diagnostic::new(
                invocation.syntax.span.clone(),
                "a modifier or visibility prefix must precede a macro whose first parameter is `MacroCallMetadata`",
            ));
            return None;
        };
        let selected = self.select_macro(
            &keys,
            &arguments,
            Some(&MacroCallMetadata {
                modifiers: invocation.modifiers.clone(),
                visibility: invocation.visibility.clone(),
            }),
            invocation.syntax.span.clone(),
        )?;
        self.record_invocation(head.syntax().id, &selected.definition);
        if let Some(entries) = &selected.definition.declaration.modifier_vocabulary {
            for prefix in &invocation.modifiers {
                if let Some(entry) = entries
                    .iter()
                    .find(|entry| prefix.namespace.is_none() && entry.name == prefix.name)
                {
                    let valid = match (&entry.argument, &prefix.argument) {
                        (None, None) => true,
                        (Some(ty), Some(argument)) => vocabulary_argument_meta(ty)
                            .is_some_and(|expected| modifier_argument_matches(&expected, argument)),
                        _ => false,
                    };
                    if !valid {
                        self.diagnostics.push(Diagnostic::new(
                            prefix.syntax.span.clone(),
                            format!(
                                "invalid argument for modifier `@{}` of macro `{}`",
                                prefix.name, selected.definition.key.name
                            ),
                        ));
                        return None;
                    }
                } else if self
                    .resolve_modifier(module, prefix)
                    .is_none_or(|keys| keys.is_empty())
                {
                    self.diagnostics.push(Diagnostic::new(
                        prefix.syntax.span.clone(),
                        format!(
                            "macro `{}` does not accept modifier `@{}`",
                            selected.definition.key.name, prefix.name
                        ),
                    ));
                    return None;
                }
            }
        }
        if depth >= MAX_EXPANSION_DEPTH {
            self.diagnostics.push(Diagnostic::new(
                invocation.syntax.span.clone(),
                "macro expansion exceeded the limit of 128 nested expansions",
            ));
            return None;
        };
        let definition = selected.definition;
        let consumed_count = selected.consumed;
        let key = definition.key.clone();
        self.expansion_stack.push(key.clone());
        let diagnostic_start = self.diagnostics.len();
        let result = self.invoke_macro(
            &definition,
            selected.arguments,
            invocation.syntax.span.clone(),
        );
        let Some(result) = result else {
            self.expansion_stack.pop();
            if self.diagnostics.len() > diagnostic_start {
                if self.suppress_expansion_trailer {
                    self.suppress_expansion_trailer = false;
                } else {
                    self.diagnostics.push(Diagnostic::new(
                        invocation.syntax.span,
                        format!("while expanding macro `{}`", key.name),
                    ));
                }
            }
            return None;
        };
        let result = match result {
            SyntaxValue::Items(items) => {
                if arguments[consumed_count..].is_empty() {
                    self.emitted_items = Some(items);
                } else {
                    self.diagnostics.push(Diagnostic::new(
                        invocation.syntax.span.clone(),
                        format!(
                            "item-producing macro `{}` cannot have excess arguments",
                            key.name
                        ),
                    ));
                }
                None
            }
            SyntaxValue::Item(item) => {
                if arguments[consumed_count..].is_empty() {
                    Some(*item)
                } else {
                    self.diagnostics.push(Diagnostic::new(
                        invocation.syntax.span.clone(),
                        format!(
                            "item-producing macro `{}` cannot have excess arguments",
                            key.name
                        ),
                    ));
                    None
                }
            }
            syntax if syntax.to_expression().is_some() => {
                if definition.result == MetaType::Item {
                    self.diagnostics.push(Diagnostic::new(
                        invocation.syntax.span.clone(),
                        format!(
                            "macro `{}` declared `Item` but returned expression syntax",
                            key.name
                        ),
                    ));
                    None
                } else {
                    let mut expression = syntax.into_expression().unwrap();
                    for argument in &arguments[consumed_count..] {
                        let mut syntax = expression.syntax().clone();
                        syntax.id = self.fresh_id();
                        expression = Expression::Call(staple_syntax::CallExpression {
                            spread: false,
                            syntax,
                            callee: Box::new(expression),
                            argument: Box::new((*argument).clone()),
                        });
                    }
                    Some(Item::Expression(expression))
                }
            }
            syntax => {
                self.diagnostics.push(Diagnostic::new(
                    invocation.syntax.span.clone(),
                    format!(
                        "macro `{}` produces {} syntax, which cannot replace a top-level item",
                        key.name,
                        syntax_category(&syntax)
                    ),
                ));
                None
            }
        };
        self.expansion_stack.pop();
        result
    }

    /// Resolves the documentation text carried by a single `@doc`/`///`
    /// modifier invocation, recording the invocation when it names the
    /// explicit `@doc(...)` modifier.
    fn resolve_doc_modifier_text(
        &mut self,
        module: ModuleId,
        invocation: &staple_syntax::ModifierInvocation,
    ) -> Option<String> {
        if invocation.argument.is_some() {
            let (definition, _) = self.select_modifier(module, invocation)?;
            self.record_invocation(invocation.syntax.id, &definition);
        }
        if let Some(doc) = invocation.doc.clone() {
            return Some(doc);
        }
        let Some(argument) = invocation.argument.as_ref() else {
            self.diagnostics.push(Diagnostic::new(
                invocation.syntax.span.clone(),
                "`@doc` requires a parenthesized string literal",
            ));
            return None;
        };
        let Some(Expression::String(literal)) = argument.expression.as_ref() else {
            self.diagnostics.push(Diagnostic::new(
                invocation.syntax.span.clone(),
                "`@doc` requires a string literal argument",
            ));
            return None;
        };
        match staple_syntax::string_literal::decode(&literal.literal) {
            Ok(doc) => Some(doc),
            Err(message) => {
                self.diagnostics
                    .push(Diagnostic::new(invocation.syntax.span.clone(), message));
                None
            }
        }
    }

    fn apply_modifier_chain(
        &mut self,
        module: ModuleId,
        mut modified: staple_syntax::ModifiedItem,
        depth: usize,
    ) -> Option<ModifierChainResult> {
        let Some(invocation) = modified.modifiers.first().cloned() else {
            self.diagnostics.push(Diagnostic::new(
                modified.syntax.span,
                "modified items must contain at least one modifier",
            ));
            return None;
        };
        modified.modifiers.remove(0);
        let mut current = if modified.modifiers.is_empty() {
            *modified.item
        } else {
            Item::Modified(modified)
        };
        if let Item::VisibilityMacroInvocation(generated) = current {
            current = self.expand_macro_call_metadata_invocation(module, generated, depth + 1)?;
        }
        if !modifier_target_supported(&current)
            && !(invocation.namespace.is_none()
                && matches!(invocation.name.as_str(), "doc" | "no_prelude"))
        {
            self.diagnostics.push(Diagnostic::new(
                invocation.syntax.span.clone(),
                "modifier macros may only be applied to `let`, `def`, `type`, `extern`, `trait`, or `impl` items",
            ));
            return None;
        }
        if depth >= MAX_EXPANSION_DEPTH {
            self.diagnostics.push(Diagnostic::new(
                invocation.syntax.span.clone(),
                "macro expansion exceeded the limit of 128 nested expansions",
            ));
            return None;
        }
        if invocation.namespace.is_none() && invocation.name == "no_prelude" {
            let (definition, _) = self.select_modifier(module, &invocation)?;
            self.record_invocation(invocation.syntax.id, &definition);
            if invocation.argument.is_some() {
                self.diagnostics.push(Diagnostic::new(
                    invocation.syntax.span,
                    "`@no_prelude` does not accept an argument",
                ));
                return None;
            }
            if !matches!(&current, Item::Submodule(value) if value.name.is_empty()) {
                self.diagnostics.push(Diagnostic::new(
                    invocation.syntax.span,
                    "`@no_prelude` may only modify the current module declaration",
                ));
                return None;
            }
            return Some(ModifierChainResult::Item(current));
        }
        if invocation.namespace.is_none() && invocation.name == "doc" {
            // A run of leading `@doc`/`///` modifiers describes one declaration
            // and must be attached in source order. `apply_modifier_chain`
            // processes the outermost (topmost) modifier first and `attach_doc`
            // inserts at the front, so handling the run one modifier per pass
            // would reverse it. Peel the whole run out of the still-unprocessed
            // modifier list and attach it in a single step instead.
            let mut doc_invocations = vec![invocation];
            if let Item::Modified(rest) = &mut current {
                while rest
                    .modifiers
                    .first()
                    .is_some_and(|next| next.namespace.is_none() && next.name == "doc")
                {
                    doc_invocations.push(rest.modifiers.remove(0));
                }
            }
            current = match current {
                Item::Modified(rest) if rest.modifiers.is_empty() => *rest.item,
                other => other,
            };
            let mut docs = Vec::with_capacity(doc_invocations.len());
            for doc_invocation in &doc_invocations {
                docs.push(self.resolve_doc_modifier_text(module, doc_invocation)?);
            }
            for doc in docs.into_iter().rev() {
                if !attach_doc(&mut current, doc) {
                    self.diagnostics.push(Diagnostic::new(
                        doc_invocations[0].syntax.span.clone(),
                        "`@doc` may only modify a named declaration",
                    ));
                    return None;
                }
            }
            return Some(ModifierChainResult::Item(current));
        }
        if invocation.namespace.is_none() && invocation.name == "feature" {
            let (definition, _) = self.select_modifier(module, &invocation)?;
            self.record_invocation(invocation.syntax.id, &definition);
            let Some(argument) = invocation.argument.as_ref() else {
                self.diagnostics.push(Diagnostic::new(
                    invocation.syntax.span,
                    "`@feature` requires a parenthesized string literal",
                ));
                return None;
            };
            let Some(Expression::String(literal)) = argument.expression.as_ref() else {
                self.diagnostics.push(Diagnostic::new(
                    invocation.syntax.span,
                    "`@feature` requires a string literal argument",
                ));
                return None;
            };
            let feature = match staple_syntax::string_literal::decode(&literal.literal) {
                Ok(feature) => feature,
                Err(message) => {
                    self.diagnostics
                        .push(Diagnostic::new(invocation.syntax.span, message));
                    return None;
                }
            };
            let Some(package) = self.module_packages[module.0] else {
                self.diagnostics.push(Diagnostic::new(
                    invocation.syntax.span,
                    "`@feature` requires a package manifest",
                ));
                return None;
            };
            if !self
                .declared_features
                .get(&package)
                .is_some_and(|features| features.contains(&feature))
            {
                self.diagnostics.push(Diagnostic::new(
                    invocation.syntax.span,
                    format!("package does not declare feature `{feature}`"),
                ));
                return None;
            }
            return if self
                .active_features
                .get(&package)
                .is_some_and(|features| features.contains(&feature))
            {
                Some(ModifierChainResult::Item(current))
            } else {
                Some(ModifierChainResult::Items(Vec::new()))
            };
        }
        let (definition, argument) = self.select_modifier(module, &invocation)?;
        self.record_invocation(invocation.syntax.id, &definition);
        if matches!(definition.kind, MacroKind::RecursiveConstructor) {
            let Some(declaration) = modified_type_declaration_mut(&mut current) else {
                self.diagnostics.push(Diagnostic::new(
                    invocation.syntax.span,
                    "`@recursive_constructor` may only modify a type declaration",
                ));
                return None;
            };
            declaration.recursive_constructor = true;
            return Some(ModifierChainResult::Item(current));
        }
        if matches!(definition.kind, MacroKind::SyntaxNode) {
            let Some(declaration) = modified_type_declaration_mut(&mut current) else {
                self.diagnostics.push(Diagnostic::new(
                    invocation.syntax.span,
                    "`@syntax_node` may only modify a type declaration",
                ));
                return None;
            };
            declaration.syntax_node = true;
            declaration.recursive_constructor = true;
            return Some(ModifierChainResult::Item(current));
        }
        if matches!(definition.kind, MacroKind::TrackCaller) {
            let message = "`@track_caller` may only modify a `def` whose value is a function";
            if argument.is_some() {
                self.diagnostics.push(Diagnostic::new(
                    invocation.syntax.span,
                    "`@track_caller` takes no argument",
                ));
                return None;
            }
            let Some(binding) = modified_binding_mut(&mut current) else {
                self.diagnostics
                    .push(Diagnostic::new(invocation.syntax.span, message));
                return None;
            };
            if binding.kind != staple_syntax::BindingKind::Def
                || !matches!(binding.value, Some(Expression::Function(_)))
            {
                self.diagnostics
                    .push(Diagnostic::new(invocation.syntax.span, message));
                return None;
            }
            binding.track_caller = true;
            return Some(ModifierChainResult::Item(current));
        }
        if matches!(definition.kind, MacroKind::SizedOpaque) {
            let Some(declaration) = modified_type_declaration_mut(&mut current) else {
                self.diagnostics.push(Diagnostic::new(
                    invocation.syntax.span,
                    "`@sized_opaque` may only modify an opaque type declaration",
                ));
                return None;
            };
            if declaration.kind() != staple_syntax::TypeDeclarationKind::Opaque {
                self.diagnostics.push(Diagnostic::new(
                    invocation.syntax.span,
                    "`@sized_opaque` may only modify an opaque type declaration",
                ));
                return None;
            }
            declaration.sized_opaque = true;
            return Some(ModifierChainResult::Item(current));
        }
        let key = definition.key.clone();
        // Re-entering a modifier is recursion unless the invocation was already
        // pending on the input of every active application of that modifier,
        // which is the case for repeated prefixes such as `@x @x def ...` that
        // the outer application merely passed through. A modifier that emits
        // a new invocation of itself is always reported.
        let recursive = self.modifier_frames.iter().any(|(active, pending)| {
            *active == key && !pending.iter().any(|pending| pending.is(&invocation.syntax))
        });
        if recursive {
            self.diagnostics.push(Diagnostic::new(
                invocation.syntax.span.clone(),
                format!("recursive modifier macro expansion of `@{}`", key.name),
            ));
            return None;
        }
        let pending = match &current {
            Item::Modified(pending) => pending
                .modifiers
                .iter()
                .map(|modifier| PendingModifier::new(&modifier.syntax))
                .collect(),
            _ => Vec::new(),
        };
        self.expansion_stack.push(key.clone());
        self.modifier_frames.push((key.clone(), pending));
        let diagnostic_start = self.diagnostics.len();
        let result = self.invoke_modifier(
            module,
            &definition,
            argument,
            current,
            invocation.syntax.span.clone(),
        );
        let Some(items) = result else {
            self.expansion_stack.pop();
            self.modifier_frames.pop();
            if self.diagnostics.len() > diagnostic_start {
                if self.suppress_expansion_trailer {
                    self.suppress_expansion_trailer = false;
                } else {
                    self.diagnostics.push(Diagnostic::new(
                        invocation.syntax.span.clone(),
                        format!("while expanding modifier macro `@{}`", key.name),
                    ));
                }
            }
            return None;
        };
        let mut expanded = Vec::new();
        for item in items {
            if let Item::Modified(nested) = item {
                match self.apply_modifier_chain(module, nested, depth + 1) {
                    Some(ModifierChainResult::Item(item)) => expanded.push(item),
                    Some(ModifierChainResult::Items(items)) => expanded.extend(items),
                    None => {
                        self.expansion_stack.pop();
                        self.modifier_frames.pop();
                        return None;
                    }
                }
            } else {
                expanded.push(item);
            }
        }
        self.expansion_stack.pop();
        self.modifier_frames.pop();
        match expanded.as_slice() {
            [item] => Some(ModifierChainResult::Item(item.clone())),
            _ => Some(ModifierChainResult::Items(expanded)),
        }
    }

    fn resolve_modifier(
        &self,
        module: ModuleId,
        invocation: &ModifierInvocation,
    ) -> Option<Vec<MacroKey>> {
        let context = invocation
            .syntax
            .definition_module()
            .map(ModuleId)
            .unwrap_or(module);
        match &invocation.namespace {
            None => self.scopes[context.0]
                .modifiers
                .get(&invocation.name)
                .cloned(),
            Some(namespace) => {
                let target = self.scopes[context.0].namespaces.get(namespace)?;
                self.scopes[target.0]
                    .modifiers
                    .get(&invocation.name)
                    .map(|keys| {
                        keys.iter()
                            .filter(|key| {
                                let definition = &self.definitions[*key];
                                definition.declaration.visibility == Visibility::Public
                                    || (definition.declaration.visibility == Visibility::Package
                                        && self.module_packages[context.0]
                                            .zip(self.module_packages[definition.key.module.0])
                                            .is_some_and(|(caller, owner)| caller == owner))
                            })
                            .cloned()
                            .collect()
                    })
            }
        }
    }

    fn select_modifier(
        &mut self,
        module: ModuleId,
        invocation: &ModifierInvocation,
    ) -> Option<(MacroDefinition, Option<MatchedModifierArgument>)> {
        let Some(keys) = self.resolve_modifier(module, invocation) else {
            let context = invocation
                .syntax
                .definition_module()
                .map(ModuleId)
                .unwrap_or(module);
            let normal_exists = invocation.namespace.is_none()
                && self.scopes[context.0].macros.contains_key(&invocation.name);
            self.diagnostics.push(Diagnostic::new(
                invocation.syntax.span.clone(),
                if normal_exists {
                    format!(
                        "macro `{}` is function-style and cannot be used as modifier `@{}`",
                        invocation.name, invocation.name
                    )
                } else {
                    format!("unknown modifier macro `@{}`", invocation.name)
                },
            ));
            return None;
        };
        let definitions = keys
            .iter()
            .filter_map(|key| self.definitions.get(key).cloned())
            .collect::<Vec<_>>();
        let matching = definitions
            .iter()
            .filter(
                |definition| match (&invocation.argument, definition.parameters.as_slice()) {
                    (None, [MetaType::Item]) => true,
                    (Some(argument), [leading, MetaType::Item]) => {
                        modifier_argument_meta_type(leading)
                            .is_some_and(|expected| modifier_argument_matches(expected, argument))
                    }
                    _ => false,
                },
            )
            .cloned()
            .collect::<Vec<_>>();
        if matching.is_empty() {
            let expects_argument = definitions
                .iter()
                .any(|definition| definition.parameters.len() == 2);
            let accepts_no_argument = definitions
                .iter()
                .any(|definition| definition.parameters == [MetaType::Item]);
            let message = match (&invocation.argument, expects_argument, accepts_no_argument) {
                (None, true, false) => format!(
                    "modifier macro `@{}` requires a parenthesized argument",
                    invocation.name
                ),
                (Some(_), false, true) => format!(
                    "modifier macro `@{}` does not accept an argument",
                    invocation.name
                ),
                _ => format!(
                    "no overload of modifier macro `@{}` matches this invocation",
                    invocation.name
                ),
            };
            self.diagnostics
                .push(Diagnostic::new(invocation.syntax.span.clone(), message));
            return None;
        }
        let undominated = matching
            .iter()
            .filter(|candidate| {
                !matching.iter().any(|other| {
                    other.key != candidate.key
                        && signature_more_specific(&other.parameters, &candidate.parameters)
                })
            })
            .cloned()
            .collect::<Vec<_>>();
        let [definition] = undominated.as_slice() else {
            self.diagnostics.push(Diagnostic::new(
                invocation.syntax.span.clone(),
                format!(
                    "ambiguous invocation of modifier macro `@{}`",
                    invocation.name
                ),
            ));
            return None;
        };
        let argument = match (&invocation.argument, definition.parameters.as_slice()) {
            (Some(argument), [leading, MetaType::Item]) => {
                let expected = modifier_argument_meta_type(leading)
                    .expect("selected modifier signature must match its invocation");
                let tree = arg_trees::modifier_argument_tree(expected, argument);
                // An argument that doesn't parse as the parameter's category
                // fails the call.
                self.modifier_argument_value(expected, argument)?;
                Some(MatchedModifierArgument { tree })
            }
            (None, [MetaType::Item]) => None,
            _ => unreachable!("selected modifier signature must match its invocation"),
        };
        Some((definition.clone(), argument))
    }

    fn modifier_argument_value(
        &mut self,
        expected: &MetaType,
        argument: &ModifierArgument,
    ) -> Option<MatchedValue> {
        parse_modifier_argument_value(expected, argument, &mut self.next_syntax_id)
    }

    fn invoke_modifier(
        &mut self,
        module: ModuleId,
        definition: &MacroDefinition,
        argument: Option<MatchedModifierArgument>,
        item: Item,
        call_span: Span,
    ) -> Option<Vec<Item>> {
        self.record_invoked(definition);
        let refreshed = match self.ensure_ready(definition, &call_span) {
            Ok(true) => self.definitions.get(&definition.key).cloned(),
            Ok(false) => None,
            Err(()) => return None,
        };
        let definition = refreshed.as_ref().unwrap_or(definition);
        let trees = match &argument {
            Some(MatchedModifierArgument { tree: None, .. }) => None,
            argument => compiled_call::modifier_arguments(
                argument.as_ref().and_then(|argument| argument.tree.clone()),
                &item,
            ),
        };
        self.record_modifier_call(definition, trees.clone(), &call_span);
        self.invocation_spans.push(call_span.clone());
        self.running_macros.push(definition.declaration.syntax.id);
        let compiled = if definition.is_template {
            None
        } else {
            trees
                .clone()
                .and_then(|arguments| self.call_compiled(definition, arguments, &call_span))
        };
        let result = match compiled {
            Some(value) => value.and_then(|value| self.modifier_items(module, definition, MatchedValue::Syntax(value))),
            None => self.invoke_modifier_inner(module, definition, trees, item, call_span),
        };
        self.running_macros.pop();
        self.invocation_spans.pop();
        result
    }

    /// Reports a call of a macro with a body that compiled code didn't make,
    /// which nothing else runs.
    fn report_uncompiled_call(&mut self, definition: &MacroDefinition, call_span: &Span) {
        self.diagnostics.push(Diagnostic::new(
            call_span.clone(),
            format!(
                "internal error: macro `{}` could not be run as compiled code",
                definition.key.name
            ),
        ));
    }

    fn invoke_modifier_inner(
        &mut self,
        module: ModuleId,
        definition: &MacroDefinition,
        trees: Option<Vec<ArgTree>>,
        item: Item,
        call_span: Span,
    ) -> Option<Vec<Item>> {
        let instantiated = if definition.is_template {
            trees.and_then(|trees| {
                self.instantiate_template(definition, &definition.parameters, trees, Some(&item))
            })
        } else {
            None
        };
        match instantiated {
            Some(value) => self.modifier_items(module, definition, MatchedValue::Syntax(value?)),
            None => {
                self.report_uncompiled_call(definition, &call_span);
                None
            }
        }
    }

    /// The items a modifier's result becomes in place of the item it
    /// modified.
    pub(super) fn modifier_items(
        &mut self,
        module: ModuleId,
        definition: &MacroDefinition,
        value: MatchedValue,
    ) -> Option<Vec<Item>> {
        match value {
            MatchedValue::Syntax(SyntaxValue::Item(item)) => Some(vec![*item]),
            MatchedValue::Syntax(SyntaxValue::Items(items)) => Some(items),
            MatchedValue::Sequence(values) if matches!(&definition.result, MetaType::Sequence(element) if **element == MetaType::Item) => {
                values
                    .into_iter()
                    .map(|value| match value {
                        MatchedValue::Syntax(SyntaxValue::Item(item)) => Some(*item),
                        _ => None,
                    })
                    .collect::<Option<Vec<_>>>()
            }
            MatchedValue::Syntax(SyntaxValue::Raw(raw)) => {
                let mut items = match staple_syntax::parse_item_list_fragment(
                    &raw,
                    &mut self.next_syntax_id,
                ) {
                    Ok(items) => items,
                    Err(error) => {
                        self.diagnostics.push(Diagnostic::new(
                            definition.declaration.syntax.span.clone(),
                            format!("modifier macro `@{}` produced a syntax fragment that is not valid in item position: {}", definition.key.name, error.message),
                        ));
                        return None;
                    }
                };
                let mark = self.next_mark;
                self.next_mark += 1;
                for generated in &mut items {
                    alpha_rename_item(generated, &Marks::All(mark));
                    freshen_item(self, generated, module, mark);
                }
                Some(items)
            }
            MatchedValue::Syntax(syntax) => {
                self.diagnostics.push(Diagnostic::new(
                    definition.declaration.syntax.span.clone(),
                    format!(
                        "modifier macro `@{}` must return `Item`, `Sequence<Item>`, or `Syntax`, but returned {} syntax",
                        definition.key.name,
                        syntax_category(&syntax)
                    ),
                ));
                None
            }
            _ => {
                self.diagnostics.push(Diagnostic::new(
                    definition.declaration.syntax.span.clone(),
                    format!(
                        "modifier macro `@{}` did not return `Item`, `Sequence<Item>`, or `Syntax`",
                        definition.key.name
                    ),
                ));
                None
            }
        }
    }

    /// Where a call of the macro `key` reports. A macro that expands to a
    /// call of itself, through any of its overloads, as `if` does for an
    /// `else if` chain, reports that call where the call that produced it
    /// does.
    fn call_span(&self, key: &MacroKey, head: &Expression, expression: &Expression) -> Span {
        match self.active_calls.last() {
            Some((active, span))
                if active.module == key.module
                    && active.name == key.name
                    && written_in(head.syntax()) == Some(key.module.0) =>
            {
                span.clone()
            }
            _ => expression.syntax().span.clone(),
        }
    }

    fn expand_top_level_macro(
        &mut self,
        module: ModuleId,
        item: &mut Item,
        expression: Expression,
        depth: usize,
    ) -> bool {
        let (head, arguments) = flatten_call(&expression);
        let Some(keys) = self.resolve_macro(module, head) else {
            return false;
        };
        let Some(selected) =
            self.select_macro(&keys, &arguments, None, expression.syntax().span.clone())
        else {
            return true;
        };
        self.record_invocation(head.syntax().id, &selected.definition);
        let definition = selected.definition;
        let consumed_count = selected.consumed;
        if !matches!(
            definition.result,
            MetaType::Syntax | MetaType::SyntaxNode | MetaType::Item | MetaType::Sequence(_)
        ) {
            return false;
        }
        if depth >= MAX_EXPANSION_DEPTH {
            self.diagnostics.push(Diagnostic::new(
                expression.syntax().span.clone(),
                "macro expansion exceeded the limit of 128 nested expansions",
            ));
            return true;
        }
        let key = definition.key.clone();
        if depth == 0 {
            self.root_invocation_span = Some(expression.syntax().span.clone());
        }
        let call_span = self.call_span(&key, head, &expression);
        self.expansion_stack.push(key.clone());
        self.active_calls.push((key.clone(), call_span.clone()));
        let diagnostic_start = self.diagnostics.len();
        let result = self.invoke_macro(
            &definition,
            selected.arguments,
            call_span.clone(),
        );
        let Some(result) = result else {
            self.expansion_stack.pop();
            self.active_calls.pop();
            if self.diagnostics.len() > diagnostic_start {
                if self.suppress_expansion_trailer {
                    self.suppress_expansion_trailer = false;
                } else {
                    self.diagnostics.push(Diagnostic::new(
                        call_span.clone(),
                        format!("while expanding macro `{}`", key.name),
                    ));
                }
            }
            return true;
        };

        match result {
            SyntaxValue::Raw(raw) => {
                let parsed =
                    staple_syntax::parse_item_list_fragment(&raw, &mut self.next_syntax_id);
                let Ok(mut items) = parsed else {
                    self.diagnostics.push(Diagnostic::new(
                        call_span.clone(),
                        format!(
                            "macro `{}` produced a syntax fragment that is not valid in item position",
                            key.name
                        ),
                    ));
                    self.expansion_stack.pop();
                    self.active_calls.pop();
                    return true;
                };
                let mark = self.next_mark;
                self.next_mark += 1;
                for generated in &mut items {
                    alpha_rename_item(generated, &Marks::All(mark));
                    freshen_item(self, generated, module, mark);
                }
                if items.len() == 1 {
                    let mut generated = items.remove(0);
                    if !arguments[consumed_count..].is_empty() {
                        let Item::Expression(result) = &generated else {
                            self.diagnostics.push(Diagnostic::new(
                                call_span.clone(),
                                format!(
                                    "item-producing macro `{}` cannot have excess arguments",
                                    key.name
                                ),
                            ));
                            self.expansion_stack.pop();
                            self.active_calls.pop();
                            return true;
                        };
                        let mut result = result.clone();
                        for argument in &arguments[consumed_count..] {
                            let mut syntax = result.syntax().clone();
                            syntax.id = self.fresh_id();
                            result = Expression::Call(staple_syntax::CallExpression {
                                spread: false,
                                syntax,
                                callee: Box::new(result),
                                argument: Box::new((*argument).clone()),
                            });
                        }
                        generated = Item::Expression(result);
                    }
                    *item = generated;
                    self.expand_item(module, item, depth + 1);
                } else if !arguments[consumed_count..].is_empty() {
                    self.diagnostics.push(Diagnostic::new(
                        call_span.clone(),
                        format!(
                            "item-producing macro `{}` cannot have excess arguments",
                            key.name
                        ),
                    ));
                } else {
                    self.emitted_items = Some(items);
                }
            }
            SyntaxValue::Items(items) => {
                if !arguments[consumed_count..].is_empty() {
                    self.diagnostics.push(Diagnostic::new(
                        call_span.clone(),
                        format!(
                            "item-producing macro `{}` cannot have excess arguments",
                            key.name
                        ),
                    ));
                } else {
                    self.emitted_items = Some(items);
                }
            }
            SyntaxValue::Item(generated) => {
                if !arguments[consumed_count..].is_empty() {
                    self.diagnostics.push(Diagnostic::new(
                        call_span.clone(),
                        format!(
                            "item-producing macro `{}` cannot have excess arguments",
                            key.name
                        ),
                    ));
                } else {
                    *item = *generated;
                    self.expand_item(module, item, depth + 1);
                }
            }
            syntax if syntax.to_expression().is_some() => {
                if definition.result == MetaType::Item {
                    self.diagnostics.push(Diagnostic::new(
                        call_span.clone(),
                        format!(
                            "macro `{}` declared `Item` but returned expression syntax",
                            key.name
                        ),
                    ));
                } else {
                    let mut result = syntax.into_expression().unwrap();
                    for argument in &arguments[consumed_count..] {
                        let mut syntax = result.syntax().clone();
                        syntax.id = self.fresh_id();
                        result = Expression::Call(staple_syntax::CallExpression {
                            spread: false,
                            syntax,
                            callee: Box::new(result),
                            argument: Box::new((*argument).clone()),
                        });
                    }
                    result = self.expand_expression(module, result, depth + 1);
                    *item = Item::Expression(result);
                }
            }
            syntax => self.diagnostics.push(Diagnostic::new(
                call_span.clone(),
                format!(
                    "macro `{}` produces {} syntax, which cannot replace a top-level item",
                    key.name,
                    syntax_category(&syntax)
                ),
            )),
        }
        self.expansion_stack.pop();
        self.active_calls.pop();
        true
    }

    fn expand_block_item_contents(&mut self, module: ModuleId, item: &mut Item, depth: usize) {
        match item {
            Item::Binding(binding) => {
                if let Some(value) = binding.value.take() {
                    binding.value = Some(self.expand_expression(module, value, depth));
                }
                if binding.kind == BindingKind::Const {
                    if self.computes_constant(binding) {
                        self.fold_constant(module, binding);
                    } else if binding.value.is_some() {
                        self.fold_block_constant(module, binding);
                    }
                }
            }
            Item::PatternBinding(binding) => {
                binding.value = self.expand_expression(module, binding.value.clone(), depth);
            }
            Item::Assignment(assignment) => {
                assignment.target =
                    self.expand_expression(module, assignment.target.clone(), depth);
                assignment.value = self.expand_expression(module, assignment.value.clone(), depth);
            }
            Item::Return(return_) => {
                return_.value = self.expand_expression(module, return_.value.clone(), depth);
            }
            Item::Break(break_) => {
                if let Some(value) = break_.value.take() {
                    break_.value = Some(self.expand_expression(module, value, depth));
                }
            }
            Item::Continue(_) => {}
            Item::Expression(expression) => {
                *expression = self.expand_expression(module, expression.clone(), depth);
            }
            // A block-scoped `mod` is its own flat `SourceModule`, expanded
            // independently when the top-level driver reaches it — mirrors
            // the `Item::Submodule(_) => {}` catch-all in `expand_block_item`.
            Item::Submodule(_) => {}
            // Types carry no runtime macro calls to expand — mirrors the
            // `Item::TypeDeclaration(_) => {}` catch-all in `expand_block_item`.
            Item::TypeDeclaration(_) => {}
            // A use declaration's path carries no runtime macro calls either
            // — mirrors `Item::UseDeclaration(_) => {}` in `expand_block_item`.
            Item::UseDeclaration(_) => {}
            _ => unreachable!("unsupported item reached item expansion"),
        }
    }

    /// Puts what the expanded block item `item` binds in the innermost local
    /// scope: a folded `const` with its binding, anything else by name.
    fn bind_local_item(&mut self, item: &Item) {
        let names = match item {
            Item::Binding(binding) => {
                let folded = binding.kind == BindingKind::Const
                    && self.constant_values.contains_key(&binding.syntax.id);
                vec![(binding.name.clone(), folded.then_some(binding.syntax.id))]
            }
            Item::PatternBinding(binding) => pattern_names(&binding.pattern),
            _ => Vec::new(),
        };
        if let Some(frame) = self.local_scopes.last_mut() {
            frame.extend(names);
        }
    }

    fn expand_block(&mut self, module: ModuleId, block: &mut BlockExpression, depth: usize) {
        // Only the block's own submodules and imports change the scope, and
        // nested blocks restore theirs, so most blocks need no snapshot.
        let outer = block
            .items
            .iter()
            .any(|item| matches!(item, Item::Submodule(_) | Item::UseDeclaration(_)))
            .then(|| self.scopes[module.0].clone());
        for item in &block.items {
            match item {
                Item::Submodule(submodule) => {
                    if let Some(child) = self.child_modules.get(&submodule.syntax.id).copied() {
                        self.scopes[module.0]
                            .namespaces
                            .insert(submodule.name.clone(), child);
                    }
                }
                Item::UseDeclaration(declaration) => {
                    self.install_block_import(module, declaration);
                }
                _ => {}
            }
        }
        // A local `def` or `const` is in scope before its position, as name
        // resolution hoists it, but a `const` has no value to read until it
        // has folded.
        let hoisted = block
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Binding(binding)
                    if matches!(binding.kind, BindingKind::Def | BindingKind::Const) =>
                {
                    Some((binding.name.clone(), None))
                }
                _ => None,
            })
            .collect();
        self.local_scopes.push(hoisted);
        let mut expanded = Vec::new();
        for item in std::mem::take(&mut block.items) {
            let items = self.expand_block_item(module, item, depth);
            for item in &items {
                self.bind_local_item(item);
            }
            expanded.extend(items);
        }
        self.local_scopes.pop();
        block.items = expanded;
        if let Some(outer) = outer {
            self.scopes[module.0] = outer;
        }
    }

    fn expand_block_item(&mut self, module: ModuleId, item: Item, depth: usize) -> Vec<Item> {
        let generated = if let Item::Modified(modified) = item {
            if depth == 0 {
                self.root_invocation_span = Some(modified.syntax.span.clone());
            }
            match self.apply_modifier_chain(module, modified, depth) {
                Some(ModifierChainResult::Item(item)) => vec![item],
                Some(ModifierChainResult::Items(items)) => items,
                None => return Vec::new(),
            }
        } else {
            vec![item]
        };

        let mut expanded = Vec::new();
        for generated_item in generated {
            if matches!(generated_item, Item::Modified(_)) {
                expanded.extend(self.expand_block_item(module, generated_item, depth + 1));
                continue;
            }
            if !block_item_supported(&generated_item) {
                self.diagnostics.push(Diagnostic::new(
                    item_syntax(&generated_item).span.clone(),
                    "item is not supported in a block expression",
                ));
                continue;
            }
            let mut generated_item = generated_item;
            if let Item::Submodule(submodule) = &mut generated_item
                && submodule.syntax.definition_module().is_some()
            {
                let items = std::mem::take(&mut submodule.module.items);
                submodule.module.items = self.expand_generated_items(module, items, depth + 1);
            }
            self.expand_block_item_contents(module, &mut generated_item, depth + 1);
            expanded.push(generated_item);
        }
        expanded
    }

    fn install_block_import(&mut self, module: ModuleId, use_: &UseDeclaration) {
        let Some(imported) = self.imported_modules.get(&use_.syntax.id).copied() else {
            return;
        };
        let imported_scope = self.scopes[imported.0].clone();
        let mut cursor = module;
        let mut include_private = false;
        while let Some(parent) = self.parent_modules[cursor.0] {
            if parent == imported {
                include_private = true;
                break;
            }
            cursor = parent;
        }
        let visible_keys = |keys: &[MacroKey]| {
            keys.iter()
                .filter(|key| {
                    include_private
                        || self.definitions[key].declaration.visibility == Visibility::Public
                })
                .cloned()
                .collect::<Vec<_>>()
        };
        let install = |item: &str, alias: &str, scope: &mut ModuleScope| {
            if let Some(keys) = imported_scope.macros.get(item) {
                let keys = visible_keys(keys);
                if !keys.is_empty() {
                    scope.macros.entry(alias.to_owned()).or_insert(keys);
                }
            }
            if let Some(keys) = imported_scope.modifiers.get(item) {
                let keys = visible_keys(keys);
                if !keys.is_empty() {
                    scope.modifiers.entry(alias.to_owned()).or_insert(keys);
                }
            }
            if let Some(helper) = imported_scope.helpers.get(item)
                && (include_private || helper.binding.visibility == Visibility::Public)
            {
                scope
                    .helpers
                    .entry(alias.to_owned())
                    .or_insert_with(|| helper.clone());
            }
        };
        let use_kind = self.use_kind(use_);
        let scope = &mut self.scopes[module.0];
        match use_kind {
            UseKind::Dotted => {}
            UseKind::Namespace => {
                if let Some(name) = use_.path.last() {
                    scope.namespaces.insert(name.clone(), imported);
                }
            }
            UseKind::Glob => {
                for name in imported_scope
                    .macros
                    .keys()
                    .chain(imported_scope.modifiers.keys())
                {
                    install(&name, &name, scope);
                }
                for name in imported_scope.helpers.keys() {
                    install(name, name, scope);
                }
            }
            UseKind::Selected(names) => {
                for import in names {
                    install(&import.name, import.alias(), scope);
                }
            }
            UseKind::Renamed { item, alias } => install(&item, &alias, scope),
        }
    }

    fn use_kind(&self, declaration: &UseDeclaration) -> UseKind {
        self.use_kinds
            .get(&declaration.syntax.id)
            .cloned()
            .unwrap_or_else(|| declaration.kind.clone())
    }

    fn expand_expression(
        &mut self,
        module: ModuleId,
        expression: Expression,
        depth: usize,
    ) -> Expression {
        if depth >= MAX_EXPANSION_DEPTH {
            self.diagnostics.push(Diagnostic::new(
                expression.syntax().span.clone(),
                "macro expansion exceeded the limit of 128 nested expansions",
            ));
            return expression;
        }
        let (head, arguments) = flatten_call(&expression);
        if let Some(keys) = self.resolve_macro(module, head) {
            let Some(selected) =
                self.select_macro(&keys, &arguments, None, expression.syntax().span.clone())
            else {
                return expression;
            };
            self.record_invocation(head.syntax().id, &selected.definition);
            let definition = selected.definition;
            let consumed_count = selected.consumed;
            let key = definition.key.clone();
            if definition.result == MetaType::Item {
                self.diagnostics.push(Diagnostic::new(
                    expression.syntax().span.clone(),
                    format!(
                        "macro `{}` produces item syntax and may only be invoked as a standalone top-level item",
                        key.name
                    ),
                ));
                return expression;
            }
            if !matches!(definition.result, MetaType::Syntax | MetaType::SyntaxNode)
                && !definition.result.is_expression()
            {
                self.diagnostics.push(Diagnostic::new(
                    expression.syntax().span.clone(),
                    format!("macro `{}` does not produce expression syntax", key.name),
                ));
                return expression;
            }
            if depth == 0 {
                self.root_invocation_span = Some(expression.syntax().span.clone());
            }
            let call_span = self.call_span(&key, head, &expression);
            self.expansion_stack.push(key.clone());
            self.active_calls.push((key.clone(), call_span.clone()));
            let diagnostic_start = self.diagnostics.len();
            let expanded = self.invoke_macro(
                &definition,
                selected.arguments,
                call_span.clone(),
            );
            let Some(result) = expanded else {
                self.expansion_stack.pop();
                self.active_calls.pop();
                if self.diagnostics.len() > diagnostic_start {
                    if self.suppress_expansion_trailer {
                        self.suppress_expansion_trailer = false;
                    } else {
                        self.diagnostics.push(Diagnostic::new(
                            call_span.clone(),
                            format!("while expanding macro `{}`", key.name),
                        ));
                    }
                }
                return expression;
            };
            let result = if let SyntaxValue::Raw(raw) = result {
                match staple_syntax::parse_expression_fragment(&raw, &mut self.next_syntax_id) {
                    Ok(mut parsed) => {
                        let mark = self.next_mark;
                        self.next_mark += 1;
                        alpha_rename_expression(&mut parsed, &Marks::All(mark), &mut Vec::new());
                        self.freshen_expression(&mut parsed, module, mark);
                        SyntaxValue::from_expression(parsed)
                    }
                    Err(error) => {
                        self.diagnostics.push(Diagnostic::new(
                            call_span.clone(),
                            format!(
                                "macro `{}` produced a syntax fragment that is not valid in expression position: {}",
                                key.name, error.message
                            ),
                        ));
                        self.expansion_stack.pop();
                        self.active_calls.pop();
                        return expression;
                    }
                }
            } else {
                result
            };
            let category = syntax_category(&result);
            let Some(mut result) = result.into_expression() else {
                self.diagnostics.push(Diagnostic::new(
                    call_span.clone(),
                    if category == "item" {
                        format!(
                            "macro `{}` produces item syntax and may only be invoked as a standalone top-level item",
                            key.name
                        )
                    } else {
                        format!(
                            "macro `{}` produces {category} syntax, which cannot be used as an expression",
                            key.name
                        )
                    },
                ));
                self.expansion_stack.pop();
                self.active_calls.pop();
                return expression;
            };
            for argument in &arguments[consumed_count..] {
                let mut syntax = result.syntax().clone();
                syntax.id = self.fresh_id();
                result = Expression::Call(staple_syntax::CallExpression {
                    spread: false,
                    syntax,
                    callee: Box::new(result),
                    argument: Box::new((*argument).clone()),
                });
            }
            let result = self.expand_expression(module, result, depth + 1);
            self.expansion_stack.pop();
            self.active_calls.pop();
            return result;
        }

        if self.compile_time_depth == 0
            && let Expression::Name(name) = head
            && matches!(
                name.name.as_str(),
                "Ident"
                    | "CallExpr"
                    | "Sequence"
                    | "Separated"
                    | "Comma"
                    | "Equals"
                    | "FatArrow"
                    | "Parenthesized"
                    | "Bracketed"
                    | "Angled"
                    | "Braced"
                    | "Private"
                    | "Package"
                    | "Public"
                    | "PublicReprPackage"
                    | "PublicRepr"
            )
        {
            self.diagnostics.push(Diagnostic::new(
                expression.syntax().span.clone(),
                format!("`{}` syntax values are compile-time-only", name.name),
            ));
            return expression;
        }

        match expression {
            Expression::Function(mut function) => {
                self.local_scopes.push(pattern_names(&function.pattern));
                function.body = Box::new(self.expand_expression(module, *function.body, depth));
                self.local_scopes.pop();
                Expression::Function(function)
            }
            Expression::TypeApplication(mut application) => {
                application.value =
                    Box::new(self.expand_expression(module, *application.value, depth));
                Expression::TypeApplication(application)
            }
            Expression::TypeAscription(mut ascription) => {
                ascription.value =
                    Box::new(self.expand_expression(module, *ascription.value, depth));
                Expression::TypeAscription(ascription)
            }
            Expression::Match(mut match_) => {
                match_.subject = Box::new(self.expand_expression(module, *match_.subject, depth));
                for arm in &mut match_.arms {
                    self.local_scopes.push(pattern_names(&arm.pattern));
                    arm.body = self.expand_expression(module, arm.body.clone(), depth);
                    self.local_scopes.pop();
                }
                Expression::Match(match_)
            }
            Expression::Loop(mut loop_) => {
                self.expand_block(module, &mut loop_.body, depth);
                Expression::Loop(loop_)
            }
            Expression::With(mut with) => {
                with.value = Box::new(self.expand_expression(module, *with.value, depth));
                self.expand_block(module, &mut with.body, depth);
                Expression::With(with)
            }
            Expression::Block(mut block) => {
                self.expand_block(module, &mut block, depth);
                Expression::Block(block)
            }
            Expression::Product(mut product) => {
                for element in &mut product.elements {
                    element.value = self.expand_expression(module, element.value.clone(), depth);
                }
                Expression::Product(product)
            }
            Expression::RepeatedProduct(mut repeated) => {
                repeated.value = Box::new(self.expand_expression(module, *repeated.value, depth));
                Expression::RepeatedProduct(repeated)
            }
            Expression::Call(mut call) => {
                call.callee = Box::new(self.expand_expression(module, *call.callee, depth));
                call.argument = Box::new(self.expand_expression(module, *call.argument, depth));
                Expression::Call(call)
            }
            Expression::Access(mut access) => {
                access.value = Box::new(self.expand_expression(module, *access.value, depth));
                Expression::Access(access)
            }
            Expression::Index(mut index) => {
                index.value = Box::new(self.expand_expression(module, *index.value, depth));
                index.index = Box::new(self.expand_expression(module, *index.index, depth));
                Expression::Index(index)
            }
            Expression::Unary(mut unary) => {
                unary.operand = Box::new(self.expand_expression(module, *unary.operand, depth));
                Expression::Unary(unary)
            }
            Expression::Binary(mut binary) => {
                binary.left = Box::new(self.expand_expression(module, *binary.left, depth));
                binary.right = Box::new(self.expand_expression(module, *binary.right, depth));
                Expression::Binary(binary)
            }
            Expression::Pipe(mut pipe) => {
                pipe.receiver = Box::new(self.expand_expression(module, *pipe.receiver, depth));
                // Only the stage's arguments are expressions in scope; its head
                // names a method and is never a macro invocation.
                for argument in pipe.stage_arguments_mut() {
                    let expanded = self.expand_expression(
                        module,
                        std::mem::replace(
                            argument,
                            Expression::Product(staple_syntax::ProductExpression::empty()),
                        ),
                        depth,
                    );
                    *argument = expanded;
                }
                Expression::Pipe(pipe)
            }
            Expression::Logical(mut logical) => {
                logical.left = Box::new(self.expand_expression(module, *logical.left, depth));
                logical.right = Box::new(self.expand_expression(module, *logical.right, depth));
                Expression::Logical(logical)
            }
            Expression::StringTemplate(mut template) => {
                for part in &mut template.parts {
                    if let staple_syntax::StringTemplatePart::Interpolation(interpolation) = part {
                        interpolation.expression = Box::new(self.expand_expression(
                            module,
                            (*interpolation.expression).clone(),
                            depth,
                        ));
                    }
                }
                Expression::StringTemplate(template)
            }
            // Compile-time code builds quotations, which stay as written.
            Expression::Quote(quote) => {
                if self.compile_time_depth == 0 {
                    self.diagnostics.push(Diagnostic::new(
                        quote.syntax.span.clone(),
                        format!(
                            "`{}` is only available in a macro body or compile-time helper",
                            quote.kind.name()
                        ),
                    ));
                }
                Expression::Quote(quote)
            }
            Expression::VisibilityArgument(visibility) => {
                self.diagnostics.push(Diagnostic::new(
                    visibility.syntax.span.clone(),
                    "visibility syntax may only be passed to a matching macro parameter",
                ));
                Expression::VisibilityArgument(visibility)
            }
            Expression::Splice(splice) => {
                self.diagnostics.push(Diagnostic::new(
                    splice.syntax.span.clone(),
                    "splices are only available while evaluating `quote`",
                ));
                Expression::Splice(splice)
            }
            Expression::Coro(mut coro) => {
                self.expand_block(module, &mut coro.body, depth);
                Expression::Coro(coro)
            }
            Expression::Await(mut await_) => {
                await_.operand = Box::new(self.expand_expression(module, *await_.operand, depth));
                Expression::Await(await_)
            }
            Expression::Try(mut try_) => {
                try_.operand = Box::new(self.expand_expression(module, *try_.operand, depth));
                Expression::Try(try_)
            }
            Expression::Conversion(mut conversion) => {
                conversion.value =
                    Box::new(self.expand_expression(module, *conversion.value, depth));
                Expression::Conversion(conversion)
            }
            other => other,
        }
    }

    fn resolve_macro(&self, module: ModuleId, head: &Expression) -> Option<Vec<MacroKey>> {
        match head {
            Expression::Name(name) => {
                let context = name
                    .syntax
                    .definition_module()
                    .map(ModuleId)
                    .unwrap_or(module);
                let mut cursor = context;
                loop {
                    if self.scopes[cursor.0].helpers.contains_key(&name.name) {
                        return None;
                    }
                    if let Some(keys) = self.scopes[cursor.0].macros.get(&name.name) {
                        return Some(keys.clone());
                    }
                    if !self.companion_modules[cursor.0] {
                        return None;
                    }
                    cursor = self.parent_modules[cursor.0]?;
                }
            }
            Expression::Access(access) => {
                let (namespace, item, definition_module) = qualified_macro_access_path(access)?;
                let context = definition_module.map(ModuleId).unwrap_or(module);
                let mut cursor = context;
                let target = loop {
                    if let Some(target) = self.scopes[cursor.0].namespaces.get(&namespace) {
                        break *target;
                    }
                    if !self.companion_modules[cursor.0] {
                        return None;
                    }
                    cursor = self.parent_modules[cursor.0]?;
                };
                self.scopes[target.0].macros.get(&item).map(|keys| {
                    keys.iter()
                        .filter(|key| {
                            self.definitions[key].declaration.visibility == Visibility::Public
                        })
                        .cloned()
                        .collect()
                })
            }
            _ => None,
        }
    }

    fn select_macro(
        &mut self,
        keys: &[MacroKey],
        arguments: &[&Expression],
        call_metadata: Option<&MacroCallMetadata>,
        span: Span,
    ) -> Option<SelectedMacro> {
        let definitions = keys
            .iter()
            .filter_map(|key| self.definitions.get(key).cloned())
            .collect::<Vec<_>>();
        let mut complete = definitions
            .iter()
            .filter_map(|definition| {
                match_macro_arguments(definition, arguments, call_metadata).map(
                    |(matched_arguments, consumed, effective_parameters)| SelectedMacro {
                        definition: definition.clone(),
                        arguments: matched_arguments,
                        consumed,
                        effective_parameters,
                    },
                )
            })
            .collect::<Vec<_>>();
        if complete.is_empty() {
            if definitions.iter().any(|definition| definition.parameters.iter().any(|parameter| {
                matches!(parameter, MetaType::TypeParameters)
                    || matches!(parameter, MetaType::Optional(inner) if **inner == MetaType::TypeParameters)
            })) {
                for argument in arguments {
                    if argument.syntax().tokens().iter().find(|token| !token.kind.is_trivia()).is_some_and(|token| token.text == "<") {
                        if let Err(error) = staple_syntax::parse_type_parameters_prefix(argument.syntax(), &mut 0) {
                            self.diagnostics.push(Diagnostic::new(argument.syntax().span.clone(), error.message));
                            return None;
                        }
                    }
                }
            }
            let has_visibility_parameters = definitions.iter().any(|definition| {
                definition.parameters.iter().any(|parameter| {
                    matches!(
                        parameter,
                        MetaType::Visibility | MetaType::MacroCallMetadata
                    )
                })
            });
            if call_metadata.is_some() {
                let name = keys
                    .first()
                    .map(|key| key.name.as_str())
                    .unwrap_or("<macro>");
                self.diagnostics.push(Diagnostic::new(
                    span,
                    format!(
                        "macro `{name}` has no overload whose first parameter is `MacroCallMetadata`"
                    ),
                ));
                return None;
            }
            if !has_visibility_parameters
                && let [definition] = definitions.as_slice()
                && !definition
                    .parameters
                    .iter()
                    .any(|parameter| matches!(parameter, MetaType::Sequence(_)))
                && arguments.len() >= definition.arity
            {
                self.validate_macro_arguments(definition, &arguments[..definition.arity]);
                return None;
            }
            // An overload with a top-level `Sequence` takes other counts too,
            // so a list of the fixed counts would mislead.
            let variadic = definitions.iter().any(|definition| {
                definition
                    .parameters
                    .iter()
                    .any(|parameter| matches!(parameter, MetaType::Sequence(_)))
            });
            let mut arities = definitions
                .iter()
                .filter(|definition| {
                    !variadic
                        && !has_visibility_parameters
                        && !definition
                            .parameters
                            .iter()
                            .any(|parameter| matches!(parameter, MetaType::Sequence(_)))
                        && arguments.len() < definition.arity
                        && definition
                            .parameters
                            .iter()
                            .zip(arguments)
                            .all(|(expected, argument)| meta_type_matches(expected, argument))
                })
                .map(|definition| definition.arity)
                .collect::<Vec<_>>();
            arities.sort_unstable();
            arities.dedup();
            let name = keys
                .first()
                .map(|key| key.name.as_str())
                .unwrap_or("<macro>");
            let message = if arities.is_empty() {
                format!("no overload of macro `{name}` matches this invocation")
            } else if let [arity] = arities.as_slice() {
                format!(
                    "macro `{name}` requires {arity} argument{} but received {}",
                    if *arity == 1 { "" } else { "s" },
                    arguments.len()
                )
            } else {
                let required = arities
                    .iter()
                    .map(usize::to_string)
                    .collect::<Vec<_>>()
                    .join(" or ");
                format!(
                    "macro `{name}` received {} argument{}; matching overloads require {required}",
                    arguments.len(),
                    if arguments.len() == 1 { "" } else { "s" }
                )
            };
            self.diagnostics.push(Diagnostic::new(span, message));
            return None;
        }
        let longest = complete.iter().map(|selected| selected.consumed).max()?;
        complete.retain(|selected| selected.consumed == longest);
        let undominated = complete
            .iter()
            .filter(|candidate| {
                !complete.iter().any(|other| {
                    other.definition.key != candidate.definition.key
                        && effective_signature_more_specific(
                            &other.effective_parameters,
                            &candidate.effective_parameters,
                        )
                })
            })
            .cloned()
            .collect::<Vec<_>>();
        if let [selected] = undominated.as_slice() {
            return Some(selected.clone());
        }
        let name = keys
            .first()
            .map(|key| key.name.as_str())
            .unwrap_or("<macro>");
        self.diagnostics.push(Diagnostic::new(
            span,
            format!("ambiguous invocation of macro `{name}`"),
        ));
        for selected in undominated {
            let definition = selected.definition;
            self.diagnostics.push(Diagnostic::new(
                definition.declaration.syntax.span.clone(),
                format!(
                    "matching overload `{name}: {}` defined here",
                    format_meta_signature(&definition.parameters)
                ),
            ));
        }
        None
    }

    /// Gives a user span its line and column when it has none, from the text
    /// of its source file. Spans of syntax a macro produced inside another
    /// macro's code carry only a byte range.
    fn locate_span(&mut self, span: &mut Span) {
        let Span::User { source: Some(source), range, location: location @ None } = span else {
            return;
        };
        let Some(file) = self.source_files.get_mut(source) else {
            return;
        };
        let text = file
            .text
            .get_or_insert_with(|| file.tokens.iter().map(|token| token.text.as_str()).collect());
        if range.start <= text.len() {
            *location = Some(source_location_at(text, range.start));
        }
    }

    /// Expands `std.source.line`, `column`, or `file`. A call written at the
    /// outermost invocation site reports its own location; one produced by a
    /// macro definition reports the outermost invocation that led to it.
    fn expand_source_location(
        &mut self,
        primitive: SourceLocationMacro,
        call_span: Span,
    ) -> Option<SyntaxValue> {
        let span = match &self.root_invocation_span {
            Some(root) if !span_contains(root, &call_span) => root.clone(),
            _ => call_span,
        };
        let Span::User {
            source: Some(source),
            range,
            location,
        } = &span
        else {
            self.diagnostics.push(Diagnostic::new(
                span,
                format!(
                    "`{}` could not determine the source location of its invocation",
                    primitive.name()
                ),
            ));
            return None;
        };
        let Some(file) = self.source_files.get_mut(source) else {
            self.diagnostics.push(Diagnostic::new(
                span.clone(),
                format!(
                    "`{}` could not determine the source file of its invocation",
                    primitive.name()
                ),
            ));
            return None;
        };
        let expression = match primitive {
            SourceLocationMacro::Line | SourceLocationMacro::Column => {
                let location = location.unwrap_or_else(|| {
                    let text = file.text.get_or_insert_with(|| {
                        file.tokens
                            .iter()
                            .map(|token| token.text.as_str())
                            .collect()
                    });
                    source_location_at(text, range.start)
                });
                let value = if primitive == SourceLocationMacro::Line {
                    location.line
                } else {
                    location.column
                };
                Expression::Integer(staple_syntax::IntegerExpression {
                    syntax: Syntax::synthetic(self.fresh_id(), span.clone()),
                    literal: value.to_string(),
                })
            }
            SourceLocationMacro::File => {
                let literal = staple_syntax::string_literal::encode(&file.path);
                Expression::String(staple_syntax::StringExpression {
                    syntax: Syntax::synthetic(self.fresh_id(), span.clone()),
                    literal,
                })
            }
        };
        Some(SyntaxValue::from_expression(expression))
    }

    fn invoke_macro(
        &mut self,
        definition: &MacroDefinition,
        arguments: Vec<MacroArgument>,
        call_span: Span,
    ) -> Option<SyntaxValue> {
        self.record_invoked(definition);
        let refreshed = match self.ensure_ready(definition, &call_span) {
            Ok(true) => self.definitions.get(&definition.key).cloned(),
            Ok(false) => None,
            Err(()) => return None,
        };
        let definition = refreshed.as_ref().unwrap_or(definition);
        if let MacroKind::User(_) = definition.kind {
            self.record_call(definition, &arguments, &call_span);
        }
        self.invocation_spans.push(call_span.clone());
        self.running_macros.push(definition.declaration.syntax.id);
        let compiled = match definition.kind {
            MacroKind::User(_) if !definition.is_template => {
                self.argument_trees(definition, &arguments)
                    .and_then(|trees| self.call_compiled(definition, trees, &call_span))
            }
            _ => None,
        };
        let result = match compiled {
            Some(value) => value,
            None => self.invoke_macro_inner(definition, arguments, call_span),
        };
        self.running_macros.pop();
        self.invocation_spans.pop();
        result
    }

    fn invoke_macro_inner(
        &mut self,
        definition: &MacroDefinition,
        arguments: Vec<MacroArgument>,
        call_span: Span,
    ) -> Option<SyntaxValue> {
        match &definition.kind {
            MacroKind::CString => {
                let [argument] = arguments.as_slice() else {
                    return None;
                };
                let MacroArgument::Expression(argument) = argument else {
                    return None;
                };
                let Expression::String(string) = argument else {
                    self.diagnostics.push(Diagnostic::new(
                        argument.syntax().span.clone(),
                        "`c_string` requires a string literal",
                    ));
                    return None;
                };
                let mut syntax = string.syntax.clone();
                syntax.id = self.fresh_id();
                Some(SyntaxValue::from_expression(Expression::CString(
                    staple_syntax::CStringExpression {
                        syntax,
                        literal: string.literal.clone(),
                    },
                )))
            }
            MacroKind::SourceLocation(primitive) => {
                self.expand_source_location(*primitive, call_span)
            }
            MacroKind::Doc
            | MacroKind::Feature
            | MacroKind::NoPrelude
            | MacroKind::TrackCaller
            | MacroKind::SizedOpaque
            | MacroKind::RecursiveConstructor
            | MacroKind::SyntaxNode => {
                unreachable!("built-in modifiers are applied directly")
            }
            MacroKind::Quote => {
                self.diagnostics.push(Diagnostic::new(
                    call_span,
                    "`quote` may only be evaluated inside a macro body",
                ));
                None
            }
            MacroKind::ParseQuote => {
                self.diagnostics.push(Diagnostic::new(
                    call_span,
                    "`parse_quote` may only be evaluated inside a macro body",
                ));
                None
            }
            MacroKind::User(_) => {
                if definition.is_template
                    && let Some(trees) = self.argument_trees(definition, &arguments)
                    && let Some(instantiated) =
                        self.instantiate_template(definition, &definition.parameters, trees, None)
                {
                    return instantiated;
                }
                self.report_uncompiled_call(definition, &call_span);
                None
            }
        }
    }

    fn expand_generated_items(
        &mut self,
        module: ModuleId,
        generated: Vec<Item>,
        depth: usize,
    ) -> Vec<Item> {
        let mut expanded = Vec::new();
        for mut item in generated {
            self.expand_item(module, &mut item, depth);
            if let Some(nested) = self.emitted_items.take() {
                expanded.extend(self.expand_generated_items(module, nested, depth + 1));
            } else {
                expanded.push(item);
            }
        }
        expanded
    }

    fn validate_macro_arguments(
        &mut self,
        definition: &MacroDefinition,
        arguments: &[&Expression],
    ) -> bool {
        let mut valid = true;
        for (index, (expected, argument)) in definition.parameters.iter().zip(arguments).enumerate()
        {
            let matches = meta_type_matches(expected, argument);
            if !matches {
                let expectation = match expected {
                    MetaType::Ident(Some(spelling)) => {
                        format!("identifier `{spelling}`")
                    }
                    MetaType::Ident(None) => "an identifier".to_owned(),
                    MetaType::CallExpr => "a call expression".to_owned(),
                    MetaType::CharExpr => "a character-literal expression".to_owned(),
                    MetaType::StringExpr => "a string-literal expression".to_owned(),
                    MetaType::UnstructuredExpr => "an unstructured expression".to_owned(),
                    MetaType::Type => "a type".to_owned(),
                    MetaType::ProductType => "a product type".to_owned(),
                    MetaType::ProductTypeField => "a product type field".to_owned(),
                    MetaType::UnstructuredType => "an unstructured type".to_owned(),
                    MetaType::Pattern => "a pattern".to_owned(),
                    MetaType::BindingPattern => "a binding pattern".to_owned(),
                    MetaType::NominalPattern => "a nominal pattern".to_owned(),
                    MetaType::Item => "an item".to_owned(),
                    MetaType::Modifier => "a modifier".to_owned(),
                    MetaType::ModifierCall => "a modifier call".to_owned(),
                    MetaType::UnstructuredModifier => "an unstructured modifier".to_owned(),
                    MetaType::ModifiedItem => "a modified item".to_owned(),
                    MetaType::TypeDeclarationItem => "a type declaration item".to_owned(),
                    MetaType::TypeBody => "a type declaration body".to_owned(),
                    MetaType::TypeParameter => "a type parameter".to_owned(),
                    MetaType::TypeParameters => "type parameters".to_owned(),
                    MetaType::UnstructuredItem => "an unstructured item".to_owned(),
                    MetaType::Visibility => "visibility syntax".to_owned(),
                    MetaType::MacroCallMetadata => "macro-call metadata".to_owned(),
                    MetaType::Comma => "comma syntax".to_owned(),
                    MetaType::Equals => "equals syntax".to_owned(),
                    MetaType::FatArrow => "fat-arrow syntax".to_owned(),
                    MetaType::SlottedProduct(_)
                    | MetaType::Product(_)
                    | MetaType::Optional(_)
                    | MetaType::Sequence(_) => {
                        format!("`{}` syntax", format_meta_type(expected))
                    }
                    MetaType::Syntax | MetaType::SyntaxNode | MetaType::Expr => {
                        "an expression".to_owned()
                    }
                    MetaType::Delimited(_, _) => format!("`{}` syntax", format_meta_type(expected)),
                };
                self.diagnostics.push(Diagnostic::new(
                    argument.syntax().span.clone(),
                    format!(
                        "argument {} of macro `{}` must be {expectation}",
                        index + 1,
                        definition.key.name
                    ),
                ));
                valid = false;
            }
        }
        valid
    }

    /// The float type a type expression names in `module`. A type name maps
    /// to its companion's namespace, so this recognizes `F64` and an import
    /// of it under another name, and not an unrelated type called `F64`.
    fn named_float_type(&self, module: ModuleId, ty: &Type) -> Option<FloatType> {
        let target = self.named_type_namespace(module, ty)?;
        FloatType::ALL
            .into_iter()
            .find(|float| self.float_namespaces[*float as usize] == Some(target))
    }

    /// The integer type a type expression names in `module`, recognized the
    /// same way as [`Self::named_float_type`].
    fn named_integer_type(&self, module: ModuleId, ty: &Type) -> Option<IntegerType> {
        let target = self.named_type_namespace(module, ty)?;
        IntegerType::ALL
            .into_iter()
            .zip(self.integer_namespaces)
            .find(|(_, namespace)| *namespace == Some(target))
            .map(|(integer, _)| integer)
    }

    /// The namespace an unqualified type name reaches from `module`.
    fn named_type_namespace(&self, module: ModuleId, ty: &Type) -> Option<ModuleId> {
        let Type::Named(named) = ty else {
            return None;
        };
        if named.namespace.is_some() {
            return None;
        }
        let mut cursor = module;
        loop {
            if let Some(target) = self.scopes[cursor.0].namespaces.get(&named.name) {
                return Some(*target);
            }
            if !self.companion_modules[cursor.0] {
                return None;
            }
            cursor = self.parent_modules[cursor.0]?;
        }
    }

    /// `file:line:column` for the start of `span`, as a compiled `panic` names
    /// the place it was called from.
    fn source_position_text(&mut self, span: &Span) -> Option<String> {
        let Span::User { source: Some(source), range, location } = span else {
            return None;
        };
        let file = self.source_files.get_mut(source)?;
        let location = location.unwrap_or_else(|| {
            let text = file
                .text
                .get_or_insert_with(|| file.tokens.iter().map(|token| token.text.as_str()).collect());
            source_location_at(text, range.start)
        });
        Some(format!("{}:{}:{}", file.panic_path, location.line, location.column))
    }

    /// Resolves the `quote` or `parse_quote` macro a quotation names, and
    /// records the quotation as an invocation of it. `None` means the name
    /// doesn't reach the right `std.syntax` macro, and is reported.
    pub(super) fn resolve_quote_macro(
        &mut self,
        module: ModuleId,
        quote: &staple_syntax::QuoteExpression,
    ) -> Option<()> {
        let definitions = if quote.path.len() == 1 {
            let mut cursor = module;
            loop {
                if let Some(keys) = self.scopes[cursor.0].macros.get(&quote.path[0]) {
                    break Some(keys);
                }
                if !self.companion_modules[cursor.0] {
                    break None;
                }
                let Some(parent) = self.parent_modules[cursor.0] else {
                    break None;
                };
                cursor = parent;
            }
        } else {
            let namespace = quote.path[..quote.path.len() - 1].join(".");
            let mut cursor = module;
            let target = loop {
                if let Some(target) = self.scopes[cursor.0].namespaces.get(&namespace) {
                    break Some(*target);
                }
                if !self.companion_modules[cursor.0] {
                    break None;
                }
                let Some(parent) = self.parent_modules[cursor.0] else {
                    break None;
                };
                cursor = parent;
            };
            target.and_then(|target| self.scopes[target.0].macros.get(quote.path.last().unwrap()))
        };
        let matching = definitions
            .into_iter()
            .flatten()
            .filter(|key| {
                self.definitions.get(*key).is_some_and(|definition| {
                    definition.declaration.visibility == Visibility::Public || quote.path.len() == 1
                })
            })
            .collect::<Vec<_>>();
        if matching.len() != 1
            || !self.definitions.get(matching[0]).is_some_and(|definition| {
                matches!(
                    (&definition.kind, quote.kind),
                    (MacroKind::Quote, staple_syntax::QuoteKind::Quote)
                        | (MacroKind::ParseQuote, staple_syntax::QuoteKind::ParseQuote)
                )
            })
        {
            self.diagnostics.push(Diagnostic::new(
                quote.syntax.span.clone(),
                if quote.path.len() == 1 && matching.is_empty() {
                    format!(
                        "`{}` requires an explicit import from `std.syntax`",
                        quote.kind.name()
                    )
                } else {
                    format!(
                        "could not resolve quotation macro `{}`",
                        quote.path.join(".")
                    )
                },
            ));
            return None;
        }
        let definition = self.definitions[matching[0]].clone();
        self.record_invocation(quote.syntax.id, &definition);
        Some(())
    }

    fn fresh_id(&mut self) -> SyntaxId {
        let id = SyntaxId(self.next_syntax_id);
        self.next_syntax_id += 1;
        id
    }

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
    fn freshen_by_tokens(&mut self, value: &mut SyntaxValue, module: ModuleId, mark: u64) {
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

    fn freshen_expression(&mut self, expression: &mut Expression, module: ModuleId, mark: u64) {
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

fn invalid_separated_parameter(expression: &Expression) -> bool {
    let mut current = expression;
    while let Expression::Function(function) = current {
        let ty = match &function.pattern {
            Pattern::Binding(binding) => Some(&binding.ty),
            Pattern::At(at) => Some(&at.binding.ty),
            Pattern::Wildcard(wildcard) => Some(&wildcard.ty),
            _ => None,
        };
        if ty.is_some_and(|ty| type_contains_named(ty, "Separated") && meta_type(ty).is_none()) {
            return true;
        }
        current = &function.body;
    }
    false
}

fn validate_top_level_sequence(definition: &MacroDefinition, diagnostics: &mut Vec<Diagnostic>) {
    let positions = definition
        .parameters
        .iter()
        .enumerate()
        .filter_map(|(index, parameter)| {
            matches!(parameter, MetaType::Sequence(_)).then_some(index)
        })
        .collect::<Vec<_>>();
    if positions.is_empty() {
        return;
    }
    if definition.key.modifier {
        diagnostics.push(Diagnostic::new(
            definition.declaration.syntax.span.clone(),
            "top-level `Sequence` parameters are not supported by modifier macros",
        ));
        return;
    }
    if positions.len() > 1 {
        diagnostics.push(Diagnostic::new(
            definition.declaration.syntax.span.clone(),
            "a macro signature may contain at most one top-level `Sequence` parameter",
        ));
        return;
    }
    let position = positions[0];
    let MetaType::Sequence(element) = &definition.parameters[position] else {
        unreachable!();
    };
    if matches!(
        element.as_ref(),
        MetaType::Sequence(_) | MetaType::Optional(_) | MetaType::SlottedProduct(_)
    ) {
        diagnostics.push(Diagnostic::new(
            definition.declaration.syntax.span.clone(),
            format!(
                "a top-level `Sequence` element must be a single syntax category, found `{}`",
                format_meta_type(element)
            ),
        ));
    }
    // A top-level `Sequence` may be the final parameter: with no required suffix
    // it greedily consumes the maximal run of consecutive matching arguments,
    // and a longer complete overload still wins the atom-count comparison.
}

fn macro_is_ancestor(program: &Program, ancestor: ModuleId, mut module: ModuleId) -> bool {
    while let Some(parent) = program.parent_module(module) {
        if parent == ancestor {
            return true;
        }
        module = parent;
    }
    false
}

fn macro_same_package(program: &Program, left: ModuleId, right: ModuleId) -> bool {
    program
        .package_of(left)
        .zip(program.package_of(right))
        .is_some_and(|(left, right)| left == right)
}

/// A copy of `declaration` whose value is curried into the nested
/// single-parameter functions expansion consumes: the source value
/// `(a; b) => body` becomes `a => b => body`. Inner layers get fresh syntax
/// identities.
fn with_curried_macro_value(
    declaration: &staple_syntax::MacroDeclaration,
    next_syntax_id: &mut usize,
) -> staple_syntax::MacroDeclaration {
    let mut declaration = declaration.clone();
    let Some(Expression::Function(function)) = &mut declaration.value else {
        return declaration;
    };
    let Pattern::Product(product) = &mut function.pattern else {
        return declaration;
    };
    if !product.slotted || product.elements.is_empty() {
        return declaration;
    }
    let mut parameters = std::mem::take(&mut product.elements);
    let first = parameters.remove(0);
    let mut body = std::mem::replace(
        &mut function.body,
        Box::new(Expression::Product(
            staple_syntax::ProductExpression::empty(),
        )),
    );
    for pattern in parameters.into_iter().rev() {
        body = Box::new(Expression::Function(Box::new(
            staple_syntax::FunctionExpression {
                syntax: freshened_syntax(&function.syntax, next_syntax_id),
                generics: None,
                pattern,
                effect_lower_bound: None,
                body,
            },
        )));
    }
    function.pattern = first;
    function.body = body;
    declaration
}

fn expression_arity(expression: &Expression) -> usize {
    match expression {
        Expression::Function(function) => 1 + expression_arity(&function.body),
        _ => 0,
    }
}

/// The parameters of an unannotated macro that have no type of their own, as
/// the name to report and where it is written.
fn untyped_macro_parameters<'a>(value: &'a Expression, out: &mut Vec<(String, &'a Syntax)>) {
    fn visit<'a>(pattern: &'a Pattern, out: &mut Vec<(String, &'a Syntax)>) {
        match pattern {
            Pattern::Binding(binding) if matches!(binding.ty, Type::Inferred(_)) => {
                out.push((binding.name.clone(), &binding.syntax));
            }
            Pattern::Wildcard(wildcard) if matches!(wildcard.ty, Type::Inferred(_)) => {
                out.push(("_".to_owned(), &wildcard.syntax));
            }
            Pattern::At(at) if matches!(at.binding.ty, Type::Inferred(_)) => {
                visit(&at.pattern, out);
            }
            Pattern::Product(product) if product.annotation.is_none() => {
                for element in &product.elements {
                    visit(element, out);
                }
            }
            _ => {}
        }
    }
    let mut current = value;
    while let Expression::Function(function) = current {
        visit(&function.pattern, out);
        current = &function.body;
    }
}

fn macro_annotation_arity(annotation: &Type) -> usize {
    match annotation {
        Type::Function(function) => {
            let this = match function.parameter.as_ref() {
                Type::Product(product) if product.slotted => product.elements.len(),
                _ => 1,
            };
            this + macro_annotation_arity(&function.result)
        }
        _ => 0,
    }
}

fn meta_type(ty: &Type) -> Option<MetaType> {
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

fn meta_type_contains_macro_call_metadata(meta: &MetaType) -> bool {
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

fn meta_type_matches(expected: &MetaType, argument: &Expression) -> bool {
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
        MetaType::MacroCallMetadata | MetaType::ProductTypeField => {
            false
        }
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
                .map(|values| DelimitedValueContents::Sequence(values.into()))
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
fn delimiter_kind_matches(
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

fn constructed_separator(separator: &MetaType) -> Option<MatchedValue> {
    match separator {
        MetaType::Comma => Some(MatchedValue::Syntax(SyntaxValue::Comma(Syntax::compiler()))),
        _ => None,
    }
}

fn find_top_level_separator(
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

fn trim_trailing_trivia(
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
                        MatchedValue::Syntax(SyntaxValue::Modifier(OpaqueModifier {
                            invocation: doc,
                        })),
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
            values.insert(
                0,
                (
                    None,
                    MatchedValue::Structured,
                ),
            );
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
                values.push(MatchedValue::Syntax(SyntaxValue::Modifier(OpaqueModifier {
                    invocation: doc,
                })));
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

fn leading_doc_modifiers(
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

fn match_syntax_fragment(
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
                match_syntax_fragment(element, syntax, next_syntax_id).map(|_| MatchedValue::Structured)
            };
        }
        MetaType::Sequence(element) => {
            let values =
                match_sequence_contents(syntax, 0, syntax.tokens().len(), element, next_syntax_id)?;
            return Some(MatchedValue::Sequence(values.into()));
        }
        MetaType::TypeParameter | MetaType::TypeParameters => {
            let (value, consumed) =
                parse_parameter_syntax(expected, syntax, next_syntax_id)?;
            return (skip_trivia(syntax.tokens(), consumed, syntax.tokens().len())
                == syntax.tokens().len())
            .then_some(value);
        }
        MetaType::TypeBody => {
            staple_syntax::parse_type_body_fragment(syntax, next_syntax_id).ok()?;
            return Some(MatchedValue::Structured);
        }
        MetaType::Delimited(_, _) => {
            return delimiter_argument_value(expected, syntax, next_syntax_id).map(MatchedValue::Syntax);
        }
        _ => {}
    }
    match_syntax_leaf(expected, syntax, next_syntax_id).map(MatchedValue::Syntax)
}

/// Matches `syntax` against a category that is one fragment, not a product,
/// sequence, option or delimited group.
fn match_syntax_leaf(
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
            SyntaxValue::Modifier(OpaqueModifier {
                invocation,
            })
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
fn type_category_matches(expected: &MetaType, ty: &Type) -> bool {
    match expected {
        MetaType::ProductType => is_structured_product_type(ty),
        MetaType::UnstructuredType => !is_structured_product_type(ty),
        _ => true,
    }
}

fn structural_syntax_value(syntax: &Syntax, next_syntax_id: &mut usize) -> Option<SyntaxValue> {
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

fn candidate_ends(
    tokens: &[staple_syntax::SyntaxToken],
    cursor: usize,
    end: usize,
) -> impl Iterator<Item = usize> + '_ {
    (cursor + 1..=end).filter(|candidate| !tokens[candidate - 1].kind.is_trivia())
}

fn match_macro_arguments(
    definition: &MacroDefinition,
    arguments: &[&Expression],
    call_metadata: Option<&MacroCallMetadata>,
) -> Option<(Vec<MacroArgument>, usize, Vec<(MetaType, bool)>)> {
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
            if let Some(argument) = arguments.get(argument_index) {
                if match_syntax_fragment(element, argument.syntax(), &mut 0).is_some() {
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

fn private_visibility() -> VisibilitySyntax {
    VisibilitySyntax {
        syntax: Syntax::compiler(),
        kind: VisibilityKind::Private,
    }
}

/// Unwraps a modifier's declared leading-argument type, which must be
/// spelled `Parenthesized<(...)>` to match how every other delimited macro
/// argument is declared, down to the single meta type it wraps.
fn modifier_argument_meta_type(declared: &MetaType) -> Option<&MetaType> {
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

fn modifier_argument_matches(expected: &MetaType, argument: &ModifierArgument) -> bool {
    parse_modifier_argument_value(expected, argument, &mut 0).is_some()
}

fn valid_modifier_argument(expected: &MetaType) -> bool {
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

fn parse_modifier_argument_value(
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
fn parse_type_argument(argument: &Expression, next_syntax_id: &mut usize) -> Option<Type> {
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
fn parse_pattern_argument(argument: &Expression, next_syntax_id: &mut usize) -> Option<Pattern> {
    let (syntax, grouped) = category_argument_syntax(argument)?;
    if grouped
        && let Ok(pattern) = staple_syntax::parse_pattern_fragment(syntax, true, next_syntax_id)
    {
        return Some(pattern);
    }
    staple_syntax::parse_pattern_fragment(syntax, false, next_syntax_id).ok()
}

fn meta_argument_expression<'a>(expected: &MetaType, argument: &'a Expression) -> &'a Expression {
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

fn signature_more_specific(left: &[MetaType], right: &[MetaType]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(left, right)| meta_type_at_least_as_specific(left, right))
        && left != right
}

fn effective_signature_more_specific(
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

fn format_meta_signature(parameters: &[MetaType]) -> String {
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

fn resolved_macro(definition: &MacroDefinition) -> ResolvedMacro {
    if matches!(definition.kind, MacroKind::Quote | MacroKind::ParseQuote)
        && let Some(annotation) = &definition.declaration.annotation
    {
        let parameters = definition
            .declaration
            .type_parameters
            .iter()
            .flat_map(staple_syntax::TypeParameterPattern::names)
            .collect::<Vec<_>>();
        let bounds = definition
            .declaration
            .trait_bounds
            .iter()
            .map(|bound| {
                let arguments = bound
                    .arguments
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(" ");
                format!("{} {arguments}", bound.trait_name.name)
            })
            .collect::<Vec<_>>();
        let generic = if parameters.is_empty() {
            String::new()
        } else if bounds.is_empty() {
            format!("<{}> ", parameters.join(", "))
        } else {
            format!("<{} where {}> ", parameters.join(", "), bounds.join(", "))
        };
        return ResolvedMacro {
            modifier_vocabulary: Vec::new(),
            declaration: definition.declaration.syntax.id,
            name: definition.key.name.clone(),
            modifier: false,
            signature: format!("{generic}{annotation}"),
            docs: definition.declaration.docs.clone(),
        };
    }
    let parameters = format_meta_signature(&definition.parameters);
    let result = format_meta_type(&definition.result);
    let signature = if parameters.is_empty() {
        result
    } else {
        format!("{parameters} -> {result}")
    };
    ResolvedMacro {
        modifier_vocabulary: definition
            .declaration
            .modifier_vocabulary
            .clone()
            .unwrap_or_default(),
        declaration: definition.declaration.syntax.id,
        name: definition.key.name.clone(),
        modifier: definition.key.modifier,
        signature,
        docs: definition.declaration.docs.clone(),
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

/// A compile-time binding's declared type: its annotation, or for a
/// value-defined function its parameter patterns' types, effect lower bounds,
/// and innermost `T :: …` result ascription.
fn binding_signature(binding: &Binding) -> Option<Type> {
    binding
        .annotation_body()
        .cloned()
        .or_else(|| binding.value.as_ref().and_then(function_value_signature))
}

pub(crate) fn function_value_signature(expression: &Expression) -> Option<Type> {
    let Expression::Function(function) = expression else {
        return None;
    };
    let result = match function.body.as_ref() {
        body @ Expression::Function(_) => function_value_signature(body)?,
        Expression::TypeAscription(ascription) => ascription.ty.clone(),
        _ => Type::Inferred(staple_syntax::InferredType::new()),
    };
    Some(Type::Function(staple_syntax::FunctionType {
        syntax: function.syntax.clone(),
        parameter: Box::new(function.pattern.ty()),
        mutable_marker: None,
        moved_marker: None,
        effects: function
            .effect_lower_bound
            .clone()
            .unwrap_or_else(staple_syntax::EffectSet::empty),
        result: Box::new(result),
    }))
}

/// The diagnostic for a `parse_quote` whose syntax type nothing determines.
/// The type checker reports the same text for compiled macro code.
pub(crate) const NO_PARSE_QUOTE_CONTEXT: &str = "`parse_quote` requires a contextual syntax type; annotate the binding, use `T :: expression`, or declare the macro's result type";

/// The diagnostic for a `Parse.parse` or `Parse.parse_all` with no target type.
/// The type checker reports the same text for compiled macro code.
pub(crate) const NO_PARSE_TARGET: &str = "`Parse.parse` requires a contextual `Result<T, ParseError>` type or an explicit type argument";

/// Reads a macro annotation's parameter list and result. Multiple
/// parameters are written juxtaposed (`(A; B) -> C`), a single
/// `Type::Function` whose parameter is a product; a curried chain of nested
/// `Type::Function`s (the removed `A -> B -> C` spelling) is rejected by
/// `meta_type` failing on the nested `Type::Function` result, same as any
/// other malformed annotation shape.
fn macro_signature(annotation: &Type) -> Option<(Vec<MetaType>, MetaType)> {
    let Type::Function(function) = annotation else {
        return None;
    };
    let parameters = juxtaposed_meta_types(function)?;
    let result = meta_type(&function.result)?;
    (!parameters.is_empty()).then_some((parameters, result))
}

/// Reads one function type's parameter(s) as meta types: a juxtaposed
/// parameter list becomes one entry per element, and a single parameter
/// (including a genuine, non-juxtaposed product) becomes one entry.
fn juxtaposed_meta_types(function: &staple_syntax::FunctionType) -> Option<Vec<MetaType>> {
    let product = match function.parameter.as_ref() {
        Type::Product(product) if product.slotted => product,
        _ => return Some(vec![meta_type(&function.parameter)?]),
    };
    product
        .elements
        .iter()
        .map(|element| {
            (!element.spread && !element.mutable && !element.moved)
                .then(|| meta_type(&element.ty))
                .flatten()
        })
        .collect()
}

fn compiler_macro_signature(annotation: &Type) -> Option<(Vec<MetaType>, MetaType)> {
    let Type::Function(function) = annotation else {
        return None;
    };
    Some((
        vec![meta_type(&function.parameter)?],
        meta_type(&function.result).unwrap_or(MetaType::Syntax),
    ))
}

fn inferred_macro_signature(value: Option<&Expression>) -> (Vec<MetaType>, MetaType, bool) {
    let mut parameters = Vec::new();
    let mut current = value;
    while let Some(Expression::Function(function)) = current {
        // A parameter with no type is reported where the macro is validated;
        // `SyntaxNode` only keeps the rest of the check going.
        parameters.push(pattern_meta_type(&function.pattern).unwrap_or(MetaType::SyntaxNode));
        current = Some(&function.body);
    }
    // A body that fixes no result leaves `SyntaxNode` as a placeholder, as a
    // function's result is left to its body's type.
    match current.and_then(inferred_result_meta_type) {
        Some(result) => (parameters, result, false),
        None => (parameters, MetaType::SyntaxNode, true),
    }
}

/// What a macro's body says its result is, when it says so without a context.
/// A `quote` is `Syntax`. A `parse_quote` fixes nothing: it takes its type from
/// an annotation, a `T ::` or the macro's declared result, as in a function.
fn inferred_result_meta_type(expression: &Expression) -> Option<MetaType> {
    match expression {
        Expression::Quote(quote) if quote.kind == staple_syntax::QuoteKind::Quote => {
            Some(MetaType::Syntax)
        }
        Expression::Block(block) => block.items.last().and_then(|item| match item {
            Item::Expression(expression) => inferred_result_meta_type(expression),
            Item::Return(return_) => inferred_result_meta_type(&return_.value),
            _ => None,
        }),
        Expression::Match(match_) => match_
            .arms
            .first()
            .and_then(|arm| inferred_result_meta_type(&arm.body)),
        // A type ascription asserts the result type of the quoted template.
        Expression::TypeAscription(ascription) => {
            meta_type(&ascription.ty).or_else(|| inferred_result_meta_type(&ascription.value))
        }
        _ => None,
    }
}

fn macro_body_parameter_types(expression: &Expression) -> Vec<Option<MetaType>> {
    let mut parameters = Vec::new();
    let mut current = expression;
    while let Expression::Function(function) = current {
        parameters.push(match &function.pattern {
            Pattern::Binding(binding) if matches!(binding.ty, Type::Inferred(_)) => None,
            // An unannotated element of a destructured product takes its type
            // from the annotation, so the product cannot conflict with it.
            Pattern::Product(product)
                if product.elements.iter().any(pattern_has_inferred_element) =>
            {
                None
            }
            pattern => pattern_meta_type(pattern),
        });
        current = &function.body;
    }
    parameters
}

fn pattern_has_inferred_element(pattern: &Pattern) -> bool {
    match pattern {
        Pattern::Binding(binding) => matches!(binding.ty, Type::Inferred(_)),
        Pattern::Wildcard(wildcard) => matches!(wildcard.ty, Type::Inferred(_)),
        Pattern::Product(product) => product.elements.iter().any(pattern_has_inferred_element),
        _ => false,
    }
}

pub(crate) fn pattern_meta_type(pattern: &Pattern) -> Option<MetaType> {
    match pattern {
        Pattern::At(at) => match &at.binding.ty {
            Type::Inferred(_) => pattern_meta_type(&at.pattern),
            ty => meta_type(ty),
        },
        Pattern::Binding(binding) => meta_type(&binding.ty),
        Pattern::Wildcard(wildcard) => meta_type(&wildcard.ty),
        Pattern::Product(product) => {
            let elements = product
                .elements
                .iter()
                .map(pattern_meta_type)
                .collect::<Option<Vec<_>>>()?;
            Some(if product.slotted {
                MetaType::SlottedProduct(elements)
            } else {
                MetaType::Product(elements)
            })
        }
        Pattern::Nominal(_)
        | Pattern::StringLiteral(_)
        | Pattern::CharLiteral(_)
        | Pattern::Splice(_) => None,
    }
}

fn type_contains_syntax(ty: &Type) -> bool {
    match ty {
        Type::Forall(ty) => forall_types(ty).any(type_contains_syntax),
        // `Trait.Item` is an associated-type projection, not the syntax type.
        Type::Named(named)
            if named
                .namespace
                .as_deref()
                .and_then(|namespace| namespace.rsplit('.').next())
                .is_some_and(|segment| segment.starts_with(char::is_uppercase)) =>
        {
            false
        }
        Type::Named(named) => matches!(
            named.name.as_str(),
            "Syntax"
                | "SyntaxNode"
                | "Expr"
                | "Ident"
                | "CallExpr"
                | "Sequence"
                | "Separated"
                | "Comma"
                | "Equals"
                | "FatArrow"
                | "Parenthesized"
                | "Bracketed"
                | "Angled"
                | "Braced"
                | "UnstructuredExpr"
                | "Type"
                | "ProductType"
                | "UnstructuredType"
                | "Pattern"
                | "Item"
                | "Modifier"
                | "ModifierCall"
                | "UnstructuredModifier"
                | "ModifiedItem"
                | "Visibility"
                | "MacroCallMetadata"
                | "ParseStream"
                | "Private"
                | "Package"
                | "Public"
                | "PublicReprPackage"
                | "PublicRepr"
        ),
        Type::Function(function) => {
            type_contains_syntax(&function.parameter)
                || function
                    .effects
                    .resources
                    .iter()
                    .any(|resource| type_contains_syntax(&resource.value_type))
                || type_contains_syntax(&function.result)
        }
        Type::Product(product) => product
            .elements
            .iter()
            .any(|element| type_contains_syntax(&element.ty)),
        Type::Sum(sum) => sum.alternatives.iter().any(type_contains_syntax),
        Type::Application(application) => {
            type_contains_syntax(&application.callee) || type_contains_syntax(&application.argument)
        }
        Type::EffectApplication(application) => {
            type_contains_syntax(&application.callee)
                || application
                    .effects
                    .resources
                    .iter()
                    .any(|resource| type_contains_syntax(&resource.value_type))
        }
        Type::Array(array) => {
            type_contains_syntax(&array.element) || type_contains_syntax(&array.count)
        }
        Type::Inferred(_) | Type::NumberLiteral(_) | Type::StringLiteral(_) | Type::Splice(_) => {
            false
        }
    }
}

/// The local names `pattern` binds, as name resolution reads them: a
/// capitalized name is a constructor, not a binding.
fn pattern_names(pattern: &Pattern) -> Vec<(String, Option<SyntaxId>)> {
    fn collect(pattern: &Pattern, names: &mut Vec<(String, Option<SyntaxId>)>) {
        match pattern {
            Pattern::Binding(binding) => {
                if !binding.name.chars().next().is_some_and(char::is_uppercase) {
                    names.push((binding.name.clone(), None));
                }
            }
            Pattern::At(at) => {
                names.push((at.binding.name.clone(), None));
                collect(&at.pattern, names);
            }
            Pattern::Product(product) => {
                for element in &product.elements {
                    collect(element, names);
                }
            }
            Pattern::Nominal(nominal) => collect(&nominal.argument, names),
            Pattern::Wildcard(_)
            | Pattern::StringLiteral(_)
            | Pattern::CharLiteral(_)
            | Pattern::Splice(_) => {}
        }
    }
    let mut names = Vec::new();
    collect(pattern, &mut names);
    names
}

fn type_contains_unshadowed_syntax(ty: &Type, declared: &std::collections::HashSet<&str>) -> bool {
    match ty {
        Type::Forall(ty) => {
            let mut declared = declared.clone();
            for parameter in &ty.generics.parameters {
                declared.extend(parameter.names());
            }
            forall_types(ty).any(|ty| type_contains_unshadowed_syntax(ty, &declared))
        }
        Type::Named(named)
            if named.namespace.is_none() && declared.contains(named.name.as_str()) =>
        {
            false
        }
        Type::Named(_)
        | Type::NumberLiteral(_)
        | Type::StringLiteral(_)
        | Type::Inferred(_)
        | Type::Splice(_) => type_contains_syntax(ty),
        Type::Function(function) => {
            type_contains_unshadowed_syntax(&function.parameter, declared)
                || function
                    .effects
                    .resources
                    .iter()
                    .any(|resource| type_contains_unshadowed_syntax(&resource.value_type, declared))
                || type_contains_unshadowed_syntax(&function.result, declared)
        }
        Type::Product(product) => product
            .elements
            .iter()
            .any(|element| type_contains_unshadowed_syntax(&element.ty, declared)),
        Type::Sum(sum) => sum
            .alternatives
            .iter()
            .any(|ty| type_contains_unshadowed_syntax(ty, declared)),
        Type::Application(application) => {
            type_contains_unshadowed_syntax(&application.callee, declared)
                || type_contains_unshadowed_syntax(&application.argument, declared)
        }
        Type::EffectApplication(application) => {
            type_contains_unshadowed_syntax(&application.callee, declared)
                || application
                    .effects
                    .resources
                    .iter()
                    .any(|resource| type_contains_unshadowed_syntax(&resource.value_type, declared))
        }
        Type::Array(array) => {
            type_contains_unshadowed_syntax(&array.element, declared)
                || type_contains_unshadowed_syntax(&array.count, declared)
        }
    }
}

fn binding_is_compile_time_helper(binding: &Binding) -> bool {
    binding.kind == BindingKind::Def && binding_contains_syntax(binding)
}

fn binding_contains_syntax(binding: &Binding) -> bool {
    binding_signature(binding).is_some_and(|ty| type_contains_syntax(&ty))
        || binding
            .value
            .as_ref()
            .is_some_and(expression_parameter_contains_syntax)
}

fn binding_uses_macro_call_metadata(binding: &Binding) -> bool {
    binding_signature(binding)
        .is_some_and(|annotation| type_contains_named(&annotation, "MacroCallMetadata"))
        || binding.value.as_ref().is_some_and(|value| {
            let mut current = value;
            while let Expression::Function(function) = current {
                if pattern_uses_macro_call_metadata(&function.pattern) {
                    return true;
                }
                current = &function.body;
            }
            false
        })
}

fn pattern_uses_macro_call_metadata(pattern: &Pattern) -> bool {
    match pattern {
        Pattern::Binding(binding) => type_contains_named(&binding.ty, "MacroCallMetadata"),
        Pattern::Wildcard(wildcard) => type_contains_named(&wildcard.ty, "MacroCallMetadata"),
        Pattern::At(at) => {
            type_contains_named(&at.binding.ty, "MacroCallMetadata")
                || pattern_uses_macro_call_metadata(&at.pattern)
        }
        Pattern::Product(product) => product
            .elements
            .iter()
            .any(pattern_uses_macro_call_metadata),
        Pattern::Nominal(nominal) => pattern_uses_macro_call_metadata(&nominal.argument),
        Pattern::StringLiteral(_) | Pattern::CharLiteral(_) | Pattern::Splice(_) => false,
    }
}

fn type_contains_named(ty: &Type, expected: &str) -> bool {
    match ty {
        Type::Forall(ty) => forall_types(ty).any(|ty| type_contains_named(ty, expected)),
        Type::Named(named) => named.namespace.is_none() && named.name == expected,
        Type::Function(function) => {
            type_contains_named(&function.parameter, expected)
                || function
                    .effects
                    .resources
                    .iter()
                    .any(|resource| type_contains_named(&resource.value_type, expected))
                || type_contains_named(&function.result, expected)
        }
        Type::Product(product) => product
            .elements
            .iter()
            .any(|element| type_contains_named(&element.ty, expected)),
        Type::Sum(sum) => sum
            .alternatives
            .iter()
            .any(|alternative| type_contains_named(alternative, expected)),
        Type::Application(application) => {
            type_contains_named(&application.callee, expected)
                || type_contains_named(&application.argument, expected)
        }
        Type::EffectApplication(application) => {
            type_contains_named(&application.callee, expected)
                || application
                    .effects
                    .resources
                    .iter()
                    .any(|resource| type_contains_named(&resource.value_type, expected))
        }
        Type::Array(array) => {
            type_contains_named(&array.element, expected)
                || type_contains_named(&array.count, expected)
        }
        Type::Inferred(_) | Type::NumberLiteral(_) | Type::StringLiteral(_) | Type::Splice(_) => {
            false
        }
    }
}

fn expression_parameter_contains_syntax(expression: &Expression) -> bool {
    if let Expression::TypeAscription(ascription) = expression {
        return expression_parameter_contains_syntax(&ascription.value);
    }
    let Expression::Function(function) = expression else {
        return false;
    };
    pattern_contains_syntax(&function.pattern)
        || expression_parameter_contains_syntax(&function.body)
}

fn pattern_contains_syntax(pattern: &Pattern) -> bool {
    match pattern {
        Pattern::At(at) => {
            type_contains_syntax(&at.binding.ty) || pattern_contains_syntax(&at.pattern)
        }
        Pattern::Binding(binding) => type_contains_syntax(&binding.ty),
        Pattern::Product(product) => product.elements.iter().any(pattern_contains_syntax),
        Pattern::Nominal(pattern) => pattern_contains_syntax(&pattern.argument),
        Pattern::Wildcard(wildcard) => type_contains_syntax(&wildcard.ty),
        Pattern::StringLiteral(_) | Pattern::CharLiteral(_) | Pattern::Splice(_) => false,
    }
}

fn obviously_not_syntax(expression: &Expression, arity: usize) -> bool {
    if arity > 0 {
        return match expression {
            Expression::Function(function) => obviously_not_syntax(&function.body, arity - 1),
            Expression::TypeApplication(application) => {
                obviously_not_syntax(&application.value, arity)
            }
            Expression::TypeAscription(ascription) => {
                obviously_not_syntax(&ascription.value, arity)
            }
            _ => true,
        };
    }
    match expression {
        Expression::SyntaxArgument(_)
        | Expression::VisibilityArgument(_)
        | Expression::Quote(_)
        | Expression::Splice(_)
        | Expression::Name(_)
        | Expression::Call(_)
        | Expression::Access(_)
        | Expression::Index(_) => false,
        Expression::TypeApplication(application) => obviously_not_syntax(&application.value, 0),
        Expression::TypeAscription(ascription) => obviously_not_syntax(&ascription.value, 0),
        Expression::Match(match_) => match_
            .arms
            .iter()
            .any(|arm| obviously_not_syntax(&arm.body, 0)),
        Expression::Logical(logical) => {
            obviously_not_syntax(&logical.left, 0) || obviously_not_syntax(&logical.right, 0)
        }
        Expression::Binary(binary) => {
            obviously_not_syntax(&binary.left, 0) || obviously_not_syntax(&binary.right, 0)
        }
        // Desugars to a method call, which may produce syntax.
        Expression::Pipe(_) => false,
        Expression::Unary(unary) => obviously_not_syntax(&unary.operand, 0),
        Expression::Try(try_) => obviously_not_syntax(&try_.operand, 0),
        // Desugars to a `Convert.convert` call, which may produce syntax.
        Expression::Conversion(_) => false,
        Expression::StringTemplate(_) => true,
        Expression::Loop(_) => true,
        Expression::Coro(_) | Expression::Await(_) => true,
        Expression::Resource(_) | Expression::With(_) => true,
        Expression::Block(block) => block.items.last().is_none_or(|item| match item {
            Item::Expression(expression) => obviously_not_syntax(expression, 0),
            Item::Return(return_) => obviously_not_syntax(&return_.value, 0),
            Item::Binding(_)
            | Item::PatternBinding(_)
            | Item::Assignment(_)
            | Item::Break(_)
            | Item::Continue(_)
            | Item::Submodule(_)
            | Item::TypeDeclaration(_)
            | Item::UseDeclaration(_) => true,
            _ => true,
        }),
        Expression::Function(_)
        | Expression::Product(_)
        | Expression::RepeatedProduct(_)
        | Expression::String(_)
        | Expression::CString(_)
        | Expression::Char(_)
        | Expression::Byte(_)
        | Expression::Integer(_)
        | Expression::Float(_) => true,
    }
}

/// True when a macro body's tail position — through curried parameters,
/// type ascriptions, `match` arms, and a block's trailing expression — is a bare
/// `quote { ... }`. `quote` always produces opaque `Syntax`, so it can never
/// satisfy a concrete syntax result type such as `Expr`.
fn quote_at_tail(expression: &Expression, arity: usize) -> bool {
    if arity > 0 {
        return match expression {
            Expression::Function(function) => quote_at_tail(&function.body, arity - 1),
            Expression::TypeApplication(application) => quote_at_tail(&application.value, arity),
            Expression::TypeAscription(ascription) => quote_at_tail(&ascription.value, arity),
            _ => false,
        };
    }
    match expression {
        Expression::Quote(quote) => quote.kind == staple_syntax::QuoteKind::Quote,
        Expression::TypeApplication(application) => quote_at_tail(&application.value, 0),
        Expression::TypeAscription(ascription) => quote_at_tail(&ascription.value, 0),
        Expression::Match(match_) => match_.arms.iter().any(|arm| quote_at_tail(&arm.body, 0)),
        Expression::Block(block) => block.items.last().is_some_and(|item| match item {
            Item::Expression(expression) => quote_at_tail(expression, 0),
            Item::Return(return_) => quote_at_tail(&return_.value, 0),
            _ => false,
        }),
        _ => false,
    }
}

fn directly_evaluates_resource(expression: &Expression, arity: usize) -> bool {
    if arity > 0 {
        return match expression {
            Expression::Function(function) => {
                directly_evaluates_resource(&function.body, arity - 1)
            }
            Expression::TypeApplication(application) => {
                directly_evaluates_resource(&application.value, arity)
            }
            Expression::TypeAscription(ascription) => {
                directly_evaluates_resource(&ascription.value, arity)
            }
            _ => false,
        };
    }
    match expression {
        Expression::Resource(_) | Expression::With(_) => true,
        Expression::TypeApplication(application) => {
            directly_evaluates_resource(&application.value, 0)
        }
        Expression::TypeAscription(ascription) => directly_evaluates_resource(&ascription.value, 0),
        _ => false,
    }
}

fn valid_macro_annotation(annotation: &Type) -> bool {
    macro_signature(annotation).is_some()
}

fn invalid_raw_syntax_shape(meta: &MetaType) -> bool {
    match meta {
        MetaType::Delimited(_, DelimitedMetaContents::Slotted(elements))
            if elements.as_slice() == [MetaType::Syntax] =>
        {
            false
        }
        MetaType::Delimited(
            _,
            DelimitedMetaContents::Slotted(elements) | DelimitedMetaContents::Product(elements),
        )
        | MetaType::SlottedProduct(elements)
        | MetaType::Product(elements) => elements.iter().any(|element| {
            matches!(element, MetaType::Syntax) || invalid_raw_syntax_shape(element)
        }),
        MetaType::Delimited(_, DelimitedMetaContents::Sequence(element))
        | MetaType::Sequence(element)
        | MetaType::Optional(element) => {
            matches!(element.as_ref(), MetaType::Syntax) || invalid_raw_syntax_shape(element)
        }
        MetaType::Delimited(_, DelimitedMetaContents::Separated { element, separator }) => {
            matches!(element.as_ref(), MetaType::Syntax)
                || matches!(separator.as_ref(), MetaType::Syntax)
                || invalid_raw_syntax_shape(element)
                || invalid_raw_syntax_shape(separator)
        }
        _ => false,
    }
}

/// Contextual syntax types that `parse_quote` can use to interpret its input.
/// This is independent of the intrinsic macro's declared `Syntax` output.
/// Excludes `Syntax`: an opaque, unparsed fragment is `quote`'s result, not a
/// syntax node `parse_quote` can construct contextually.
fn quote_result_type(meta: &MetaType) -> bool {
    match meta {
        MetaType::SyntaxNode
        | MetaType::Expr
        | MetaType::Type
        | MetaType::Pattern
        | MetaType::Item
        | MetaType::Comma
        | MetaType::Equals
        | MetaType::FatArrow
        | MetaType::Visibility
        | MetaType::TypeParameter
        | MetaType::TypeParameters => true,
        MetaType::Sequence(element) => **element == MetaType::Item,
        MetaType::Delimited(_, _) => !invalid_raw_syntax_shape(meta),
        _ => false,
    }
}

/// Whether a parameter pattern can match syntax. A part without a type takes
/// it from the macro's annotation, or is reported as untyped.
fn parameter_pattern_is_valid(pattern: &Pattern) -> bool {
    match pattern {
        Pattern::Binding(binding) if matches!(binding.ty, Type::Inferred(_)) => true,
        Pattern::Wildcard(wildcard) if matches!(wildcard.ty, Type::Inferred(_)) => true,
        Pattern::At(at) if matches!(at.binding.ty, Type::Inferred(_)) => {
            parameter_pattern_is_valid(&at.pattern)
        }
        Pattern::Product(product) if product.annotation.is_none() => {
            product.elements.iter().all(parameter_pattern_is_valid)
        }
        pattern => pattern_meta_type(pattern).is_some(),
    }
}

fn valid_macro_parameter_patterns(expression: &Expression, arity: usize) -> bool {
    if arity == 0 {
        return true;
    }
    let Expression::Function(function) = expression else {
        return false;
    };
    let valid_pattern = parameter_pattern_is_valid(&function.pattern);
    valid_pattern && valid_macro_parameter_patterns(&function.body, arity - 1)
}

fn flatten_call(expression: &Expression) -> (&Expression, Vec<&Expression>) {
    let mut arguments = Vec::new();
    let mut head = expression;
    while let Expression::Call(call) = head {
        arguments.push(call.argument.as_ref());
        head = call.callee.as_ref();
    }
    arguments.reverse();
    (head, arguments)
}

fn is_plain_identifier(name: &staple_syntax::NameExpression) -> bool {
    let mut tokens = name
        .syntax
        .tokens()
        .iter()
        .filter(|token| !token.kind.is_trivia());
    if tokens.clone().next().is_none() {
        return name.syntax.definition_module().is_some();
    }
    matches!(tokens.next(), Some(token) if token.kind == staple_syntax::TokenKind::Identifier)
        && tokens.next().is_none()
}

/// A declaration header's arguments: its parameter names, effects first in
/// braces and then the ordinary ones in angle brackets, without defaults or
/// bounds. The compiled intrinsic builds `TypeParameters.arguments` from it.
pub(crate) fn type_parameter_arguments(parameters: &staple_syntax::TypeParameters) -> Syntax {
    let mut argument_tokens = Vec::new();
    let tokens = parameters.syntax.tokens();
    let punctuation = |kind, text: &str| {
        let mut token = tokens[0].clone();
        token.kind = kind;
        token.text = text.into();
        token
    };
    let effects = parameters
        .parameters
        .iter()
        .filter(|parameter| {
            matches!(
                parameter.pattern,
                staple_syntax::TypeParameterPattern::Effect(_)
            )
        })
        .collect::<Vec<_>>();
    if !effects.is_empty() {
        argument_tokens.push(punctuation(staple_syntax::TokenKind::LBrace, "{"));
        for (index, parameter) in effects.iter().enumerate() {
            if index > 0 {
                argument_tokens.push(punctuation(staple_syntax::TokenKind::Comma, ","));
            }
            argument_tokens.extend(
                parameter
                    .pattern
                    .syntax()
                    .tokens()
                    .iter()
                    .filter(|token| parameter.pattern.names().contains(&token.text.as_str()))
                    .cloned(),
            );
        }
        argument_tokens.push(punctuation(staple_syntax::TokenKind::RBrace, "}"));
    }
    let ordinary = parameters
        .parameters
        .iter()
        .filter(|parameter| {
            !matches!(
                parameter.pattern,
                staple_syntax::TypeParameterPattern::Effect(_)
            )
        })
        .collect::<Vec<_>>();
    if !ordinary.is_empty() {
        argument_tokens.push(punctuation(staple_syntax::TokenKind::Operator, "<"));
        for (index, parameter) in ordinary.iter().enumerate() {
            if index > 0 {
                argument_tokens.push(punctuation(staple_syntax::TokenKind::Comma, ","));
            }
            argument_tokens.extend(
                parameter
                    .pattern
                    .syntax()
                    .tokens()
                    .iter()
                    .filter(|token| !token.kind.is_trivia())
                    .cloned(),
            );
        }
        argument_tokens.push(punctuation(staple_syntax::TokenKind::Operator, ">"));
    }
    let mut arguments = parameters.syntax.clone();
    arguments.token_range = 0..argument_tokens.len();
    arguments.tokens = argument_tokens.into();
    arguments
}

/// Parses a declaration header shaped as a macro argument.
fn parse_parameter_syntax(
    expected: &MetaType,
    syntax: &Syntax,
    next: &mut usize,
) -> Option<(MatchedValue, usize)> {
    let kind = match expected {
        MetaType::TypeParameter => LeafKind::TypeParameter,
        MetaType::TypeParameters => LeafKind::TypeParameters,
        _ => return None,
    };
    let (leaf, consumed) = parse_leaf(kind, None, syntax, next).ok()?;
    let syntax = match leaf {
        ParsedLeaf::TypeParameter(parameter) => parameter.syntax,
        ParsedLeaf::TypeParameters(parameters) => parameters.syntax,
        _ => return None,
    };
    Some((MatchedValue::Syntax(SyntaxValue::Parameters { syntax }), consumed))
}

fn modifier_target_supported(item: &Item) -> bool {
    match item {
        Item::Modified(modified) => modifier_target_supported(&modified.item),
        Item::VisibilityMacroInvocation(_) => true,
        Item::VisibilitySplice(splice) => modifier_target_supported(&splice.item),
        Item::ItemSplice(_) => false,
        Item::ExternBlock(_)
        | Item::TypeDeclaration(_)
        | Item::TraitDeclaration(_)
        | Item::TraitImplementation(_) => true,
        Item::Binding(_) | Item::PatternBinding(_) => true,
        Item::Assignment(_)
        | Item::Return(_)
        | Item::Break(_)
        | Item::Continue(_)
        | Item::Expression(_) => false,
        Item::Submodule(submodule) if submodule.name.is_empty() => true,
        Item::Submodule(_) => false,
        Item::UseDeclaration(_) | Item::MacroDeclaration(_) => false,
    }
}

fn modified_type_declaration_mut(item: &mut Item) -> Option<&mut staple_syntax::TypeDeclaration> {
    match item {
        Item::Modified(modified) => modified_type_declaration_mut(&mut modified.item),
        Item::TypeDeclaration(declaration) => Some(declaration),
        _ => None,
    }
}

fn modified_binding_mut(item: &mut Item) -> Option<&mut Binding> {
    match item {
        Item::Modified(modified) => modified_binding_mut(&mut modified.item),
        Item::VisibilitySplice(splice) => modified_binding_mut(&mut splice.item),
        Item::Binding(binding) => Some(binding),
        _ => None,
    }
}

fn attach_doc(item: &mut Item, doc: String) -> bool {
    match item {
        Item::Modified(modified) => return attach_doc(&mut modified.item, doc),
        Item::VisibilitySplice(splice) => return attach_doc(&mut splice.item, doc),
        Item::Submodule(value) => value.docs.insert(0, doc),
        Item::TypeDeclaration(value) => value.docs.insert(0, doc),
        Item::MacroDeclaration(value) => value.docs.insert(0, doc),
        Item::TraitDeclaration(value) => value.docs.insert(0, doc),
        Item::Binding(value) => value.docs.insert(0, doc),
        _ => return false,
    }
    true
}

fn block_item_supported(item: &Item) -> bool {
    match item {
        Item::Binding(binding) => binding.visibility == Visibility::Private,
        Item::PatternBinding(_)
        | Item::Assignment(_)
        | Item::Return(_)
        | Item::Break(_)
        | Item::Continue(_)
        | Item::Expression(_) => true,
        Item::Submodule(submodule) => submodule.visibility == Visibility::Private,
        Item::TypeDeclaration(declaration) => {
            declaration.visibility == Visibility::Private
                && declaration.representation_visibility() == Visibility::Private
        }
        Item::UseDeclaration(declaration) => declaration.visibility == Visibility::Private,
        Item::Modified(_)
        | Item::VisibilityMacroInvocation(_)
        | Item::VisibilitySplice(_)
        | Item::ItemSplice(_)
        | Item::ExternBlock(_)
        | Item::MacroDeclaration(_)
        | Item::TraitDeclaration(_)
        | Item::TraitImplementation(_) => false,
    }
}

fn qualified_macro_access_path(
    access: &staple_syntax::AccessExpression,
) -> Option<(String, String, Option<usize>)> {
    fn collect(expression: &Expression, parts: &mut Vec<String>) -> Option<Option<usize>> {
        match expression {
            Expression::Name(name) => {
                parts.push(name.name.clone());
                Some(name.syntax.definition_module())
            }
            Expression::Access(access) => {
                let definition_module = collect(&access.value, parts)?;
                let Accessor::Name(name) = &access.accessor else {
                    return None;
                };
                parts.push(name.clone());
                Some(definition_module)
            }
            _ => None,
        }
    }

    let mut parts = Vec::new();
    let definition_module = collect(&access.value, &mut parts)?;
    let Accessor::Name(item) = &access.accessor else {
        return None;
    };
    parts.push(item.clone());
    let item = parts.pop()?;
    (!parts.is_empty()).then(|| (parts.join("."), item, definition_module))
}

/// Which names a hygiene pass renames, and the mark each takes.
enum Marks {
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
                .find(|token| token.kind == staple_syntax::TokenKind::Identifier && token.text == name)
                .and_then(|token| token.hygiene)
                .map(|(_, mark)| mark)
                .filter(|mark| marks.contains(mark)),
        }
    }

    /// The new name of a binder, when this pass renames it.
    fn binder(&self, syntax: &Syntax, name: &str) -> Option<String> {
        self.mark(syntax, name).map(|mark| hygienic_name(name, mark))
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

fn alpha_rename_item(item: &mut Item, mark: &Marks) {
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
fn alpha_rename_value(value: &mut SyntaxValue, mark: &Marks) {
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

fn alpha_rename_expression(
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

fn freshen_item(expander: &mut MacroExpander, item: &mut Item, module: ModuleId, mark: u64) {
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

fn forall_types(ty: &staple_syntax::ForallType) -> impl Iterator<Item = &Type> {
    std::iter::once(ty.body.as_ref())
        .chain(
            ty.generics
                .trait_bounds
                .iter()
                .flat_map(|bound| bound.arguments.iter()),
        )
        .chain(
            ty.generics
                .subtype_bounds
                .iter()
                .map(|bound| &bound.supertype),
        )
        .chain(
            ty.generics
                .equality_bounds
                .iter()
                .flat_map(|bound| [&bound.left, &bound.right]),
        )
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

/// Compile-time type conversion must reject generic function types instead
/// of treating them as an unknown type and silently accepting any value.
fn reject_compile_forall(ty: &Type, diagnostics: &mut Vec<Diagnostic>) {
    match ty {
        Type::Forall(ty) => {
            diagnostics.push(Diagnostic::new(
                ty.syntax.span.clone(),
                "generic function types are not supported here yet",
            ));
            for ty in forall_types(ty) {
                reject_compile_forall(ty, diagnostics);
            }
        }
        Type::Function(ty) => {
            reject_compile_forall(&ty.parameter, diagnostics);
            reject_compile_forall(&ty.result, diagnostics);
            for resource in &ty.effects.resources {
                reject_compile_forall(&resource.value_type, diagnostics);
            }
        }
        Type::Product(ty) => {
            for element in &ty.elements {
                reject_compile_forall(&element.ty, diagnostics);
            }
        }
        Type::Sum(ty) => {
            for alternative in &ty.alternatives {
                reject_compile_forall(alternative, diagnostics);
            }
        }
        Type::Application(ty) => {
            reject_compile_forall(&ty.callee, diagnostics);
            reject_compile_forall(&ty.argument, diagnostics);
        }
        Type::EffectApplication(ty) => {
            reject_compile_forall(&ty.callee, diagnostics);
            for resource in &ty.effects.resources {
                reject_compile_forall(&resource.value_type, diagnostics);
            }
        }
        Type::Array(ty) => {
            reject_compile_forall(&ty.element, diagnostics);
            reject_compile_forall(&ty.count, diagnostics);
        }
        Type::Inferred(_)
        | Type::Named(_)
        | Type::NumberLiteral(_)
        | Type::StringLiteral(_)
        | Type::Splice(_) => {}
    }
}

fn vocabulary_argument_meta(ty: &Type) -> Option<MetaType> {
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
