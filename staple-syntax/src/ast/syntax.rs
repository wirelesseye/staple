use std::fmt;
use std::ops::Range;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceLocation {
    pub line: usize,
    pub column: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SyntaxId(pub usize);

impl SyntaxId {
    pub const COMPILER: Self = Self(usize::MAX);

    /// Annotation wrappers use a separate namespace so introducing them does
    /// not renumber the IDs of the nodes around them; every other node keeps
    /// the ID it had before `Forall` existed. `kind` distinguishes a generic
    /// header (1) from a forall wrapper (2).
    pub fn annotation_node(base: usize, kind: usize) -> Self {
        let shift = usize::BITS - 2;
        assert!(base < (1usize << shift) && matches!(kind, 1 | 2));
        Self(base | (kind << shift))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Use,
    Package,
    As,
    Pub,
    Let,
    Mut,
    Move,
    Signal,
    Return,
    Loop,
    Break,
    Continue,
    Def,
    Const,
    Extern,
    Type,
    Mod,
    Companion,
    Macro,
    Trait,
    Impl,
    Match,
    Where,
    Resource,
    With,
    Underscore,
    Identifier,
    String,
    Char,
    Byte,
    Integer,
    Float,
    Whitespace,
    Newline,
    LineComment,
    BlockComment,
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Colon,
    DoubleColon,
    Comma,
    Semicolon,
    Caret,
    Dot,
    Equals,
    Arrow,
    FatArrow,
    Ellipsis,
    Dollar,
    At,
    Bang,
    Operator,
    Star,
    Plus,
    Minus,
    Slash,
    Percent,
    Unknown,
}

impl TokenKind {
    pub fn is_trivia(self) -> bool {
        matches!(
            self,
            Self::Whitespace | Self::Newline | Self::LineComment | Self::BlockComment
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Span {
    User {
        source: Option<Arc<str>>,
        range: Range<usize>,
        location: Option<SourceLocation>,
    },
    Compiler,
}

impl Span {
    pub fn to_range(&self) -> Range<usize> {
        match self {
            Span::User { range, .. } => range.clone(),
            Span::Compiler => unreachable!(),
        }
    }
}

impl From<Range<usize>> for Span {
    fn from(value: Range<usize>) -> Self {
        Self::User {
            source: None,
            range: value,
            location: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxToken {
    pub kind: TokenKind,
    pub text: String,
    pub span: Range<usize>,
    pub origin: Option<Span>,
    /// The definition module and expansion mark of the quotation that wrote
    /// this token, set when quoted tokens are spliced together. Reparsed
    /// syntax takes each node's hygiene from its first token, so tokens
    /// spliced in from a caller keep the caller's name resolution.
    pub hygiene: Option<(usize, u64)>,
}

impl SyntaxToken {
    pub fn origin(&self) -> Option<&Span> {
        self.origin.as_ref()
    }
}

/// The exact source covered by an AST node.
#[derive(Clone, PartialEq, Eq)]
pub struct Syntax {
    /// Marks the callable head of a desugared pipe stage. Desugaring sets this
    /// when it rewrites a `PipeExpression`; the parser never does.
    pub pipe_stage: bool,
    /// Marks a node the parser supplies for something the source leaves
    /// unwritten, such as the inferred type of an unannotated binding. Its
    /// span is where the omitted syntax would be.
    pub implied: bool,
    pub id: SyntaxId,
    pub span: Span,
    pub tokens: Arc<[SyntaxToken]>,
    pub token_range: Range<usize>,
    pub definition_module: Option<usize>,
    pub expansion_mark: Option<u64>,
    pub identifier_origins: Vec<(String, Span)>,
}

thread_local! {
    static COMPACT_DEBUG: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` with each `Syntax`'s debug form cut to `pipe_stage` and
/// `definition_module`, the fields that change what the code means. A debug
/// form of expanded code then describes the code and not where it came from,
/// and is much faster to write, since a node's text repeats its children's.
pub fn with_compact_syntax_debug<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            COMPACT_DEBUG.with(|compact| compact.set(self.0));
        }
    }
    let _restore = Restore(COMPACT_DEBUG.with(|compact| compact.replace(true)));
    f()
}

/// `tokens` is shared by every node of a file, so a derived `Debug` would
/// print the whole file's tokens once per node. Print the node's own text;
/// nested nodes repeat it, so full tokens would still be too large.
impl fmt::Debug for Syntax {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if COMPACT_DEBUG.with(std::cell::Cell::get) {
            return formatter
                .debug_struct("Syntax")
                .field("pipe_stage", &self.pipe_stage)
                .field("definition_module", &self.definition_module)
                .finish();
        }
        formatter
            .debug_struct("Syntax")
            .field("pipe_stage", &self.pipe_stage)
            .field("implied", &self.implied)
            .field("id", &self.id)
            .field("span", &self.span)
            .field("text", &self.text())
            .field("token_range", &self.token_range)
            .field("definition_module", &self.definition_module)
            .field("expansion_mark", &self.expansion_mark)
            .field("identifier_origins", &self.identifier_origins)
            .finish()
    }
}

impl Syntax {
    pub fn text(&self) -> String {
        self.tokens()
            .iter()
            .map(|token| token.text.as_str())
            .collect()
    }

    pub fn tokens(&self) -> &[SyntaxToken] {
        &self.tokens[self.token_range.clone()]
    }

    /// True when this syntax was produced by macro expansion rather than parsed
    /// directly from user source. Tooling that reconstructs source (for example
    /// `staple expand`) uses this to decide whether a node's own token text
    /// already reflects the expanded result.
    pub fn is_generated(&self) -> bool {
        self.expansion_mark.is_some()
    }

    /// The half-open range this node occupies inside [`Self::token_stream`].
    /// Only meaningful relative to another node that [`Self::shares_token_stream`]
    /// with this one.
    pub fn token_range(&self) -> Range<usize> {
        self.token_range.clone()
    }

    /// The full backing token stream this node is a slice of. Nodes parsed
    /// together share one stream; nodes from different parses (such as a
    /// macro expansion spliced into user code) do not.
    pub fn token_stream(&self) -> &[SyntaxToken] {
        &self.tokens
    }

    /// Whether `self` and `other` are slices of the same backing token stream,
    /// so their [`Self::token_range`]s can be compared.
    pub fn shares_token_stream(&self, other: &Syntax) -> bool {
        Arc::ptr_eq(&self.tokens, &other.tokens)
    }

    /// A copy of `self` that ends where `end` ends, for nodes a later pass
    /// builds over a run of existing source (for example the partial
    /// applications of a desugared pipe stage). The extent only changes when
    /// both nodes come from the same parse.
    pub fn ending_at(&self, end: &Syntax) -> Syntax {
        let mut syntax = self.clone();
        if self.shares_token_stream(end) && end.token_range.end >= syntax.token_range.start {
            syntax.token_range.end = end.token_range.end;
        }
        if let (
            Span::User { source, range, .. },
            Span::User {
                source: end_source,
                range: end_range,
                ..
            },
        ) = (&mut syntax.span, &end.span)
            && source == end_source
            && end_range.end >= range.start
        {
            range.end = end_range.end;
        }
        syntax
    }

    /// This syntax, marked as [`Self::implied`].
    pub fn implied(mut self) -> Self {
        self.implied = true;
        self
    }

    pub fn compiler() -> Self {
        Self {
            pipe_stage: false,
            implied: false,
            id: SyntaxId::COMPILER,
            span: Span::Compiler,
            tokens: Arc::from([]),
            token_range: 0..0,
            definition_module: None,
            expansion_mark: None,
            identifier_origins: Vec::new(),
        }
    }

    pub fn synthetic(id: SyntaxId, span: Span) -> Self {
        Self {
            pipe_stage: false,
            implied: false,
            id,
            span,
            tokens: Arc::from([]),
            token_range: 0..0,
            definition_module: None,
            expansion_mark: None,
            identifier_origins: Vec::new(),
        }
    }

    pub fn generated(mut self, definition_module: usize, expansion_mark: u64) -> Self {
        self.definition_module = Some(definition_module);
        self.expansion_mark = Some(expansion_mark);
        self
    }

    pub fn definition_module(&self) -> Option<usize> {
        self.definition_module
    }

    pub fn record_identifier_origin(&mut self, name: String, syntax: &Syntax) {
        if let Some(origin) = syntax.identifier_origin(&name, false) {
            self.identifier_origins.push((name, origin.clone()));
            return;
        }
        let Some(token) = syntax
            .tokens()
            .iter()
            .find(|token| !token.kind.is_trivia() && token.text == name)
        else {
            return;
        };
        let Span::User { source, .. } = &syntax.span else {
            return;
        };
        self.identifier_origins.push((
            name,
            Span::User {
                source: source.clone(),
                range: token.span.clone(),
                location: None,
            },
        ));
    }

    /// Where the source spells the identifier `name` in this node: the
    /// source's name and the identifier's byte range. Finds the first one, or
    /// with `last` the last.
    pub fn name_position(&self, name: &str, last: bool) -> Option<(Arc<str>, Range<usize>)> {
        let mut tokens = self
            .tokens()
            .iter()
            .filter(|token| token.kind == TokenKind::Identifier && token.text == name);
        let token = if last {
            tokens.next_back()
        } else {
            tokens.next()
        };
        if let Some(Span::User {
            source: Some(source),
            range,
            ..
        }) = token
            .and_then(SyntaxToken::origin)
            .or_else(|| self.identifier_origin(name, last))
        {
            return Some((source.clone(), range.clone()));
        }
        let Span::User {
            source: Some(source),
            range: node,
            ..
        } = &self.span
        else {
            return None;
        };
        token
            .map(|token| token.span.clone())
            .filter(|range| range.start >= node.start && range.end <= node.end)
            .map(|range| (source.clone(), range))
    }

    pub fn identifier_origin(&self, name: &str, last: bool) -> Option<&Span> {
        let mut origins = self
            .identifier_origins
            .iter()
            .filter(|(origin_name, _)| origin_name == name);
        if last {
            origins.next_back().map(|(_, span)| span)
        } else {
            origins.next().map(|(_, span)| span)
        }
    }
}
