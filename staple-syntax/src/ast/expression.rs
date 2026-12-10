use super::{EffectSet, Item, Pattern, Syntax, Type, VisibilitySyntax};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expression {
    Function(Box<FunctionExpression>),
    TypeAscription(Box<TypeAscriptionExpression>),
    TypeApplication(Box<TypeApplicationExpression>),
    Match(MatchExpression),
    Loop(Box<LoopExpression>),
    Coro(Box<CoroExpression>),
    Await(AwaitExpression),
    Resource(Box<ResourceExpression>),
    With(Box<WithResourceExpression>),
    Block(BlockExpression),
    Product(ProductExpression),
    RepeatedProduct(RepeatedProductExpression),
    Call(CallExpression),
    Access(AccessExpression),
    Index(IndexExpression),
    Unary(Box<UnaryExpression>),
    Try(Box<TryExpression>),
    Conversion(Box<ConversionExpression>),
    Binary(Box<BinaryExpression>),
    Pipe(Box<PipeExpression>),
    Logical(Box<LogicalExpression>),
    SyntaxArgument(SyntaxArgumentExpression),
    VisibilityArgument(VisibilitySyntax),
    Quote(Box<QuoteExpression>),
    Splice(SpliceExpression),
    Name(NameExpression),
    String(StringExpression),
    StringTemplate(StringTemplateExpression),
    CString(CStringExpression),
    Char(CharExpression),
    Byte(ByteExpression),
    Integer(IntegerExpression),
    Float(FloatExpression),
}

impl Expression {
    pub fn syntax(&self) -> &Syntax {
        match self {
            Self::Function(expression) => &expression.syntax,
            Self::TypeAscription(expression) => &expression.syntax,
            Self::TypeApplication(expression) => &expression.syntax,
            Self::Match(expression) => &expression.syntax,
            Self::Loop(expression) => &expression.syntax,
            Self::Coro(expression) => &expression.syntax,
            Self::Await(expression) => &expression.syntax,
            Self::Resource(expression) => &expression.syntax,
            Self::With(expression) => &expression.syntax,
            Self::Block(expression) => &expression.syntax,
            Self::Product(expression) => &expression.syntax,
            Self::RepeatedProduct(expression) => &expression.syntax,
            Self::Call(expression) => &expression.syntax,
            Self::Access(expression) => &expression.syntax,
            Self::Index(expression) => &expression.syntax,
            Self::Unary(expression) => &expression.syntax,
            Self::Try(expression) => &expression.syntax,
            Self::Conversion(expression) => &expression.syntax,
            Self::Binary(expression) => &expression.syntax,
            Self::Pipe(expression) => &expression.syntax,
            Self::Logical(expression) => &expression.syntax,
            Self::SyntaxArgument(expression) => &expression.syntax,
            Self::VisibilityArgument(expression) => &expression.syntax,
            Self::Quote(expression) => &expression.syntax,
            Self::Splice(expression) => &expression.syntax,
            Self::Name(expression) => &expression.syntax,
            Self::String(expression) => &expression.syntax,
            Self::StringTemplate(expression) => &expression.syntax,
            Self::Char(expression) => &expression.syntax,
            Self::Byte(expression) => &expression.syntax,
            Self::CString(expression) => &expression.syntax,
            Self::Integer(expression) => &expression.syntax,
            Self::Float(expression) => &expression.syntax,
        }
    }
}

/// A parenthesized macro argument whose contents are not an expression.
///
/// Expansion reparses the inner tokens according to a macro parameter's
/// syntax category. This node must not survive macro expansion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxArgumentExpression {
    pub syntax: Syntax,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopExpression {
    pub syntax: Syntax,
    pub body: BlockExpression,
}

/// A lazy `coro { ... }` coroutine constructor. The braces delimit a block
/// whose tail expression is the coroutine's result; the body is not evaluated
/// when the coroutine value is constructed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoroExpression {
    pub syntax: Syntax,
    pub body: BlockExpression,
}

/// A prefix `await <call-or-postfix expression>`. The operand is parsed at
/// call/postfix precedence; a larger expression must be parenthesized.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AwaitExpression {
    pub syntax: Syntax,
    pub operand: Box<Expression>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceExpression {
    pub syntax: Syntax,
    pub resource: Type,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WithResourceExpression {
    pub syntax: Syntax,
    pub resource: Type,
    pub mutable: bool,
    pub value: Box<Expression>,
    pub body: BlockExpression,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuoteExpression {
    pub syntax: Syntax,
    pub kind: QuoteKind,
    pub path: Vec<String>,
    pub contents: Syntax,
    pub template: QuoteTemplate,
}

/// Distinguishes the two compiler-provided quotation macros: `quote`, which
/// always produces an opaque `Syntax` fragment, and `parse_quote`, which
/// parses into whatever syntax category is expected at the call site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuoteKind {
    Quote,
    ParseQuote,
}

impl QuoteKind {
    pub fn name(self) -> &'static str {
        match self {
            QuoteKind::Quote => "quote",
            QuoteKind::ParseQuote => "parse_quote",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuoteTemplate {
    Expression(Box<Expression>),
    Item(Box<Item>),
    Items(Vec<Item>),
    Raw,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpliceExpression {
    pub syntax: Syntax,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchExpression {
    pub syntax: Syntax,
    pub subject: Box<Expression>,
    pub arms: Vec<MatchArm>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchArm {
    pub syntax: Syntax,
    pub pattern: Pattern,
    pub body: Expression,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionExpression {
    pub syntax: Syntax,
    /// Compile-time parameters, only on the outermost function of a curried chain.
    pub generics: Option<super::GenericParameters>,
    pub pattern: Pattern,
    /// Effects required by this value, in addition to its body's inferred effects.
    pub effect_lower_bound: Option<EffectSet>,
    pub body: Box<Expression>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeAscriptionExpression {
    pub syntax: Syntax,
    pub value: Box<Expression>,
    pub ty: Type,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockExpression {
    pub syntax: Syntax,
    pub items: Vec<Item>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProductExpression {
    /// Whether top-level elements are slots separated by `;`.
    pub slotted: bool,
    pub syntax: Syntax,
    pub elements: Vec<ProductElement>,
}

impl ProductExpression {
    pub fn empty() -> Self {
        Self {
            slotted: false,
            syntax: Syntax::compiler(),
            elements: vec![],
        }
    }

    /// Whether this is a grouping `(value)`: one unnamed, unspread,
    /// undesignated element in an unslotted product.
    pub fn is_grouping(&self) -> bool {
        !self.slotted
            && self.elements.len() == 1
            && self.elements[0].name.is_none()
            && !self.elements[0].spread
            && !self.elements[0].designated
    }
}

/// An array literal `(value ^ count)` that repeats `value` `count` times.
///
/// `count` is a compile-time type, using the same grammar as an array type's
/// length: a non-negative integer type literal, a type alias, or a compile-time
/// parameter constrained by `Natural`. `value` is evaluated exactly once; when
/// the count is not `1` its type must be `Copy`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepeatedProductExpression {
    pub syntax: Syntax,
    pub value: Box<Expression>,
    pub count: Box<Type>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProductElement {
    pub syntax: Syntax,
    pub name: Option<String>,
    /// Whether `name` was written as a contextual `.name:` designator rather
    /// than an ordinary positional `name:` label.
    pub designated: bool,
    pub value: Expression,
    pub spread: bool,
    /// Whether this is a `...=` spread, which merges the operand's named
    /// elements by name instead of by position.
    pub named_spread: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallExpression {
    /// Whether the atomic argument is spread into consecutive call slots.
    pub spread: bool,
    pub syntax: Syntax,
    pub callee: Box<Expression>,
    pub argument: Box<Expression>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessExpression {
    pub syntax: Syntax,
    pub value: Box<Expression>,
    pub accessor: Accessor,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexExpression {
    pub syntax: Syntax,
    pub value: Box<Expression>,
    pub index: Box<Expression>,
}

/// A source-level prefix operator expression (`-x`, `!x`). Like
/// `BinaryExpression`, these nodes are retained through macro expansion and
/// lowered to a trait method call before name resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnaryExpression {
    pub syntax: Syntax,
    pub operator_syntax: Syntax,
    pub operator: UnaryOperator,
    pub operand: Box<Expression>,
}

/// A postfix `operand ?`, which propagates a failure through `Try`. It is
/// rewritten to a `match` over `Try.branch` before name resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TryExpression {
    pub syntax: Syntax,
    pub operator_syntax: Syntax,
    pub operand: Box<Expression>,
}

/// A `value as Type` conversion. It is rewritten to
/// `Convert.convert.<_, Type> value` before name resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversionExpression {
    pub syntax: Syntax,
    pub operator_syntax: Syntax,
    pub value: Box<Expression>,
    pub ty: Type,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOperator {
    /// Arithmetic negation `-`, backed by the `Neg` trait.
    Negate,
    /// Logical negation `!`, backed by the `Not` trait.
    Not,
}

impl UnaryOperator {
    pub fn text(self) -> &'static str {
        match self {
            Self::Negate => "-",
            Self::Not => "!",
        }
    }

    /// The `(trait, method)` pair this operator lowers to.
    pub fn trait_method(self) -> (&'static str, &'static str) {
        match self {
            Self::Negate => ("Neg", "negate"),
            Self::Not => ("Not", "not"),
        }
    }
}

/// A source-level `receiver |> stage` pipe, recorded as written: `stage` is
/// the parsed method call (`method 1`, `Trait.method x`, `method.<T>`, or a
/// parenthesized call). Desugaring rewrites it before name resolution into
/// nested calls of the stage's method on the receiver, marking the method
/// head `Syntax::pipe_stage`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipeExpression {
    pub syntax: Syntax,
    pub operator_syntax: Syntax,
    pub receiver: Box<Expression>,
    pub stage: Box<Expression>,
}

impl PipeExpression {
    /// The stage's call arguments, in source order, looking through grouping
    /// parentheses. The stage's method head is not an argument: it names a
    /// method of the receiver's type, not a value in scope.
    pub fn stage_arguments(&self) -> Vec<&Expression> {
        fn collect<'a>(expression: &'a Expression, arguments: &mut Vec<&'a Expression>) {
            match expression {
                Expression::Product(product) if product.is_grouping() => {
                    collect(&product.elements[0].value, arguments)
                }
                Expression::Call(call) => {
                    collect(&call.callee, arguments);
                    arguments.push(&call.argument);
                }
                _ => {}
            }
        }
        let mut arguments = Vec::new();
        collect(&self.stage, &mut arguments);
        arguments
    }

    /// Mutable form of [`Self::stage_arguments`].
    pub fn stage_arguments_mut(&mut self) -> Vec<&mut Expression> {
        fn collect<'a>(expression: &'a mut Expression, arguments: &mut Vec<&'a mut Expression>) {
            match expression {
                Expression::Product(product) if product.is_grouping() => {
                    collect(&mut product.elements[0].value, arguments)
                }
                Expression::Call(call) => {
                    collect(&mut call.callee, arguments);
                    arguments.push(&mut call.argument);
                }
                _ => {}
            }
        }
        let mut arguments = Vec::new();
        collect(&mut self.stage, &mut arguments);
        arguments
    }
}

/// A source-level infix operator expression. These nodes are retained through
/// macro expansion and lowered before name resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryExpression {
    pub syntax: Syntax,
    pub operator_syntax: Syntax,
    pub operator: BinaryOperator,
    pub left: Box<Expression>,
    pub right: Box<Expression>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOperator {
    Add,
    Subtract,
    Multiply,
    Divide,
    Remainder,
    Equal,
    NotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
    Range,
    RangeInclusive,
    And,
    Or,
}

impl BinaryOperator {
    pub fn text(self) -> &'static str {
        match self {
            Self::Add => "+",
            Self::Subtract => "-",
            Self::Multiply => "*",
            Self::Divide => "/",
            Self::Remainder => "%",
            Self::Equal => "==",
            Self::NotEqual => "!=",
            Self::Less => "<",
            Self::LessEqual => "<=",
            Self::Greater => ">",
            Self::GreaterEqual => ">=",
            Self::Range => "..",
            Self::RangeInclusive => "..=",
            Self::And => "&&",
            Self::Or => "||",
        }
    }
}

/// `&&`/`||`. Not backed by a trait: the operands and result are always
/// `Bool`, and `right` is evaluated only when needed to determine the
/// result. `bool_type` is a compiler-synthesized reference to the prelude
/// `Bool` type, tied to the operator's own span, so name resolution and type
/// checking can resolve it exactly like a hand-written annotation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogicalExpression {
    pub syntax: Syntax,
    pub operator: LogicalOperator,
    pub left: Box<Expression>,
    pub right: Box<Expression>,
    pub bool_type: Type,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogicalOperator {
    And,
    Or,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Accessor {
    Name(String),
    Index(String),
    Method(String),
    Representation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameExpression {
    pub syntax: Syntax,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StringExpression {
    pub syntax: Syntax,
    /// The literal exactly as written, including its quotes.
    pub literal: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CharExpression {
    pub syntax: Syntax,
    /// The literal exactly as written, including its quotes.
    pub literal: String,
}

/// A byte literal such as `b'"'`, which produces a `U8`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ByteExpression {
    pub syntax: Syntax,
    /// The literal exactly as written, including its `b` prefix and quotes.
    pub literal: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StringTemplateExpression {
    pub syntax: Syntax,
    pub parts: Vec<StringTemplatePart>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StringTemplatePart {
    /// Literal text between interpolations, as written (escapes undecoded);
    /// decode it with [`crate::string_literal::decode_template_text`].
    Literal(String),
    Interpolation(StringInterpolation),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StringInterpolation {
    pub expression: Box<Expression>,
    pub format: StringInterpolationFormat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StringInterpolationFormat {
    Display,
    Debug,
}

/// A C string literal emitted by the compiler-provided `c_string` macro.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CStringExpression {
    pub syntax: Syntax,
    pub literal: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntegerExpression {
    pub syntax: Syntax,
    /// The literal exactly as written.
    pub literal: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FloatExpression {
    pub syntax: Syntax,
    /// The literal exactly as written.
    pub literal: String,
}

/// Explicit compile-time arguments applied to a generic value (`f.<T, U>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeApplicationExpression {
    pub syntax: Syntax,
    pub value: Box<Expression>,
    pub arguments: Vec<Type>,
}
