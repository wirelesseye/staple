//! Parsing Staple source into a lossless syntax tree.
//!
//! The tree records the source exactly as written. Every node stands for a
//! construct that appears in the source and holds what was written for it, so
//! tooling and later passes can recover the original program from the tree
//! alone. To keep it that way, the parser must not:
//!
//! - rewrite one construct into another: `a |> f x` stays a pipe, a macro
//!   value `(a; b) => body` stays one function, and `(a;) => body` keeps its
//!   slot;
//! - invent nodes or names, or copy a node to another place (a companion's
//!   `<...>` header stays on the companion, not on each member);
//! - move information off the node it was written on (an annotation, a
//!   `mut`/`move` mark, or an associated type's `where` clause stays put);
//! - decode or interpret what it reads, such as string escapes or the meaning
//!   of modifiers like `@doc` and `@track_caller`;
//! - look up names, for example to apply `?Sized` to a parameter.
//!
//! Rejecting malformed input is fine, as long as rejecting is all a check does.
//! Two cases are recorded in a fixed form instead: a node the grammar requires
//! for omitted syntax (the inferred type of an unannotated binding, the empty
//! argument of a qualified nominal pattern) is marked [`Syntax::implied`], and
//! `///` comments are kept as text in `docs`, or as doc-comment
//! `ModifierInvocation`s when written among `@modifier`s.
//!
//! Rewriting into simpler forms happens after parsing: the compiler's desugar
//! pass before name resolution (operators, `?`, `as`, pipes, single-slot
//! parameters, associated types, pattern annotations), macro expansion (macro
//! values, member modifiers), name resolution (`?Sized`), and program loading
//! (companion headers).

use crate::ast::*;
use crate::lexer::lex;
use crate::stream_start::{StreamStart, stream_start};
use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::Rc;
use std::sync::{Arc, Weak};

fn has_unescaped_dollar(content: &str) -> bool {
    let mut escaped = false;
    for character in content.chars() {
        if character == '$' && !escaped {
            return true;
        }
        if character == '\\' {
            escaped = !escaped;
        } else {
            escaped = false;
        }
    }
    false
}

/// An interpolation in the text between a string's quotes, by byte offset.
struct Interpolation {
    /// Where its `$` is.
    start: usize,
    /// The first byte after it.
    end: usize,
    expression: Range<usize>,
    format: StringInterpolationFormat,
}

/// The first interpolation in a string's `content` at or after `cursor`.
fn next_interpolation(
    content: &str,
    mut cursor: usize,
) -> Result<Option<Interpolation>, &'static str> {
    while cursor < content.len() {
        let character = content[cursor..].chars().next().expect("cursor boundary");
        if character == '\\' {
            cursor += character.len_utf8();
            if cursor < content.len() {
                cursor += content[cursor..].chars().next().expect("escape").len_utf8();
            }
            continue;
        }
        if character != '$' {
            cursor += character.len_utf8();
            continue;
        }
        let start = cursor;
        cursor += 1;
        if content[cursor..].starts_with('{') {
            let close = matching_template_brace(content, cursor)
                .ok_or("unterminated string interpolation")?;
            let mut expression = cursor + 1..close;
            let format = if content[expression.clone()].ends_with(":?") {
                expression.end -= ":?".len();
                StringInterpolationFormat::Debug
            } else {
                StringInterpolationFormat::Display
            };
            if content[expression.clone()].trim().is_empty() {
                return Err("string interpolation requires an expression");
            }
            return Ok(Some(Interpolation {
                start,
                end: close + 1,
                expression,
                format,
            }));
        }
        let name = &content[cursor..];
        if !name.starts_with(|first: char| first == '_' || first.is_alphabetic()) {
            return Err("expected an identifier or `{` after `$`");
        }
        let length = name
            .find(|next: char| next != '_' && !next.is_alphanumeric())
            .unwrap_or(name.len());
        return Ok(Some(Interpolation {
            start,
            end: cursor + length,
            expression: cursor..cursor + length,
            format: StringInterpolationFormat::Display,
        }));
    }
    Ok(None)
}

/// The byte ranges of the expressions interpolated in a string `literal`,
/// which includes its quotes. Stops at the first malformed one.
pub fn interpolated_expressions(literal: &str) -> Vec<Range<usize>> {
    let Some(content) = literal
        .strip_prefix('"')
        .and_then(|literal| literal.strip_suffix('"'))
    else {
        return Vec::new();
    };
    let mut expressions = Vec::new();
    let mut cursor = 0;
    while let Ok(Some(interpolation)) = next_interpolation(content, cursor) {
        let range = interpolation.expression;
        expressions.push(range.start + 1..range.end + 1);
        cursor = interpolation.end;
    }
    expressions
}

/// The string token some interpolated code is in.
struct EmbeddingString<'a> {
    literal: &'a str,
    span: Range<usize>,
    origin: Option<Span>,
    hygiene: Option<(usize, u64)>,
}

impl EmbeddingString<'_> {
    /// Where the code at `range` in the literal was written, if the string
    /// says where it was.
    fn origin_at(&self, range: Range<usize>) -> Option<Span> {
        let Some(Span::User {
            source,
            range: string,
            location,
        }) = &self.origin
        else {
            return None;
        };
        // The literal isn't as it was written if a name in it was changed.
        if string.len() != self.literal.len() {
            return self.origin.clone();
        }
        let before = &self.literal[..range.start];
        let starts = line_starts(before);
        let line_start = starts[starts.len() - 1];
        let columns = before[line_start..].chars().count();
        Some(Span::User {
            source: source.clone(),
            range: string.start + range.start..string.start + range.end,
            location: location.map(|location| SourceLocation {
                line: location.line + starts.len() - 1,
                column: if starts.len() == 1 {
                    location.column + columns
                } else {
                    columns + 1
                },
            }),
        })
    }
}

fn push_template_literal(
    parts: &mut Vec<StringTemplatePart>,
    raw: &str,
    syntax: &Syntax,
) -> Result<(), ParseError> {
    if raw.is_empty() {
        return Ok(());
    }
    // Decoding only validates the escapes; the part keeps its raw text.
    crate::string_literal::decode_template_text(raw).map_err(|message| ParseError {
        offset: syntax.span.to_range().start,
        location: match &syntax.span {
            Span::User {
                location: Some(location),
                ..
            } => *location,
            _ => SourceLocation { line: 1, column: 1 },
        },
        message,
    })?;
    parts.push(StringTemplatePart::Literal(raw.to_owned()));
    Ok(())
}

fn matching_template_brace(content: &str, opening: usize) -> Option<usize> {
    let mut depth = 1usize;
    let mut cursor = opening + 1;
    let mut quote = None;
    let mut escaped = false;
    while cursor < content.len() {
        let character = content[cursor..].chars().next()?;
        if let Some(delimiter) = quote {
            if character == delimiter && !escaped {
                quote = None;
            }
            escaped = character == '\\' && !escaped;
            if character != '\\' {
                escaped = false;
            }
        } else {
            if content[cursor..].starts_with("//") {
                cursor = content[cursor..]
                    .find(['\r', '\n'])
                    .map_or(content.len(), |relative| cursor + relative);
                continue;
            }
            match character {
                '"' | '\'' => quote = Some(character),
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(cursor);
                    }
                }
                _ => {}
            }
        }
        cursor += character.len_utf8();
    }
    None
}

/// The constraints of one `where` clause, in source order per kind.
#[derive(Default)]
struct WhereClause {
    trait_bounds: Vec<TraitBound>,
    subtype_bounds: Vec<SubtypeBound>,
    equality_bounds: Vec<EqualityBound>,
    sized_relaxations: Vec<SizedRelaxation>,
}

/// A module declaration's syntax, name path, visibility and modifiers.
type ModuleDeclaration = (
    Option<Syntax>,
    Vec<String>,
    Visibility,
    Vec<ModifierInvocation>,
);

impl WhereClause {
    fn into_generics(
        self,
        syntax: Syntax,
        parameters: Vec<TypeParameterPattern>,
    ) -> GenericParameters {
        GenericParameters {
            syntax,
            parameters,
            trait_bounds: self.trait_bounds,
            subtype_bounds: self.subtype_bounds,
            equality_bounds: self.equality_bounds,
            sized_relaxations: self.sized_relaxations,
        }
    }
}

/// Parses a complete Staple source file into a lossless syntax tree; see the
/// module documentation.
pub fn parse(source: &str) -> Result<Module, ParseError> {
    let tokens = Arc::from(lex(source));
    Grammar::new(tokens, Arc::from(source), 0, None).parse_source_file()
}

/// Parses `source` and returns the indices, within `lex(source)`, of the
/// tokens that begin newline-separated statements and members, in order.
pub(crate) fn statement_starts(source: &str) -> Result<Vec<usize>, ParseError> {
    let tokens = Arc::from(lex(source));
    let mut grammar = Grammar::new(tokens, Arc::from(source), 0, None);
    let module = grammar.parse_module_items();
    grammar.check_tab_indentation()?;
    module?;
    let mut starts = grammar.statement_starts.take();
    starts.sort_unstable();
    starts.dedup();
    Ok(starts)
}

/// Parses `source` and returns the indices, within `lex(source)`, of the `<`
/// and `>` tokens that delimit type arguments or type declaration parameters.
pub(crate) fn type_argument_brackets(source: &str) -> Result<Vec<usize>, ParseError> {
    let tokens = Arc::from(lex(source));
    let mut grammar = Grammar::new(tokens, Arc::from(source), 0, None);
    let module = grammar.parse_module_items();
    module?;
    let mut brackets = grammar.type_brackets.take();
    brackets.sort_unstable();
    brackets.dedup();
    Ok(brackets)
}

/// Parses a complete Staple source file, assigning `SyntaxId`s from
/// `first_syntax_id` upwards instead of from zero.
///
/// A tool that has already loaded a [`crate::Program`] can re-parse one of its
/// files this way to obtain a surface tree whose ids line up with the loaded
/// program, even though the program parsed other modules before this one. The
/// parse is otherwise identical to [`parse`]: given the same source it produces
/// the same tree shape and consumes the same number of ids, just rebased.
pub fn parse_at(source: &str, first_syntax_id: usize) -> Result<Module, ParseError> {
    let tokens = Arc::from(lex(source));
    Grammar::new(tokens, Arc::from(source), first_syntax_id, None).parse_source_file()
}

/// Parses a named source while assigning syntax IDs from a shared sequence.
///
/// On success, `next_syntax_id` is advanced past every ID assigned to the
/// module. The source name is retained in the spans produced by the parser.
pub fn parse_with_syntax_ids(
    source: &str,
    next_syntax_id: &mut usize,
    source_name: &str,
) -> Result<Module, ParseError> {
    let tokens = Arc::from(lex(source));
    let module = Grammar::new(
        tokens,
        Arc::from(source),
        *next_syntax_id,
        Some(Arc::from(source_name)),
    )
    .parse_source_file()?;
    *next_syntax_id = module.syntax.id.0 + 1;
    Ok(module)
}

/// Reinterprets one macro argument's original tokens as exactly one type.
pub fn parse_type_fragment(
    syntax: &Syntax,
    grouped: bool,
    next_syntax_id: &mut usize,
) -> Result<Type, ParseError> {
    parse_fragment(syntax, grouped, next_syntax_id, |grammar| {
        grammar.parse_type()
    })
}

/// Reinterprets quotation contents as a type template, permitting splices.
pub fn parse_type_template_fragment(
    syntax: &Syntax,
    next_syntax_id: &mut usize,
) -> Result<Type, ParseError> {
    parse_fragment(syntax, false, next_syntax_id, |grammar| {
        grammar.quote_depth += 1;
        grammar.parse_type()
    })
}

/// Reinterprets one macro argument's original tokens as exactly one type
/// declaration body (`= T`, `wrap T`, `from T`, `wrap pub T`, or `opaque`).
pub fn parse_type_body_fragment(
    syntax: &Syntax,
    next_syntax_id: &mut usize,
) -> Result<TypeBody, ParseError> {
    parse_fragment(syntax, false, next_syntax_id, |grammar| {
        grammar.parse_type_body()
    })
}

/// Parses a declaration parameter, including its optional default, from a stream.
pub fn parse_type_parameter_prefix(
    syntax: &Syntax,
    next_syntax_id: &mut usize,
) -> Result<(crate::TypeParameter, usize), ParseError> {
    parse_fragment_with(syntax, false, next_syntax_id, false, |grammar| {
        grammar.parse_declaration_parameter()
    })
}

/// Parses a complete angle-bracketed declaration parameter list from a stream.
pub fn parse_type_parameters_prefix(
    syntax: &Syntax,
    next_syntax_id: &mut usize,
) -> Result<(crate::TypeParameters, usize), ParseError> {
    parse_fragment_with(syntax, false, next_syntax_id, false, |grammar| {
        let start = grammar.position;
        if !grammar.at_operator("<") {
            return Err(grammar.error("expected `<` to start type parameters"));
        }
        let (patterns, clause, defaults) = grammar.parse_bracketed_generics_with(true)?;
        let syntax = grammar.syntax(start);
        let tokens = syntax.tokens();
        let mut angles = 0usize;
        let mut groups = 0usize;
        let bounds_start = tokens.iter().position(|token| {
            match token.kind {
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => groups += 1,
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                    groups = groups.saturating_sub(1)
                }
                TokenKind::Operator if groups == 0 && token.text == "<" => angles += 1,
                TokenKind::Operator if groups == 0 && token.text == ">" => {
                    angles = angles.saturating_sub(1)
                }
                TokenKind::Where if groups == 0 && angles == 1 => return true,
                _ => {}
            }
            false
        });
        let mut bounds = syntax.clone();
        bounds.token_range = bounds_start
            .map_or(syntax.token_range.end..syntax.token_range.end, |offset| {
                syntax.token_range.start + offset..syntax.token_range.end - 1
            });
        let parameters = patterns
            .iter()
            .map(|pattern| {
                let default = defaults.iter().find(|bound| {
                    pattern.names().first().copied() == Some(bound.parameter.name.as_str())
                });
                crate::TypeParameter {
                    syntax: default
                        .map_or_else(|| pattern.syntax().clone(), |bound| bound.syntax.clone()),
                    pattern: pattern.clone(),
                    default: default.map(|bound| bound.default.clone()),
                }
            })
            .collect();
        Ok(crate::TypeParameters {
            generics: clause.into_generics(syntax.clone(), patterns),
            syntax,
            parameters,
            bounds,
        })
    })
}

/// Reinterprets one macro argument's original tokens as exactly one pattern.
pub fn parse_pattern_fragment(
    syntax: &Syntax,
    grouped: bool,
    next_syntax_id: &mut usize,
) -> Result<Pattern, ParseError> {
    parse_fragment(syntax, grouped, next_syntax_id, |grammar| {
        grammar.parse_pattern()
    })
}

/// Reinterprets quotation contents as a pattern template, permitting splices.
pub fn parse_pattern_template_fragment(
    syntax: &Syntax,
    next_syntax_id: &mut usize,
) -> Result<Pattern, ParseError> {
    parse_fragment(syntax, false, next_syntax_id, |grammar| {
        grammar.quote_depth += 1;
        grammar.parse_pattern()
    })
}

/// Reinterprets quotation contents as an expression template, permitting splices.
pub fn parse_expression_template_fragment(
    syntax: &Syntax,
    next_syntax_id: &mut usize,
) -> Result<Expression, ParseError> {
    parse_fragment(syntax, false, next_syntax_id, |grammar| {
        grammar.quote_depth += 1;
        grammar.parse_expression()
    })
}

/// Reinterprets original tokens as exactly one expression.
pub fn parse_expression_fragment(
    syntax: &Syntax,
    next_syntax_id: &mut usize,
) -> Result<Expression, ParseError> {
    parse_fragment(syntax, false, next_syntax_id, |grammar| {
        grammar.parse_expression()
    })
}

/// Reinterprets original tokens as exactly one modifier invocation.
pub fn parse_modifier_fragment(
    syntax: &Syntax,
    next_syntax_id: &mut usize,
) -> Result<ModifierInvocation, ParseError> {
    parse_fragment(syntax, false, next_syntax_id, |grammar| {
        grammar.parse_modifier_or_doc(false)
    })
}

/// Reinterprets original tokens as exactly one item.
pub fn parse_item_fragment(
    syntax: &Syntax,
    next_syntax_id: &mut usize,
) -> Result<Item, ParseError> {
    parse_fragment(syntax, false, next_syntax_id, |grammar| {
        grammar.parse_item()
    })
}

/// Reinterprets original tokens as a complete list of zero or more items.
pub fn parse_item_list_fragment(
    syntax: &Syntax,
    next_syntax_id: &mut usize,
) -> Result<Vec<Item>, ParseError> {
    parse_fragment(syntax, false, next_syntax_id, |grammar| {
        let mut items = Vec::new();
        while grammar.peek().is_some() {
            items.push(grammar.parse_item()?);
            grammar.eat(TokenKind::Semicolon);
        }
        Ok(items)
    })
}

fn parse_fragment<T>(
    syntax: &Syntax,
    grouped: bool,
    next_syntax_id: &mut usize,
    parse: impl FnOnce(&mut Grammar) -> Result<T, ParseError>,
) -> Result<T, ParseError> {
    parse_fragment_with(syntax, grouped, next_syntax_id, true, parse).map(|(value, _)| value)
}

/// Parses `syntax` with `parse`, returning the value and how many of the
/// fragment's tokens it consumed. With `complete`, the value must also consume
/// everything but trivia; without it, whatever follows is left unread.
fn parse_fragment_with<T>(
    syntax: &Syntax,
    grouped: bool,
    next_syntax_id: &mut usize,
    complete: bool,
    parse: impl FnOnce(&mut Grammar) -> Result<T, ParseError>,
) -> Result<(T, usize), ParseError> {
    let all_tokens = &syntax.tokens;
    let (source, line_starts, start) = fragment_source(all_tokens);
    let mut tokens = syntax.tokens().to_vec();
    let mut first = syntax.token_range().start;
    if grouped {
        let opening = tokens
            .iter()
            .position(|token| !token.kind.is_trivia())
            .filter(|index| tokens[*index].kind == TokenKind::LParen)
            .ok_or_else(|| fragment_error(syntax, "expected grouped syntax argument"))?;
        let last = tokens
            .iter()
            .rposition(|token| !token.kind.is_trivia())
            .filter(|index| tokens[*index].kind == TokenKind::RParen)
            .ok_or_else(|| fragment_error(syntax, "expected grouped syntax argument"))?;
        tokens = tokens[opening + 1..last].to_vec();
        first += opening + 1;
    }
    let source_name = match &syntax.span {
        Span::User { source, .. } => source.clone(),
        Span::Compiler => None,
    };
    let mut grammar = Grammar::with_line_starts(
        Arc::from(tokens),
        source,
        line_starts,
        *next_syntax_id,
        source_name,
    );
    grammar.start = start;
    grammar.source_len = start.offset + grammar.source.len();
    grammar.first_line_column = match column_within(all_tokens, first) {
        (column, true) => column,
        // The line starts before the stream does.
        (column, false) => column + start.column - 1,
    };
    let value = parse(&mut grammar);
    grammar.check_tab_indentation()?;
    let value = value?;
    if complete && grammar.peek().is_some() {
        return Err(grammar.error("expected one complete syntax argument"));
    }
    *next_syntax_id = grammar.next_syntax_id;
    Ok((value, grammar.position))
}

/// Reads one expression from the front of `syntax` and reports how many of its
/// tokens it used, leaving whatever follows unread. Unlike
/// [`parse_expression_fragment`], the value need not be the whole fragment; it
/// is the longest expression the grammar accepts from the first token.
pub fn parse_expression_prefix(
    syntax: &Syntax,
    next_syntax_id: &mut usize,
) -> Result<(Expression, usize), ParseError> {
    parse_fragment_with(syntax, false, next_syntax_id, false, |grammar| {
        grammar.parse_expression()
    })
}

/// Reads one type from the front of `syntax`; see [`parse_expression_prefix`].
pub fn parse_type_prefix(
    syntax: &Syntax,
    next_syntax_id: &mut usize,
) -> Result<(Type, usize), ParseError> {
    parse_fragment_with(syntax, false, next_syntax_id, false, |grammar| {
        grammar.parse_type()
    })
}

/// Reads one pattern from the front of `syntax`; see [`parse_expression_prefix`].
pub fn parse_pattern_prefix(
    syntax: &Syntax,
    next_syntax_id: &mut usize,
) -> Result<(Pattern, usize), ParseError> {
    parse_fragment_with(syntax, false, next_syntax_id, false, |grammar| {
        grammar.parse_pattern()
    })
}

/// Reads one item from the front of `syntax`; see [`parse_expression_prefix`].
pub fn parse_item_prefix(
    syntax: &Syntax,
    next_syntax_id: &mut usize,
) -> Result<(Item, usize), ParseError> {
    parse_fragment_with(syntax, false, next_syntax_id, false, |grammar| {
        grammar.parse_item()
    })
}

/// Reads one modifier invocation from the front of `syntax`; see
/// [`parse_expression_prefix`].
pub fn parse_modifier_prefix(
    syntax: &Syntax,
    next_syntax_id: &mut usize,
) -> Result<(ModifierInvocation, usize), ParseError> {
    parse_fragment_with(syntax, false, next_syntax_id, false, |grammar| {
        grammar.parse_modifier_or_doc(true)
    })
}

/// Reads one type declaration body from the front of `syntax`; see
/// [`parse_expression_prefix`].
pub fn parse_type_body_prefix(
    syntax: &Syntax,
    next_syntax_id: &mut usize,
) -> Result<(TypeBody, usize), ParseError> {
    parse_fragment_with(syntax, false, next_syntax_id, false, |grammar| {
        grammar.parse_type_body()
    })
}

/// Fragment parses that recently ran over one backing token stream, with the
/// source text and line table reconstructed from it, and where it starts.
type FragmentSources = Vec<(Weak<[SyntaxToken]>, Arc<str>, Arc<[usize]>, StreamStart)>;

thread_local! {
    static FRAGMENT_SOURCES: RefCell<FragmentSources> = const { RefCell::new(Vec::new()) };
}

/// Streams whose reconstructed source stays cached per thread. Macro
/// expansion re-parses many fragments of the same few files in turn.
const FRAGMENT_SOURCE_CACHE: usize = 16;

/// Returns the source text and line table of a fragment's whole backing token
/// stream, and where that stream starts. Token spans index into the text from
/// the stream's start, so every fragment parse needs it, but rebuilding it
/// scans the entire stream; macro argument matching parses thousands of
/// fragments of the same file, so the result is cached. A stream with no
/// recorded start is taken to be a whole file.
fn fragment_source(tokens: &Arc<[SyntaxToken]>) -> (Arc<str>, Arc<[usize]>, StreamStart) {
    let stream = Arc::downgrade(tokens);
    FRAGMENT_SOURCES.with_borrow_mut(|cache| {
        if let Some(index) = cache
            .iter()
            .position(|(cached, ..)| Weak::ptr_eq(cached, &stream))
        {
            let entry = cache.remove(index);
            let found = (Arc::clone(&entry.1), Arc::clone(&entry.2), entry.3);
            cache.push(entry);
            return found;
        }
        let source = tokens
            .iter()
            .map(|token| token.text.as_str())
            .collect::<String>();
        let line_table = Arc::from(line_starts(&source));
        let source = Arc::from(source);
        cache.retain(|(stream, ..)| stream.strong_count() > 0);
        if cache.len() >= FRAGMENT_SOURCE_CACHE {
            cache.remove(0);
        }
        let start = stream_start(tokens).unwrap_or(StreamStart::FILE);
        cache.push((stream, Arc::clone(&source), Arc::clone(&line_table), start));
        (source, line_table, start)
    })
}

fn fragment_error(syntax: &Syntax, message: &'static str) -> ParseError {
    let (offset, location) = match &syntax.span {
        Span::User {
            range, location, ..
        } => (
            range.start,
            location.unwrap_or(SourceLocation { line: 1, column: 1 }),
        ),
        Span::Compiler => (0, SourceLocation { line: 1, column: 1 }),
    };
    ParseError {
        offset,
        location,
        message: message.to_owned(),
    }
}

#[derive(Clone)]
struct Grammar {
    tokens: Arc<[SyntaxToken]>,
    position: usize,
    source: Arc<str>,
    source_len: usize,
    line_starts: Arc<[usize]>,
    next_syntax_id: usize,
    newline_terminates_expression: bool,
    newline_terminates_type: bool,
    any_newline_terminates_type: bool,
    /// First token of the innermost newline-separated statement or member. A
    /// line indented past its column continues that statement.
    statement_anchor: Option<usize>,
    /// Column of this grammar's first token within its source line, for
    /// fragments that begin partway through a line.
    first_line_column: usize,
    /// Where `source` starts in the file its tokens' spans index.
    start: StreamStart,
    /// The first line-start token whose column was compared while its line,
    /// or its statement's line, was indented with a tab.
    tab_indentation: Cell<Option<usize>>,
    /// Every token that began a newline-separated statement or member, shared
    /// with speculative clones so cloning stays cheap.
    statement_starts: Rc<RefCell<Vec<usize>>>,
    conversion_target: bool,
    brace_terminates_expression: bool,
    macro_punctuation_arguments: bool,
    angle_syntax_arguments: bool,
    quote_depth: usize,
    source_name: Option<Arc<str>>,
    /// Token indices of every `<` and `>` that delimit type arguments or type
    /// declaration parameters, shared with speculative clones like
    /// `statement_starts`.
    type_brackets: Rc<RefCell<Vec<usize>>>,
}

const NOMINAL_PATTERN_ANNOTATION_ERROR: &str =
    "only a single parenthesized nominal pattern can be annotated, as in `(Box value): Box I32`";

impl Grammar {
    /// Creates a grammar cursor over `tokens` with the given syntax metadata.
    fn new(
        tokens: Arc<[SyntaxToken]>,
        source: Arc<str>,
        next_syntax_id: usize,
        source_name: Option<Arc<str>>,
    ) -> Self {
        let line_starts = Arc::from(line_starts(&source));
        Self::with_line_starts(tokens, source, line_starts, next_syntax_id, source_name)
    }

    /// Creates a grammar cursor over `tokens` reusing an already computed line
    /// table for `source`, so re-parsing part of a large source stays cheap.
    fn with_line_starts(
        tokens: Arc<[SyntaxToken]>,
        source: Arc<str>,
        line_starts: Arc<[usize]>,
        next_syntax_id: usize,
        source_name: Option<Arc<str>>,
    ) -> Self {
        let source_len = source.len();
        Self {
            tokens,
            position: 0,
            source,
            source_len,
            line_starts,
            next_syntax_id,
            newline_terminates_expression: false,
            newline_terminates_type: false,
            any_newline_terminates_type: false,
            statement_anchor: None,
            first_line_column: 0,
            start: StreamStart::FILE,
            tab_indentation: Cell::new(None),
            statement_starts: Rc::default(),
            conversion_target: false,
            brace_terminates_expression: false,
            macro_punctuation_arguments: false,
            angle_syntax_arguments: false,
            quote_depth: 0,
            source_name,
            type_brackets: Rc::default(),
        }
    }

    /// Parses all top-level items and returns the completed module.
    fn parse_source_file(mut self) -> Result<Module, ParseError> {
        let module = self.parse_module_items();
        self.check_tab_indentation()?;
        module
    }

    fn parse_module_items(&mut self) -> Result<Module, ParseError> {
        let start = self.position;
        let (declaration_syntax, docs, visibility, modifiers) =
            self.parse_current_module_declaration()?;
        let mut items = Vec::new();
        while self.peek().is_some() {
            if self.starts_current_module_declaration() {
                return Err(self.error(
                    "the current module declaration must be the first declaration in a module",
                ));
            }
            items.push(self.parse_item()?);
            self.eat(TokenKind::Semicolon);
        }
        self.position = self.tokens.len();
        Ok(Module {
            syntax: self.syntax(start),
            declaration_syntax,
            docs,
            visibility,
            modifiers,
            items,
        })
    }

    fn starts_current_module_declaration(&mut self) -> bool {
        let saved = self.position;
        let result = (|| {
            let _ = self.doc_comment_modifiers(saved);
            while self.at(TokenKind::At) {
                self.parse_modifier_invocation().ok()?;
            }
            if self.eat(TokenKind::Pub) {
                self.parse_visibility_after_pub().ok()?;
            }
            let mod_token = self.expect(TokenKind::Mod, "expected `mod`").ok()?;
            let next = self.next_non_trivia(self.position);
            let newline = self
                .source_text(
                    mod_token.span.end
                        ..self
                            .tokens
                            .get(next)
                            .map_or(mod_token.span.end, |token| token.span.start),
                )
                .contains('\n');
            if !newline && self.peek() == Some(TokenKind::Identifier) {
                return None;
            }
            Some(true)
        })()
        .unwrap_or(false);
        self.position = saved;
        result
    }

    fn parse_current_module_declaration(&mut self) -> Result<ModuleDeclaration, ParseError> {
        let start = self.position;
        if !self.starts_current_module_declaration() {
            return Ok((None, Vec::new(), Visibility::Private, Vec::new()));
        }
        let mut modifiers = self.doc_comment_modifiers(start);
        while self.at(TokenKind::At) {
            modifiers.push(self.parse_modifier_invocation()?);
        }
        let visibility = if self.eat(TokenKind::Pub) {
            let (visibility, _) = self.parse_visibility_after_pub()?;
            visibility
        } else {
            Visibility::Private
        };
        let mod_token = self.expect(TokenKind::Mod, "expected `mod`")?;
        let next = self.next_non_trivia(self.position);
        let separated_by_newline = self
            .source_text(
                mod_token.span.end
                    ..self
                        .tokens
                        .get(next)
                        .map_or(mod_token.span.end, |token| token.span.start),
            )
            .contains('\n');
        if self.at(TokenKind::LBrace) && !separated_by_newline {
            return Err(self.error("a bare current-module declaration cannot have a body"));
        }
        let syntax = self.syntax(start);
        Ok((Some(syntax), Vec::new(), visibility, modifiers))
    }

    /// Parses one top-level item.
    fn parse_item(&mut self) -> Result<Item, ParseError> {
        let previous_anchor = self.anchor_statement(self.position);
        let item = self.parse_anchored_item();
        self.statement_anchor = previous_anchor;
        item
    }

    fn parse_anchored_item(&mut self) -> Result<Item, ParseError> {
        let previous = self.newline_terminates_expression;
        self.newline_terminates_expression = true;
        let item_start = self.position;
        if let Some((modifiers, visibility, expression)) = self.try_parse_macro_call_metadata()? {
            self.newline_terminates_expression = previous;
            return Ok(Item::VisibilityMacroInvocation(Box::new(
                VisibilityMacroInvocation {
                    syntax: self.syntax(item_start),
                    modifiers,
                    visibility,
                    expression,
                },
            )));
        }
        let docs = self.leading_doc_comments(item_start);
        if !docs.is_empty() {
            self.position = self.next_non_trivia(item_start);
            let starts_metadata_call = if self.at(TokenKind::At) {
                true
            } else {
                let checkpoint = self.position;
                let next_syntax_id = self.next_syntax_id;
                let starts_metadata_call = self.eat(TokenKind::Pub)
                    && self.parse_visibility_after_pub().is_ok()
                    && self.peek() == Some(TokenKind::Identifier);
                self.position = checkpoint;
                self.next_syntax_id = next_syntax_id;
                starts_metadata_call
            };
            if !starts_metadata_call {
                let mut item = self.parse_item()?;
                if !attach_parsed_docs(&mut item, docs) {
                    return Err(self.error("documentation comments require a named declaration"));
                }
                self.newline_terminates_expression = previous;
                return Ok(item);
            }
            self.position = item_start;
        }
        let mut modifiers = self.doc_comment_modifiers(item_start);
        if !modifiers.is_empty() || self.at(TokenKind::At) {
            while self.at(TokenKind::At) {
                modifiers.push(self.parse_modifier_invocation()?);
            }
            // A modifier prefix followed by a macro call is call metadata,
            // rather than a `ModifiedItem`. Declarations retain the existing
            // modifier wrapper and are recognized by their item keyword.
            let item = Box::new(self.parse_item()?);
            self.newline_terminates_expression = previous;
            return Ok(Item::Modified(ModifiedItem {
                syntax: self.syntax(item_start),
                modifiers,
                item,
            }));
        }
        if self.quote_depth > 0 && self.at(TokenKind::Dollar) {
            self.expect(TokenKind::Dollar, "expected `$`")?;
            let name = self
                .expect(
                    TokenKind::Identifier,
                    "expected a visibility splice name after `$`",
                )?
                .text;
            let name_end = self.tokens[self.position - 1].span.end;
            let next = self.next_non_trivia(self.position);
            let next_token = self.tokens.get(next);
            let ends_line = self
                .source_text(name_end..next_token.map_or(name_end, |token| token.span.start))
                .contains('\n');
            if ends_line || matches!(self.peek(), None | Some(TokenKind::RBrace)) {
                self.newline_terminates_expression = previous;
                return Ok(Item::ItemSplice(crate::ItemSplice {
                    syntax: self.syntax(item_start),
                    name,
                }));
            }
            let item = Box::new(self.parse_item()?);
            self.newline_terminates_expression = previous;
            return Ok(Item::VisibilitySplice(VisibilitySplice {
                syntax: self.syntax(item_start),
                name,
                item,
            }));
        }
        let (visibility, _) = if self.eat(TokenKind::Pub) {
            self.parse_visibility_after_pub()?
        } else {
            (Visibility::Private, VisibilityKind::Private)
        };
        let item = match self.peek() {
            Some(TokenKind::Extern) => self
                .parse_extern_block(visibility, item_start)
                .map(Item::ExternBlock),
            Some(TokenKind::Macro) => self
                .parse_macro_declaration(visibility, item_start)
                .map(|node| Item::MacroDeclaration(Box::new(node))),
            Some(TokenKind::Trait) => self
                .parse_trait_declaration(visibility, item_start)
                .map(|node| Item::TraitDeclaration(Box::new(node))),
            Some(TokenKind::Impl) if visibility == Visibility::Private => self
                .parse_trait_implementation(item_start)
                .map(|node| Item::TraitImplementation(Box::new(node))),
            Some(TokenKind::Impl) => Err(self.error("trait implementations cannot be public")),
            _ => self.parse_item_with_visibility(visibility, item_start),
        };
        self.newline_terminates_expression = previous;
        item
    }

    /// Attempts to parse a complete metadata-aware macro invocation prefix.
    /// This is speculative so documentation comments interleaved with explicit
    /// modifiers can be kept in one ordered metadata sequence while ordinary
    /// declaration modifiers retain their existing parsing behavior.
    fn try_parse_macro_call_metadata(
        &mut self,
    ) -> Result<Option<(Vec<ModifierInvocation>, VisibilitySyntax, Expression)>, ParseError> {
        let checkpoint = self.position;
        let next_syntax_id = self.next_syntax_id;
        let mut modifiers = Vec::new();
        loop {
            let docs = self.leading_doc_comments(self.position);
            if !docs.is_empty() {
                modifiers.extend(self.doc_comment_modifiers(self.position));
                continue;
            }
            if self.at(TokenKind::At) {
                modifiers.push(self.parse_modifier_invocation()?);
                continue;
            }
            break;
        }
        let visibility_start = self.next_non_trivia(self.position);
        let visibility_kind = if self.eat(TokenKind::Pub) {
            let (_, kind) = self.parse_visibility_after_pub()?;
            kind
        } else {
            VisibilityKind::Private
        };
        if (modifiers.is_empty() && visibility_kind == VisibilityKind::Private)
            || self.peek() != Some(TokenKind::Identifier)
        {
            self.position = checkpoint;
            self.next_syntax_id = next_syntax_id;
            return Ok(None);
        }
        let visibility = if visibility_kind == VisibilityKind::Private {
            VisibilitySyntax {
                syntax: Syntax::compiler(),
                kind: visibility_kind,
            }
        } else {
            VisibilitySyntax {
                syntax: self.syntax(visibility_start),
                kind: visibility_kind,
            }
        };
        let previous_macro_punctuation = self.macro_punctuation_arguments;
        self.macro_punctuation_arguments = true;
        let expression = self.parse_expression();
        self.macro_punctuation_arguments = previous_macro_punctuation;
        let expression = expression?;
        Ok(Some((modifiers, visibility, expression)))
    }

    /// Parses the `pub` visibility modifier after its keyword: either a bare
    /// `pub` or a package-scoped `pub(package)`.
    fn parse_visibility_after_pub(&mut self) -> Result<(Visibility, VisibilityKind), ParseError> {
        // A `(` that does not start `(package)` begins the next syntax, such as
        // the product type in `wrap pub (value: T)`.
        let restricts = self.at(TokenKind::LParen) && {
            let inner = self.next_non_trivia(self.next_non_trivia(self.position) + 1);
            self.tokens
                .get(inner)
                .is_some_and(|token| token.kind == TokenKind::Package || token.text == "repr")
        };
        if !restricts || !self.eat(TokenKind::LParen) {
            return Ok((Visibility::Public, VisibilityKind::Public));
        }
        if self.eat(TokenKind::Package) {
            self.expect(TokenKind::RParen, "expected `)` after `package`")?;
            return Ok((Visibility::Package, VisibilityKind::Package));
        }
        if self.peek_text("repr") {
            return Err(self.error(
                "`pub(repr)` was removed; write representation visibility in the type body, as `type Name wrap pub Type`",
            ));
        }
        Err(self.error("expected `package` or `)` in visibility modifier"))
    }

    /// A modifier read on its own. A fragment holding nothing but a doc
    /// comment reads as the `doc` modifier the comment is before an item, so
    /// a doc modifier written back out as its comment reads the same again.
    ///
    /// With `leading_doc`, as when modifiers are read one after another from
    /// a stream, a doc comment before the next modifier is read first, as its
    /// own `doc` modifier. Otherwise it would be skipped as trivia and lost.
    fn parse_modifier_or_doc(
        &mut self,
        leading_doc: bool,
    ) -> Result<ModifierInvocation, ParseError> {
        if leading_doc || self.peek().is_none() {
            let mut line_start = true;
            for index in self.position..self.tokens.len() {
                let token = &self.tokens[index];
                match token.kind {
                    TokenKind::Newline => line_start = true,
                    TokenKind::Whitespace => {}
                    TokenKind::LineComment => {
                        if line_start
                            && !token.text.starts_with("////")
                            && let Some(doc) = token.text.strip_prefix("///")
                        {
                            let doc = doc.to_owned();
                            // The line break ends the comment, so it stays
                            // with it wherever the modifier is spliced.
                            self.position = index + 1;
                            if self.tokens.get(self.position).map(|token| token.kind)
                                == Some(TokenKind::Newline)
                            {
                                self.position += 1;
                            }
                            return Ok(ModifierInvocation {
                                syntax: self.syntax(index),
                                namespace: None,
                                name: "doc".to_owned(),
                                argument: None,
                                doc: Some(doc),
                            });
                        }
                        line_start = false;
                    }
                    TokenKind::BlockComment => line_start = false,
                    // A doc comment after the next modifier belongs after it.
                    _ => break,
                }
            }
        }
        self.parse_modifier_invocation()
    }

    fn parse_modifier_invocation(&mut self) -> Result<ModifierInvocation, ParseError> {
        let start = self.position;
        self.expect(TokenKind::At, "expected `@`")?;
        let first = self
            .expect(
                TokenKind::Identifier,
                "expected modifier macro name after `@`",
            )?
            .text;
        let (namespace, name) =
            self.parse_qualified_name_from(first, "expected modifier name after namespace")?;
        let argument = self
            .at(TokenKind::LParen)
            .then(|| self.parse_modifier_argument())
            .transpose()?;
        Ok(ModifierInvocation {
            syntax: self.syntax(start),
            namespace,
            name,
            argument,
            doc: None,
        })
    }

    fn parse_modifier_argument(&mut self) -> Result<ModifierArgument, ParseError> {
        let start = self.position;
        let next_syntax_id = self.next_syntax_id;
        self.expect(TokenKind::LParen, "expected `(` after modifier name")?;
        let expression = self.parse_expression();
        if let Ok(expression) = expression
            && self.at(TokenKind::RParen)
        {
            self.expect(TokenKind::RParen, "expected `)` after modifier argument")?;
            return Ok(ModifierArgument {
                syntax: self.syntax(start),
                expression: Some(expression),
            });
        }
        self.position = start;
        self.next_syntax_id = next_syntax_id;
        let Expression::SyntaxArgument(argument) = self.parse_syntax_argument()? else {
            unreachable!("syntax argument parser must produce a syntax argument")
        };
        Ok(ModifierArgument {
            syntax: argument.syntax,
            expression: None,
        })
    }

    /// Parses a declaration member's leading `///` comments and its
    /// `@modifier` invocations, which follow them.
    fn parse_member_modifiers(
        &mut self,
        start: usize,
    ) -> Result<(Vec<String>, Vec<ModifierInvocation>), ParseError> {
        let docs = self.leading_doc_comments(start);
        let mut modifiers = Vec::new();
        while self.at(TokenKind::At) {
            modifiers.push(self.parse_modifier_invocation()?);
        }
        Ok((docs, modifiers))
    }

    fn parse_submodule(
        &mut self,
        visibility: Visibility,
        start: usize,
    ) -> Result<Submodule, ParseError> {
        self.expect(TokenKind::Mod, "expected `mod`")?;
        let name = self.parse_quoted_identifier("expected submodule name")?;
        self.expect(TokenKind::LBrace, "expected `{` after submodule name")?;
        let module_start = self.position;
        let (declaration_syntax, docs, module_visibility, modifiers) =
            self.parse_current_module_declaration()?;
        let mut items = Vec::new();
        while self.peek().is_some() && !self.at(TokenKind::RBrace) {
            if self.starts_current_module_declaration() {
                return Err(self.error(
                    "the current module declaration must be the first declaration in a module",
                ));
            }
            items.push(self.parse_item()?);
            self.eat(TokenKind::Semicolon);
        }
        if self.peek().is_none() {
            return Err(self.error("expected `}` after submodule items"));
        }
        let module = Module {
            syntax: self.syntax(module_start),
            declaration_syntax,
            docs,
            visibility: module_visibility,
            modifiers,
            items,
        };
        self.expect(TokenKind::RBrace, "expected `}` after submodule items")?;
        Ok(Submodule {
            syntax: self.syntax(start),
            docs: Vec::new(),
            visibility,
            name,
            module,
            companion: false,
            generics_syntax: None,
            type_parameters: Vec::new(),
            trait_bounds: Vec::new(),
            subtype_bounds: Vec::new(),
            equality_bounds: Vec::new(),
            sized_relaxations: Vec::new(),
            companion_target: None,
        })
    }

    fn parse_companion(&mut self, start: usize) -> Result<Submodule, ParseError> {
        self.expect(TokenKind::Companion, "expected `companion`")?;
        let generics_start = self.position;
        let (
            type_parameters,
            WhereClause {
                trait_bounds,
                subtype_bounds,
                equality_bounds,
                sized_relaxations,
            },
        ) = self.parse_bracketed_generics()?;
        let generics_syntax = self.annotation_syntax(generics_start, 1);
        self.reject_effect_parameters(&type_parameters, "companion declarations")?;
        let target = self.parse_type()?;
        // A structural target, such as `(Ok T | E)`, has no name of its own;
        // its written form names the block.
        let name = companion_target_name(&target).unwrap_or_else(|| target.to_string());
        if !matches!(target, Type::Named(_))
            && type_parameters
                .iter()
                .any(|parameter| parameter.names().contains(&name.as_str()))
        {
            return Err(self.error(
                "a companion target must be a named type, a type alias, a structural type, \
                 or one of the companion's own type parameters",
            ));
        }
        self.expect(TokenKind::LBrace, "expected `{` after companion target")?;
        let module_start = self.position;
        let (declaration_syntax, docs, module_visibility, modifiers) =
            self.parse_current_module_declaration()?;
        let mut items = Vec::new();
        while self.peek().is_some() && !self.at(TokenKind::RBrace) {
            if self.starts_current_module_declaration() {
                return Err(self.error(
                    "the current module declaration must be the first declaration in a module",
                ));
            }
            items.push(self.parse_item()?);
            self.eat(TokenKind::Semicolon);
        }
        if self.peek().is_none() {
            return Err(self.error("expected `}` after companion items"));
        }
        let module = Module {
            syntax: self.syntax(module_start),
            declaration_syntax,
            docs,
            visibility: module_visibility,
            modifiers,
            items,
        };
        self.expect(TokenKind::RBrace, "expected `}` after companion items")?;
        Ok(Submodule {
            syntax: self.syntax(start),
            docs: Vec::new(),
            visibility: Visibility::Public,
            name,
            module,
            companion: true,
            generics_syntax: Some(generics_syntax),
            type_parameters,
            trait_bounds,
            subtype_bounds,
            equality_bounds,
            sized_relaxations,
            companion_target: Some(target),
        })
    }

    fn parse_macro_declaration(
        &mut self,
        visibility: Visibility,
        start: usize,
    ) -> Result<MacroDeclaration, ParseError> {
        self.expect(TokenKind::Macro, "expected `macro`")?;
        let modifier = self.eat(TokenKind::At);
        let name = self
            .expect(TokenKind::Identifier, "expected macro name")?
            .text;
        let modifier_vocabulary = if self.at(TokenKind::Identifier)
            && self.tokens[self.next_non_trivia(self.position)].text == "modifiers"
        {
            self.eat(TokenKind::Identifier);
            if modifier {
                return Err(self.error("modifier macros cannot declare a modifier vocabulary"));
            }
            self.expect(TokenKind::LParen, "expected `(` after `modifiers`")?;
            let mut entries = Vec::new();
            while !self.at(TokenKind::RParen) {
                let entry_start = self.position;
                self.expect(TokenKind::At, "expected `@` before vocabulary name")?;
                let name = self
                    .expect(TokenKind::Identifier, "expected modifier name")?
                    .text;
                let argument = if self.eat(TokenKind::LParen) {
                    let argument = self.parse_type()?;
                    self.expect(
                        TokenKind::RParen,
                        "expected `)` after modifier argument type",
                    )?;
                    Some(argument)
                } else {
                    None
                };
                if entries
                    .iter()
                    .any(|entry: &ModifierVocabularyEntry| entry.name == name)
                {
                    return Err(self.error("duplicate modifier vocabulary name"));
                }
                entries.push(ModifierVocabularyEntry {
                    syntax: self.syntax(entry_start),
                    name,
                    argument,
                });
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            self.expect(TokenKind::RParen, "expected `)` after modifier vocabulary")?;
            Some(entries)
        } else {
            None
        };
        let mut type_parameters = Vec::new();
        let mut trait_bounds = Vec::new();
        let mut subtype_bounds = Vec::new();
        let mut equality_bounds = Vec::new();
        let mut sized_relaxations = Vec::new();
        let annotation = if self.eat(TokenKind::Colon) {
            let previous = self.newline_terminates_type;
            self.newline_terminates_type = true;
            let (parameters, clause) = self.parse_bracketed_generics()?;
            self.reject_effect_parameters(&parameters, "macro declarations")?;
            type_parameters = parameters;
            trait_bounds = clause.trait_bounds;
            subtype_bounds = clause.subtype_bounds;
            equality_bounds = clause.equality_bounds;
            sized_relaxations = clause.sized_relaxations;
            let annotation = self.parse_type();
            self.newline_terminates_type = previous;
            Some(annotation?)
        } else {
            None
        };
        let value = if self.eat(TokenKind::Equals) {
            Some(self.parse_macro_value()?)
        } else {
            None
        };
        Ok(MacroDeclaration {
            syntax: self.syntax(start),
            docs: Vec::new(),
            visibility,
            name,
            modifier,
            modifier_vocabulary,
            type_parameters,
            trait_bounds,
            subtype_bounds,
            equality_bounds,
            sized_relaxations,
            annotation,
            value,
        })
    }

    /// Parses a macro declaration's value: a parameter list whose slots are
    /// separated by `;`, a single `=>`, and then the macro body
    /// (`quote`/`parse_quote`, a `match`, a block, or a bare syntax
    /// expression). Multiple parameters are written `(a; b) => body`, not as a
    /// curried `a => b => body` chain, so a body that itself parses as a bare
    /// function is rejected as the old curried spelling.
    fn parse_macro_value(&mut self) -> Result<Expression, ParseError> {
        let start = self.position;
        let pattern = self.parse_top_level_parameter_pattern()?;
        let patterns = match &pattern {
            Pattern::Product(product) if product.slotted => product.elements.iter().collect(),
            pattern => vec![pattern],
        };
        if self.at(TokenKind::Star) {
            return Err(self.error("juxtaposed parameters are now written `(a; b) => body`"));
        }
        for pattern in patterns {
            if parameter_has_nested_mutable(pattern) {
                return Err(self.error(
                    "`mut` is only allowed on a whole parameter binding or a direct element of a \
                     top-level product parameter",
                ));
            }
            if parameter_has_nested_move(pattern) {
                return Err(self.error(
                    "`move` is only allowed on a whole parameter binding or a direct element of a \
                     top-level product parameter",
                ));
            }
        }
        self.expect(TokenKind::FatArrow, "expected `=>` before the macro body")?;
        let body_start = self.next_non_trivia(self.position);
        let body = self.parse_expression()?;
        if macro_body_is_bare_function(&body) {
            let offset = self
                .tokens
                .get(body_start)
                .map_or(self.source_len, |token| token.span.start);
            return Err(ParseError {
                offset,
                location: self.location(offset),
                message: "macro parameters use slots; write `(a; b) => body` \
                          instead of a curried `a => b => body`"
                    .to_owned(),
            });
        }
        Ok(Expression::Function(Box::new(FunctionExpression {
            syntax: self.syntax(start),
            generics: None,
            pattern,
            effect_lower_bound: None,
            body: Box::new(body),
        })))
    }

    fn parse_trait_declaration(
        &mut self,
        visibility: Visibility,
        start: usize,
    ) -> Result<TraitDeclaration, ParseError> {
        self.expect(TokenKind::Trait, "expected `trait`")?;
        let name = self
            .expect(TokenKind::Identifier, "expected trait name")?
            .text;
        let (type_parameters, default_bounds) = self.parse_juxtaposed_type_parameters()?;
        if type_parameters.is_empty() {
            return Err(self.error("expected at least one trait type parameter"));
        }
        let WhereClause {
            trait_bounds: prerequisites,
            subtype_bounds,
            equality_bounds,
            sized_relaxations,
        } = self.parse_where_clause()?;
        let mut associated_types = Vec::new();
        self.expect(TokenKind::LBrace, "expected `{` before trait members")?;
        let mut members = Vec::new();
        let previous_anchor = self.statement_anchor;
        while !self.at(TokenKind::RBrace) {
            if self.peek().is_none() {
                return Err(self.error("unterminated trait declaration"));
            }
            let member_start = self.position;
            self.anchor_statement(member_start);
            let (docs, modifiers) = self.parse_member_modifiers(member_start)?;
            if self.at(TokenKind::Type) {
                self.bump_token();
                let associated_name = self
                    .expect(TokenKind::Identifier, "expected associated type name")?
                    .text;
                let previous = self.newline_terminates_type;
                let previous_any = self.any_newline_terminates_type;
                self.newline_terminates_type = true;
                self.any_newline_terminates_type = true;
                let clause = self.parse_where_clause();
                self.newline_terminates_type = previous;
                self.any_newline_terminates_type = previous_any;
                let clause = clause?;
                if let Some(relaxation) = clause
                    .sized_relaxations
                    .iter()
                    .find(|relaxation| relaxation.parameter.name != associated_name)
                {
                    let offset = relaxation.syntax.span.to_range().start;
                    return Err(ParseError {
                        offset,
                        location: self.location(offset),
                        message: format!(
                            "`?Sized` in an associated type's `where` clause must name `{associated_name}`"
                        ),
                    });
                }
                associated_types.push(AssociatedTypeDeclaration {
                    syntax: self.syntax(member_start),
                    modifiers,
                    docs,
                    name: associated_name,
                    trait_bounds: clause.trait_bounds,
                    subtype_bounds: clause.subtype_bounds,
                    equality_bounds: clause.equality_bounds,
                    sized_relaxations: clause.sized_relaxations,
                });
                self.eat(TokenKind::Semicolon);
                continue;
            }
            let member_name = self
                .expect(TokenKind::Identifier, "expected trait member name")?
                .text;
            self.expect(TokenKind::Colon, "expected `:` after trait member name")?;
            let previous = self.newline_terminates_type;
            self.newline_terminates_type = true;
            let annotation = self.parse_type();
            self.newline_terminates_type = previous;
            let annotation = annotation?;
            let default = if self.eat(TokenKind::Equals) {
                Some(self.parse_expression()?)
            } else {
                None
            };
            members.push(TraitMember {
                syntax: self.syntax(member_start),
                modifiers,
                docs,
                name: member_name,
                annotation,
                default,
                track_caller: false,
            });
            self.eat(TokenKind::Semicolon);
        }
        self.statement_anchor = previous_anchor;
        self.expect(TokenKind::RBrace, "expected `}` after trait members")?;
        Ok(TraitDeclaration {
            syntax: self.syntax(start),
            docs: Vec::new(),
            visibility,
            name,
            type_parameters,
            associated_types,
            prerequisites,
            subtype_bounds,
            equality_bounds,
            sized_relaxations,
            default_bounds,
            members,
        })
    }

    /// Parses the unified `where` clause shared by every generic-parameter
    /// header: trait bounds, subtype bounds, associated-type equalities, and
    /// `?Sized` relaxations, as a flat comma-separated list in any order.
    /// Returns empty lists when no
    /// `where` keyword is present.
    fn parse_where_clause(&mut self) -> Result<WhereClause, ParseError> {
        let mut clause = WhereClause::default();
        if !self.eat(TokenKind::Where) {
            return Ok(clause);
        }
        loop {
            let start = self.position;
            if self.eat_operator("?") {
                let bound = self
                    .expect(TokenKind::Identifier, "expected `Sized` after `?`")?
                    .text;
                if bound != "Sized" {
                    return Err(self.error("only the implicit `Sized` bound may be relaxed"));
                }
                let name_start = self.position;
                let name = self
                    .expect(
                        TokenKind::Identifier,
                        "expected compile-time parameter after `?Sized`",
                    )?
                    .text;
                let syntax = self.syntax(start);
                clause.sized_relaxations.push(SizedRelaxation {
                    syntax,
                    parameter: NamedType {
                        syntax: self.syntax(name_start),
                        namespace: None,
                        name,
                    },
                });
            } else {
                let saved = self.position;
                let left = self.parse_type_union()?;
                if self.eat_operator("==") {
                    let right = self.parse_type_union()?;
                    clause.equality_bounds.push(EqualityBound {
                        syntax: self.syntax(start),
                        left,
                        right,
                    });
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                    continue;
                }
                self.position = saved;
                let first = self
                    .expect(TokenKind::Identifier, "expected constraint")?
                    .text;
                if self.at_operator("<:") {
                    self.eat_operator("<:");
                    let supertype = self.parse_type_union()?;
                    let syntax = self.syntax(start);
                    clause.subtype_bounds.push(SubtypeBound {
                        syntax: syntax.clone(),
                        parameter: NamedType {
                            syntax,
                            namespace: None,
                            name: first,
                        },
                        supertype,
                    });
                } else {
                    let (namespace, name) =
                        self.parse_qualified_name_from(first, "expected trait name")?;
                    if !self.starts_type_atom() {
                        return Err(self.error("expected trait bound arguments"));
                    }
                    let arguments = split_trait_arguments(self.parse_type_union()?);
                    let syntax = self.syntax(start);
                    clause.trait_bounds.push(TraitBound {
                        syntax: syntax.clone(),
                        trait_name: NamedType {
                            syntax,
                            namespace,
                            name,
                        },
                        arguments,
                    });
                }
            }
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        Ok(clause)
    }

    fn parse_trait_implementation(
        &mut self,
        start: usize,
    ) -> Result<TraitImplementation, ParseError> {
        self.expect(TokenKind::Impl, "expected `impl`")?;
        let (
            type_parameters,
            WhereClause {
                trait_bounds,
                subtype_bounds,
                equality_bounds,
                sized_relaxations,
            },
        ) = self.parse_bracketed_generics()?;
        let negative = self.eat(TokenKind::Bang);
        // Negative implementations have no methods and can quantify the effect
        // row of affine opaque types such as Coroutine{E} T.
        if !negative {
            self.reject_effect_parameters(&type_parameters, "trait implementations")?;
        }
        let trait_start = self.position;
        let first = self
            .expect(TokenKind::Identifier, "expected trait name")?
            .text;
        let (namespace, name) =
            self.parse_qualified_name_from(first, "expected trait name after namespace")?;
        let trait_name = NamedType {
            syntax: self.syntax(trait_start),
            namespace,
            name,
        };
        let arguments = split_trait_arguments(self.parse_type()?);
        self.expect(
            TokenKind::LBrace,
            "expected `{` before implementation members",
        )?;
        let mut members = Vec::new();
        let mut associated_types = Vec::new();
        let previous_anchor = self.statement_anchor;
        while !self.at(TokenKind::RBrace) {
            if self.peek().is_none() {
                return Err(self.error("unterminated trait implementation"));
            }
            let member_start = self.position;
            self.anchor_statement(member_start);
            let (docs, modifiers) = self.parse_member_modifiers(member_start)?;
            if self.at(TokenKind::Type) {
                self.bump_token();
                let associated_name = self
                    .expect(TokenKind::Identifier, "expected associated type name")?
                    .text;
                self.expect(TokenKind::Equals, "expected `=` after associated type name")?;
                let previous = self.newline_terminates_type;
                let previous_any = self.any_newline_terminates_type;
                self.newline_terminates_type = true;
                self.any_newline_terminates_type = true;
                let value = self.parse_type();
                self.newline_terminates_type = previous;
                self.any_newline_terminates_type = previous_any;
                associated_types.push(AssociatedTypeBinding {
                    syntax: self.syntax(member_start),
                    modifiers,
                    docs,
                    name: associated_name,
                    value: value?,
                });
                self.eat(TokenKind::Semicolon);
                continue;
            }
            let name = self
                .expect(TokenKind::Identifier, "expected implementation member name")?
                .text;
            self.expect(
                TokenKind::Equals,
                "expected `=` after implementation member name",
            )?;
            let value = self.parse_expression()?;
            members.push(ImplementationMember {
                syntax: self.syntax(member_start),
                modifiers,
                docs,
                name,
                value,
            });
            self.eat(TokenKind::Semicolon);
        }
        self.statement_anchor = previous_anchor;
        self.expect(
            TokenKind::RBrace,
            "expected `}` after implementation members",
        )?;
        Ok(TraitImplementation {
            syntax: self.syntax(start),
            type_parameters,
            trait_bounds,
            subtype_bounds,
            equality_bounds,
            sized_relaxations,
            negative,
            trait_name,
            arguments,
            associated_types,
            members,
        })
    }

    /// Parses one of the item forms supported in a block expression.
    fn parse_block_item(&mut self) -> Result<Item, ParseError> {
        let previous_anchor = self.anchor_statement(self.position);
        let item = self.parse_anchored_block_item();
        self.statement_anchor = previous_anchor;
        item
    }

    fn parse_anchored_block_item(&mut self) -> Result<Item, ParseError> {
        let item_start = self.position;
        let docs = self.leading_doc_comments(item_start);
        if !docs.is_empty() {
            self.position = self.next_non_trivia(item_start);
            if !self.at(TokenKind::At) {
                let mut item = self.parse_block_item()?;
                if !attach_parsed_docs(&mut item, docs) {
                    return Err(self.error("documentation comments require a named declaration"));
                }
                return Ok(item);
            }
            self.position = item_start;
        }
        let mut modifiers = self.doc_comment_modifiers(item_start);
        if !modifiers.is_empty() || self.at(TokenKind::At) {
            while self.at(TokenKind::At) {
                modifiers.push(self.parse_modifier_invocation()?);
            }
            let item = Box::new(self.parse_block_item()?);
            return Ok(Item::Modified(ModifiedItem {
                syntax: self.syntax(item_start),
                modifiers,
                item,
            }));
        }
        if self.at(TokenKind::Pub) {
            return Err(self.error("public items are not supported in block expressions"));
        }
        if matches!(
            self.peek(),
            Some(TokenKind::Extern | TokenKind::Macro | TokenKind::Trait | TokenKind::Impl)
        ) {
            return Err(self.error("unsupported item in block expression"));
        }
        self.parse_item_with_visibility(Visibility::Private, item_start)
    }

    /// Parses an item form shared by source files and block expressions.
    fn parse_item_with_visibility(
        &mut self,
        visibility: Visibility,
        start: usize,
    ) -> Result<Item, ParseError> {
        match self.peek() {
            Some(TokenKind::Let) => self.parse_let_item(visibility, Some(start)),
            Some(TokenKind::Return) if visibility == Visibility::Private => {
                self.parse_return_item(Some(start))
            }
            Some(TokenKind::Break) if visibility == Visibility::Private => {
                self.parse_break_item(Some(start))
            }
            Some(TokenKind::Continue) if visibility == Visibility::Private => {
                self.parse_continue_item(Some(start))
            }
            Some(TokenKind::Def) => self
                .parse_binding(visibility, Some(start))
                .map(|node| Item::Binding(Box::new(node))),
            Some(TokenKind::Const) => self
                .parse_binding(visibility, Some(start))
                .map(|node| Item::Binding(Box::new(node))),
            Some(TokenKind::Mod) => self
                .parse_submodule(visibility, start)
                .map(|node| Item::Submodule(Box::new(node))),
            Some(TokenKind::Companion) if visibility == Visibility::Private => self
                .parse_companion(start)
                .map(|node| Item::Submodule(Box::new(node))),
            Some(TokenKind::Companion) => Err(self.error("companion blocks cannot be public")),
            Some(TokenKind::Type) => self
                .parse_type_declaration(visibility, start)
                .map(|node| Item::TypeDeclaration(Box::new(node))),
            Some(TokenKind::Use) => self
                .parse_use_declaration(visibility, start)
                .map(Item::UseDeclaration),
            _ if visibility == Visibility::Public => {
                Err(self.error("`pub` must modify a declaration"))
            }
            _ => {
                let expression_start = self.position;
                let next_syntax_id = self.next_syntax_id;
                let target = self.parse_expression()?;
                if self.starts_declaration_macro_tail() && matches!(target, Expression::Call(_)) {
                    self.position = expression_start;
                    self.next_syntax_id = next_syntax_id;
                    let previous_macro_punctuation = self.macro_punctuation_arguments;
                    self.macro_punctuation_arguments = true;
                    let expression = self.parse_expression();
                    self.macro_punctuation_arguments = previous_macro_punctuation;
                    return expression.map(Item::Expression);
                }
                if self.eat(TokenKind::Equals) {
                    let value = self.parse_expression()?;
                    Ok(Item::Assignment(Box::new(Assignment {
                        syntax: self.syntax(start),
                        target,
                        value,
                    })))
                } else {
                    Ok(Item::Expression(target))
                }
            }
        }
    }

    fn parse_return_item(&mut self, start: Option<usize>) -> Result<Item, ParseError> {
        let start = start.unwrap_or(self.position);
        self.expect(TokenKind::Return, "expected `return`")?;
        if self.has_newline_before_next_token() {
            return Err(self.error("expected expression after `return`"));
        }
        let value = self.parse_expression()?;
        Ok(Item::Return(Box::new(ReturnItem {
            syntax: self.syntax(start),
            value,
        })))
    }

    fn parse_break_item(&mut self, start: Option<usize>) -> Result<Item, ParseError> {
        let start = start.unwrap_or(self.position);
        self.expect(TokenKind::Break, "expected `break`")?;
        let value = if self.has_newline_before_next_token()
            || matches!(
                self.peek(),
                None | Some(TokenKind::Semicolon | TokenKind::RBrace)
            ) {
            None
        } else {
            Some(self.parse_expression()?)
        };
        Ok(Item::Break(Box::new(BreakItem {
            syntax: self.syntax(start),
            value,
        })))
    }

    fn parse_continue_item(&mut self, start: Option<usize>) -> Result<Item, ParseError> {
        let start = start.unwrap_or(self.position);
        self.expect(TokenKind::Continue, "expected `continue`")?;
        if !self.has_newline_before_next_token()
            && !matches!(
                self.peek(),
                None | Some(TokenKind::Semicolon | TokenKind::RBrace)
            )
        {
            return Err(self.error("expected an item boundary after `continue`"));
        }
        Ok(Item::Continue(ContinueItem {
            syntax: self.syntax(start),
        }))
    }

    fn parse_let_item(
        &mut self,
        visibility: Visibility,
        start: Option<usize>,
    ) -> Result<Item, ParseError> {
        let checkpoint = self.position;
        let pattern_start = start.unwrap_or(self.position);
        self.expect(TokenKind::Let, "expected `let`")?;
        if self.at(TokenKind::Signal) {
            self.position = checkpoint;
            return self
                .parse_binding(visibility, start)
                .map(|node| Item::Binding(Box::new(node)));
        }
        if self.at(TokenKind::Bang) {
            return Err(self.error("`let!` was removed; use `match`, or `Try.unwrap`/`Try.expect`"));
        }
        let refutable_kind = if self.eat_operator("?") {
            Some(PatternBindingKind::Propagating)
        } else {
            None
        };
        let pattern = self.parse_pattern()?;
        if pattern_has_move(&pattern) {
            return Err(self.error("`move` is only allowed on a function parameter"));
        }
        if !matches!(pattern, Pattern::Binding(_)) {
            if visibility == Visibility::Public {
                return Err(self.error("destructuring `let` bindings cannot be public"));
            }
            self.expect(
                TokenKind::Equals,
                "expected `=` after destructuring pattern",
            )?;
            let value = self.parse_expression()?;
            return Ok(Item::PatternBinding(Box::new(PatternBinding {
                syntax: self.syntax(pattern_start),
                kind: refutable_kind.unwrap_or(PatternBindingKind::Irrefutable),
                pattern,
                value,
            })));
        }
        if refutable_kind.is_some() {
            return Err(self.error("`let ?` requires a destructuring pattern"));
        }
        self.position = checkpoint;
        self.parse_binding(visibility, start)
            .map(|node| Item::Binding(Box::new(node)))
    }

    /// Parses a namespace, glob, selected, or renamed `use` declaration.
    fn parse_use_declaration(
        &mut self,
        visibility: Visibility,
        start: usize,
    ) -> Result<UseDeclaration, ParseError> {
        self.expect(TokenKind::Use, "expected `use`")?;
        let first = if self.at(TokenKind::Package) {
            self.bump_token().expect("peeked package keyword").text
        } else {
            self.parse_quoted_identifier("expected module path after `use`")?
        };
        let mut path = vec![first];
        while self.at(TokenKind::Dot)
            && matches!(
                self.peek_n(1),
                Some(TokenKind::Identifier | TokenKind::Package)
            )
        {
            self.eat(TokenKind::Dot);
            path.push(if self.at(TokenKind::Package) {
                self.bump_token().expect("peeked package keyword").text
            } else {
                self.parse_value_name("expected module path component after `.`")?
            });
        }
        let kind = if self.has_newline_before_next_token() {
            if path.len() > 1 && !path.iter().all(|part| part == "super") {
                UseKind::Dotted
            } else {
                UseKind::Namespace
            }
        } else if self.at(TokenKind::Dot) && self.peek_n(1) == Some(TokenKind::Star) {
            self.eat(TokenKind::Dot);
            self.eat(TokenKind::Star);
            UseKind::Glob
        } else if self.at(TokenKind::Dot) && self.peek_n(1) == Some(TokenKind::LParen) {
            self.eat(TokenKind::Dot);
            self.eat(TokenKind::LParen);
            let mut names = Vec::new();
            if !self.at(TokenKind::RParen) {
                loop {
                    names.push(self.parse_import_name()?);
                    if !self.eat(TokenKind::Comma) || self.at(TokenKind::RParen) {
                        break;
                    }
                }
            }
            if names.is_empty() {
                return Err(self.error("selected imports require at least one item"));
            }
            self.expect(TokenKind::RParen, "expected `)` after imported items")?;
            UseKind::Selected(names)
        } else if self.eat(TokenKind::As) {
            let item = path
                .pop()
                .ok_or_else(|| self.error("expected imported item before `as`"))?;
            if path.is_empty() {
                return Err(self.error("renamed imports require a module path before the item"));
            }
            let alias = self.parse_value_name("expected import alias after `as`")?;
            UseKind::Renamed { item, alias }
        } else if self.at(TokenKind::Identifier) {
            return Err(self.error("item imports use `.` between the module path and item name"));
        } else if self.at(TokenKind::Dot) {
            return Err(self.error("expected `*` or `(` after `.` in `use` declaration"));
        } else if path.len() > 1 && !path.iter().all(|part| part == "super") {
            UseKind::Dotted
        } else {
            UseKind::Namespace
        };
        Ok(UseDeclaration {
            syntax: self.syntax(start),
            visibility,
            path,
            kind,
        })
    }

    /// Parses an `extern` block and each binding declared within it. Like
    /// trait members, external bindings are written as a bare `name: Type`
    /// — no `let` keyword, since they can never be mutable, signal, generic,
    /// or carry an initializer.
    fn parse_extern_block(
        &mut self,
        visibility: Visibility,
        start: usize,
    ) -> Result<ExternBlock, ParseError> {
        self.expect(TokenKind::Extern, "expected `extern`")?;
        let abi = self
            .expect(TokenKind::String, "expected ABI string after `extern`")?
            .text;
        self.expect(TokenKind::LBrace, "expected `{` after extern ABI")?;
        let mut bindings = Vec::new();
        let previous_anchor = self.statement_anchor;
        while !self.at(TokenKind::RBrace) {
            if self.peek().is_none() {
                return Err(self.error("unterminated extern block"));
            }
            let binding_start = self.position;
            self.anchor_statement(binding_start);
            let (docs, member_modifiers) = self.parse_member_modifiers(binding_start)?;
            let binding_visibility = if self.eat(TokenKind::Pub) {
                self.parse_visibility_after_pub()?.0
            } else {
                Visibility::Private
            };
            let name = self.parse_binding_name()?;
            self.expect(TokenKind::Colon, "expected `:` after external binding name")?;
            let previous = self.newline_terminates_type;
            self.newline_terminates_type = true;
            let annotation = self.parse_type();
            self.newline_terminates_type = previous;
            let annotation = annotation?;
            bindings.push(Binding {
                syntax: self.syntax(binding_start),
                docs,
                member_modifiers,
                visibility: binding_visibility,
                kind: BindingKind::Extern,
                mutable: false,
                signal: false,
                name,
                annotation: Some(annotation),
                companion_target: None,
                companion_generics: None,
                track_caller: false,
                value: None,
            });
            self.eat(TokenKind::Semicolon);
        }
        self.statement_anchor = previous_anchor;
        self.expect(TokenKind::RBrace, "expected `}`")?;
        Ok(ExternBlock {
            syntax: self.syntax(start),
            visibility,
            abi,
            bindings,
        })
    }

    /// Parses a wrapper, alias, singleton, or opaque type declaration.
    ///
    /// The contextual markers `wrap`, `from`, and `opaque` are recognized
    /// only directly after the type name and its parameters, on the same line;
    /// elsewhere they are ordinary identifiers.
    fn parse_type_declaration(
        &mut self,
        visibility: Visibility,
        start: usize,
    ) -> Result<TypeDeclaration, ParseError> {
        self.expect(TokenKind::Type, "expected `type`")?;
        let name_start = self.position;
        let name = self.parse_quoted_identifier("expected type name")?;
        let name_syntax = self.syntax(name_start);
        let effect_parameter = if self.at(TokenKind::LBrace) && !self.has_trivia_before_next_token()
        {
            self.bump_token();
            let parameter_start = self.position;
            let name = self
                .expect(TokenKind::Identifier, "expected one effect parameter")?
                .text;
            if self.eat(TokenKind::Comma) {
                return Err(self.error("type declarations accept exactly one effect parameter"));
            }
            self.expect(TokenKind::RBrace, "expected `}` after effect parameter")?;
            Some(TypeParameterPattern::Effect(EffectParameterBinding {
                syntax: self.syntax(parameter_start),
                name,
            }))
        } else {
            None
        };
        if self.at_operator("<") && self.has_trivia_before_next_token() {
            return Err(self.error(
                "type parameters must immediately follow the type name, as in `type Name<T>`",
            ));
        }
        let (mut type_parameters, clause, default_bounds) =
            self.parse_bracketed_generics_with(true)?;
        if let Some(effect_parameter) = effect_parameter {
            type_parameters.insert(0, effect_parameter);
        }
        if self.at(TokenKind::LBrace) {
            return Err(self.error("effect parameter must appear immediately after the type name"));
        }
        let WhereClause {
            trait_bounds,
            subtype_bounds,
            equality_bounds,
            sized_relaxations,
        } = clause;
        // The clause stays on the declaration's line: a following `with`
        // expression is a separate item, not a dependency clause.
        let mut resource_dependencies =
            if self.at(TokenKind::With) && !self.has_newline_before_next_token() {
                self.bump_token();
                Some(self.parse_effect_set(true)?)
            } else {
                None
            };
        let has_body = !self.has_newline_before_next_token()
            && (self.at(TokenKind::Equals)
                || self.peek_text("opaque")
                || self.peek_text("wrap")
                || self.peek_text("from"));
        if !has_body && !type_parameters.is_empty() {
            return Err(self.error("singleton types cannot have compile-time parameters"));
        }
        if !has_body
            && !self.has_newline_before_next_token()
            && !matches!(
                self.peek(),
                None | Some(
                    TokenKind::RBrace
                        | TokenKind::RParen
                        | TokenKind::RBracket
                        | TokenKind::Semicolon
                        | TokenKind::Comma
                )
            )
        {
            return Err(self.error(
                "expected `<` for type parameters, `with` for resource dependencies, or `=`, `wrap`, `from`, or `opaque` for a type body",
            ));
        }
        let body = if has_body {
            Some(self.parse_type_body()?)
        } else {
            None
        };
        // An alias has no nominal identity of its own, so a dependency clause
        // on it is rejected. Accept it after the underlying type as well, so
        // the diagnostic names the alias rather than leaving `with` dangling.
        if resource_dependencies.is_none()
            && body
                .as_ref()
                .is_some_and(|body| body.kind == TypeBodyKind::Alias)
            && self.at(TokenKind::With)
            && !self.has_newline_before_next_token()
        {
            self.bump_token();
            resource_dependencies = Some(self.parse_effect_set(true)?);
        }
        Ok(TypeDeclaration {
            syntax: self.syntax(start),
            name_syntax,
            docs: Vec::new(),
            recursive_constructor: false,
            syntax_node: false,
            sized_opaque: false,
            visibility,
            body,
            name,
            type_parameters,
            trait_bounds,
            subtype_bounds,
            equality_bounds,
            sized_relaxations,
            default_bounds,
            resource_dependencies,
        })
    }

    /// Parses a type declaration body: `opaque`, `= T` for a transparent alias,
    /// or `wrap T` / `from T` with an optional representation visibility written
    /// before the underlying type (`wrap pub T`, `from pub(package) T`).
    fn parse_type_body(&mut self) -> Result<TypeBody, ParseError> {
        let start = self.position;
        let private_representation = || VisibilitySyntax {
            syntax: Syntax::compiler(),
            kind: VisibilityKind::Private,
        };
        if self.peek_text("opaque") {
            let marker_syntax = self.parse_contextual_marker();
            return Ok(TypeBody {
                syntax: self.syntax(start),
                marker_syntax,
                kind: TypeBodyKind::Opaque,
                representation: private_representation(),
                underlying: None,
            });
        }
        if self.at(TokenKind::Equals) {
            let marker_syntax = self.parse_contextual_marker();
            if self.peek_text("alias") {
                return Err(self.error(
                    "`alias` was removed; a transparent alias is written `type Name<T> = Type`",
                ));
            }
            if self.at(TokenKind::Pub) || self.peek_text("wrap") || self.peek_text("from") {
                return Err(self.error(
                    "`wrap` and `from` follow the type name without `=`, as in `type Name<T> wrap pub Type`",
                ));
            }
            if self.peek_text("opaque") {
                return Err(self.error("an opaque type is written `type Name opaque`, without `=`"));
            }
            let underlying = self.parse_type_declaration_body()?;
            return Ok(TypeBody {
                syntax: self.syntax(start),
                marker_syntax,
                kind: TypeBodyKind::Alias,
                representation: private_representation(),
                underlying: Some(underlying),
            });
        }
        let kind = if self.peek_text("wrap") {
            TypeBodyKind::Wrapper
        } else if self.peek_text("from") {
            TypeBodyKind::From
        } else {
            return Err(self.error("expected `=`, `wrap`, `from`, or `opaque`"));
        };
        let marker_syntax = self.parse_contextual_marker();
        let representation_start = self.position;
        let representation = if self.eat(TokenKind::Pub) {
            let (_, kind) = self.parse_visibility_after_pub()?;
            VisibilitySyntax {
                syntax: self.syntax(representation_start),
                kind,
            }
        } else {
            private_representation()
        };
        let underlying = self.parse_type_declaration_body()?;
        Ok(TypeBody {
            syntax: self.syntax(start),
            marker_syntax,
            kind,
            representation,
            underlying: Some(underlying),
        })
    }

    /// Parses the underlying type of a type declaration body, stopping at a
    /// newline so a following item is not consumed.
    fn parse_type_declaration_body(&mut self) -> Result<Type, ParseError> {
        let previous = self.newline_terminates_type;
        let previous_any = self.any_newline_terminates_type;
        self.newline_terminates_type = true;
        self.any_newline_terminates_type = true;
        let underlying = self.parse_type();
        self.newline_terminates_type = previous;
        self.any_newline_terminates_type = previous_any;
        underlying
    }

    /// Consumes a contextual `=`, `wrap`, `from`, or `opaque` marker and returns
    /// its syntax.
    fn parse_contextual_marker(&mut self) -> Syntax {
        let start = self.position;
        self.bump_token().expect("peeked contextual type marker");
        self.syntax(start)
    }

    /// Parses a `let` or `def` binding with optional type and value.
    fn parse_binding(
        &mut self,
        visibility: Visibility,
        start: Option<usize>,
    ) -> Result<Binding, ParseError> {
        let start = start.unwrap_or(self.position);
        let kind = match self.peek() {
            Some(TokenKind::Let) => {
                self.bump_token();
                BindingKind::Let
            }
            Some(TokenKind::Def) => {
                self.bump_token();
                BindingKind::Def
            }
            Some(TokenKind::Const) => {
                self.bump_token();
                BindingKind::Const
            }
            _ => return Err(self.error("expected `let`, `def`, `const`, `type`, or `extern`")),
        };
        let mutable = self.eat(TokenKind::Mut);
        let signal = self.eat(TokenKind::Signal);
        if mutable && kind != BindingKind::Let {
            return Err(self.error("`mut` is only allowed on `let` bindings"));
        }
        if signal && kind != BindingKind::Let {
            return Err(self.error("`signal` is only allowed on `let` bindings"));
        }
        if mutable && signal {
            return Err(self.error("a signal binding is already writable and cannot also be `mut`"));
        }
        let name = self.parse_binding_name()?;
        if self.at_operator("<") {
            return Err(self.error(format!(
                "compile-time parameters belong to the function value; write `{name} = <T> x: T => …`"
            )));
        }
        let annotation = if self.eat(TokenKind::Colon) {
            Some(())
        } else {
            None
        };
        let annotation = if annotation.is_some() {
            Some(self.parse_type()?)
        } else {
            None
        };
        if matches!(annotation, Some(Type::Forall(_))) && signal {
            return Err(self.error("generic function types are not supported in signal bindings"));
        }
        if matches!(annotation, Some(Type::Forall(_))) && kind == BindingKind::Const {
            return Err(self.error("compile-time parameters are only allowed on `def` bindings"));
        }
        let value = if self.eat(TokenKind::Equals) {
            Some(self.parse_expression()?)
        } else {
            None
        };
        if matches!(&value, Some(Expression::Function(f)) if f.generics.is_some()) {
            if signal {
                return Err(
                    self.error("generic function types are not supported in signal bindings")
                );
            }
            if kind == BindingKind::Const {
                return Err(
                    self.error("compile-time parameters are only allowed on `def` bindings")
                );
            }
        }
        if value.is_none() {
            match kind {
                BindingKind::Const => {
                    return Err(self.error("`const` bindings require an initializer"));
                }
                BindingKind::Let => {
                    return Err(self.error("`let` bindings require an initializer"));
                }
                BindingKind::Def | BindingKind::Extern => {}
            }
        }
        Ok(Binding {
            syntax: self.syntax(start),
            docs: Vec::new(),
            member_modifiers: Vec::new(),
            visibility,
            kind,
            mutable,
            signal,
            name,
            annotation,
            companion_target: None,
            companion_generics: None,
            track_caller: false,
            value,
        })
    }

    /// Parses the bracketed generic-parameter form used by `let`/`def`
    /// bindings, `impl` headers, and `macro` declarations: `<param, param,
    /// ... [where constraint, ...]>`. Product patterns (`(A, B)`) are not
    /// allowed here — a flat comma list already covers declaring several
    /// parameters, so a parenthesized group would only be confusable with
    /// the comma separator. Returns empty lists when no `<` is present.
    fn parse_bracketed_generics(
        &mut self,
    ) -> Result<(Vec<TypeParameterPattern>, WhereClause), ParseError> {
        let (parameters, clause, _) = self.parse_bracketed_generics_with(false)?;
        Ok((parameters, clause))
    }

    fn parse_declaration_parameter(&mut self) -> Result<crate::TypeParameter, ParseError> {
        let start = self.position;
        let pattern = self.parse_type_parameter_pattern()?;
        if matches!(pattern, TypeParameterPattern::Product(_)) {
            return Err(self.error("product type parameters aren't allowed inside `<...>`; declare each parameter separately"));
        }
        let default = if self.eat(TokenKind::Equals) {
            if !matches!(pattern, TypeParameterPattern::Binding(_)) {
                return Err(self.error("only a plain type parameter may have a default"));
            }
            Some(self.parse_type_union()?)
        } else {
            None
        };
        Ok(crate::TypeParameter {
            syntax: self.syntax(start),
            pattern,
            default,
        })
    }

    /// Parses the bracketed generic-parameter list, optionally allowing an
    /// inline default (`<Name = Default>`) on a parameter, as `type`
    /// declarations do. Returns the defaults alongside the parameters.
    fn parse_bracketed_generics_with(
        &mut self,
        allow_defaults: bool,
    ) -> Result<
        (
            Vec<TypeParameterPattern>,
            WhereClause,
            Vec<DefaultTypeBound>,
        ),
        ParseError,
    > {
        let open = self.next_non_trivia(self.position);
        if !self.eat_operator("<") {
            return Ok((Vec::new(), WhereClause::default(), Vec::new()));
        }
        let mut parameters = Vec::new();
        let mut defaults = Vec::new();
        loop {
            let param_start = self.position;
            let parameter = if allow_defaults {
                self.parse_declaration_parameter()?
            } else {
                let pattern = self.parse_type_parameter_pattern()?;
                if matches!(pattern, TypeParameterPattern::Product(_)) {
                    return Err(self.error("product type parameters aren't allowed inside `<...>`; declare each parameter separately"));
                }
                crate::TypeParameter {
                    syntax: self.syntax(param_start),
                    pattern,
                    default: None,
                }
            };
            let pattern = parameter.pattern;
            if let Some(default) = parameter.default {
                let TypeParameterPattern::Binding(binding) = &pattern else {
                    unreachable!()
                };
                defaults.push(DefaultTypeBound {
                    syntax: parameter.syntax.clone(),
                    parameter: NamedType {
                        syntax: parameter.syntax,
                        namespace: None,
                        name: binding.name.clone(),
                    },
                    default,
                });
            }
            parameters.push(pattern);
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        let clause = self.parse_where_clause()?;
        let close = self.next_non_trivia(self.position);
        if !self.eat_operator(">") {
            return Err(self.error("expected `>` to close generic parameter list"));
        }
        if allow_defaults {
            self.type_brackets.borrow_mut().extend([open, close]);
        }
        Ok((parameters, clause, defaults))
    }

    fn reject_effect_parameters(
        &self,
        parameters: &[TypeParameterPattern],
        declaration: &str,
    ) -> Result<(), ParseError> {
        if parameters
            .iter()
            .any(|parameter| matches!(parameter, TypeParameterPattern::Effect(_)))
        {
            return Err(self.error(format!(
                "effect parameters are only allowed on function bindings, not {declaration}"
            )));
        }
        Ok(())
    }

    /// Parses the juxtaposed generic-parameter form used by `trait`
    /// declarations: bare parameters written directly after the declared name,
    /// Haskell-style, with no enclosing brackets — `Add Left Right Output`.
    /// Unlike the bracketed form, product patterns (`(A, B)`) and inline
    /// defaults (`(Name = Default)`) are both allowed, since there's no comma
    /// separator here to confuse them with. `type` declarations use the
    /// bracketed form instead.
    fn parse_juxtaposed_type_parameters(
        &mut self,
    ) -> Result<(Vec<TypeParameterPattern>, Vec<DefaultTypeBound>), ParseError> {
        let mut parameters = Vec::new();
        let mut defaults = Vec::new();
        while !self.has_newline_before_next_token()
            && (matches!(self.peek(), Some(TokenKind::Identifier | TokenKind::LParen))
                || (self.quote_depth > 0 && self.at(TokenKind::Dollar)))
        {
            let (pattern, default) = self.parse_type_parameter_head()?;
            parameters.push(pattern);
            if let Some(default) = default {
                defaults.push(default);
            }
        }
        Ok((parameters, defaults))
    }

    /// Parses one juxtaposed-form type parameter: a bare pattern, or
    /// `(Name = Default)` for an inline default. Disambiguated from a
    /// product pattern `(A, B, ...)` by looking two tokens ahead — a
    /// defaulted parameter is exactly `(` identifier `=`, whereas a product
    /// pattern's second token is always `,` or `)`.
    fn parse_type_parameter_head(
        &mut self,
    ) -> Result<(TypeParameterPattern, Option<DefaultTypeBound>), ParseError> {
        let start = self.position;
        if self.at(TokenKind::LParen)
            && self.peek_n(1) == Some(TokenKind::Identifier)
            && self.peek_n(2) == Some(TokenKind::Equals)
        {
            self.bump_token();
            let name = self
                .expect(TokenKind::Identifier, "expected compile-time parameter")?
                .text;
            self.expect(
                TokenKind::Equals,
                "expected `=` after compile-time parameter",
            )?;
            let default = self.parse_type_union()?;
            self.expect(TokenKind::RParen, "expected `)` after default type")?;
            let syntax = self.syntax(start);
            let pattern = TypeParameterPattern::Binding(TypeParameterBinding {
                syntax: syntax.clone(),
                name: name.clone(),
            });
            let default_bound = DefaultTypeBound {
                syntax: syntax.clone(),
                parameter: NamedType {
                    syntax,
                    namespace: None,
                    name,
                },
                default,
            };
            return Ok((pattern, Some(default_bound)));
        }
        Ok((self.parse_type_parameter_pattern()?, None))
    }

    fn parse_type_parameter_pattern(&mut self) -> Result<TypeParameterPattern, ParseError> {
        let start = self.position;
        if self.peek() == Some(TokenKind::Identifier)
            && self.tokens[self.next_non_trivia(self.position)].text == "effect"
        {
            self.bump_token();
            let name = self
                .expect(
                    TokenKind::Identifier,
                    "expected effect parameter after `effect`",
                )?
                .text;
            return Ok(TypeParameterPattern::Effect(EffectParameterBinding {
                syntax: self.syntax(start),
                name,
            }));
        }
        if self.quote_depth > 0 && self.eat(TokenKind::Dollar) {
            let name = self
                .expect(TokenKind::Identifier, "expected a splice name after `$`")?
                .text;
            return Ok(TypeParameterPattern::Splice(SpliceExpression {
                syntax: self.syntax(start),
                name,
            }));
        }
        if self.eat(TokenKind::LParen) {
            let mut elements = Vec::new();
            if !self.at(TokenKind::RParen) {
                loop {
                    elements.push(self.parse_type_parameter_pattern()?);
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
            }
            self.expect(
                TokenKind::RParen,
                "expected `)` after compile-time parameters",
            )?;
            return Ok(TypeParameterPattern::Product(TypeParameterProduct {
                syntax: self.syntax(start),
                elements,
            }));
        }
        let name = self
            .expect(TokenKind::Identifier, "expected compile-time parameter")?
            .text;
        Ok(TypeParameterPattern::Binding(TypeParameterBinding {
            syntax: self.syntax(start),
            name,
        }))
    }

    /// Parses an expression, including function expressions and builtin
    /// operator expressions and low-precedence `Type :: value` ascriptions.
    ///
    /// Type ascriptions and functions are attempted before ordinary expressions
    /// because types, parameter patterns, and values can begin with the same tokens.
    fn parse_expression(&mut self) -> Result<Expression, ParseError> {
        let checkpoint = self.position;
        let syntax_checkpoint = self.next_syntax_id;
        let mut candidate = self.clone();
        candidate.newline_terminates_type = true;
        candidate.any_newline_terminates_type = true;
        if let Ok(ty) = candidate.parse_type()
            && candidate.eat(TokenKind::DoubleColon)
        {
            candidate.newline_terminates_type = self.newline_terminates_type;
            candidate.any_newline_terminates_type = self.any_newline_terminates_type;
            *self = candidate;
            let value = Box::new(self.parse_expression()?);
            return Ok(Expression::TypeAscription(Box::new(
                crate::TypeAscriptionExpression {
                    syntax: self.syntax(checkpoint),
                    value,
                    ty,
                },
            )));
        }
        let starts_generic = self.at_operator("<");
        let function_error = match self.parse_function_expression() {
            Ok(function) => return Ok(Expression::Function(Box::new(function))),
            Err(error) => error,
        };
        self.position = checkpoint;
        if starts_generic {
            return Err(function_error);
        }
        let expression = match self.parse_pipe_expression() {
            Ok(expression) => expression,
            // The function reading got further before failing, so its error
            // names the real problem (for example, in the body). An annotation
            // such as `Result<I32, String>` can also fail as a comparison
            // chain much earlier than the actual mistake.
            Err(error)
                if !self.macro_punctuation_arguments
                    && !self.angle_syntax_arguments
                    && self
                        .tokens
                        .get(checkpoint..self.position)
                        .is_some_and(|tokens| {
                            tokens
                                .iter()
                                .any(|token| token.kind == TokenKind::Operator && token.text == "<")
                        }) =>
            {
                self.position = checkpoint;
                self.next_syntax_id = syntax_checkpoint;
                self.angle_syntax_arguments = true;
                let retry = self.parse_expression();
                self.angle_syntax_arguments = false;
                return retry.map_err(|_| {
                    if function_error.offset > error.offset {
                        function_error
                    } else {
                        error
                    }
                });
            }
            Err(error) if function_error.offset > error.offset => return Err(function_error),
            Err(error) => return Err(error),
        };
        if matches!(self.peek(), Some(TokenKind::Arrow | TokenKind::FatArrow))
            || (self.at(TokenKind::Colon)
                && function_error.message == NOMINAL_PATTERN_ANNOTATION_ERROR)
        {
            return Err(function_error);
        }
        Ok(expression)
    }

    /// Parses a function parameter pattern and body.
    fn parse_function_expression(&mut self) -> Result<FunctionExpression, ParseError> {
        let start = self.position;
        let generics = if self.at_operator("<") {
            let (parameters, clause) = self.parse_bracketed_generics()?;
            Some(clause.into_generics(self.annotation_syntax(start, 1), parameters))
        } else {
            None
        };
        let pattern = self.parse_top_level_parameter_pattern()?;
        if self.at(TokenKind::Star) {
            return Err(self.error("juxtaposed parameters are now written `(a; b) => body`"));
        }
        if parameter_has_nested_mutable(&pattern) {
            return Err(self.error(
                "`mut` is only allowed on a whole parameter binding or a direct element of a \
                 top-level product parameter",
            ));
        }
        if parameter_has_nested_move(&pattern) {
            return Err(self.error(
                "`move` is only allowed on a whole parameter binding or a direct element of a \
                 top-level product parameter",
            ));
        }
        let arrow = self.expect(TokenKind::FatArrow, "expected `=>` before function body")?;
        let effect_lower_bound = if self.at(TokenKind::LBrace)
            && self.tokens[self.next_non_trivia(self.position)].span.start == arrow.span.end
        {
            Some(self.parse_effect_set(true)?)
        } else {
            None
        };
        let directly_generic_body = self.at_operator("<");
        let body = Box::new(self.parse_expression()?);
        if directly_generic_body
            && let Expression::Function(inner) = body.as_ref()
            && inner.generics.is_some()
        {
            return Err(
                self.error("compile-time parameters must be on the outermost function value")
            );
        }
        Ok(FunctionExpression {
            syntax: self.syntax(start),
            generics,
            pattern,
            effect_lower_bound,
            body,
        })
    }

    /// Parses a function's own top-level parameter pattern. This is like
    /// `parse_pattern`, but additionally allows `mut`/`move` to prefix a
    /// parenthesized product pattern (`mut (a, b) => ...`), marking the
    /// whole destructured parameter as a single mutable/moved unit. That
    /// form only makes sense at a function's own parameter position, so it
    /// is not part of `parse_pattern` itself: a `let` or `match` pattern
    /// still rejects `mut`/`move` before `(`. A `move`-marked nominal
    /// destructure (`move Box (value) => ...`) is parsed by `parse_pattern`
    /// and rejected outside parameter position by `pattern_has_move`.
    fn parse_top_level_parameter_pattern(&mut self) -> Result<Pattern, ParseError> {
        self.parse_parameter_slot_pattern()
    }

    /// Parses one slot of a function's parameter: a top-level parameter
    /// pattern; bracketed parameter lists are rejected with a migration hint.
    fn parse_parameter_slot_pattern(&mut self) -> Result<Pattern, ParseError> {
        if self.at(TokenKind::LBracket) {
            return Err(self.error("parameter products are written `(a; b)`"));
        }
        let checkpoint = self.position;
        let start = self.position;
        let mutable = self.eat(TokenKind::Mut);
        let moved = !mutable && self.eat(TokenKind::Move);
        if (mutable || moved) && self.at(TokenKind::LParen) {
            return self.parse_product_pattern(start, mutable, moved);
        }
        self.position = checkpoint;
        self.parse_pattern()
    }

    /// Parses either a binding pattern or a nested product pattern.
    fn parse_pattern(&mut self) -> Result<Pattern, ParseError> {
        let start = self.position;
        if self.eat(TokenKind::Dollar) {
            if self.quote_depth == 0 {
                return Err(self.error("splices are only allowed inside `quote`"));
            }
            let name = self
                .expect(TokenKind::Identifier, "expected a splice name after `$`")?
                .text;
            return Ok(Pattern::Splice(SpliceExpression {
                syntax: self.syntax(start),
                name,
            }));
        }
        let mutable = self.eat(TokenKind::Mut);
        let moved = if mutable {
            if self.eat(TokenKind::Move) {
                return Err(self.error("a parameter cannot be marked both `mut` and `move`"));
            }
            false
        } else if self.eat(TokenKind::Move) {
            if self.eat(TokenKind::Mut) {
                return Err(self.error("a parameter cannot be marked both `mut` and `move`"));
            }
            true
        } else {
            false
        };
        let mut pattern = if mutable || moved {
            self.parse_named_pattern_from(start, mutable, moved)?
        } else if self.eat(TokenKind::Underscore) {
            let ty = if self.eat(TokenKind::Colon) {
                self.parse_type()?
            } else {
                Type::Inferred(InferredType {
                    syntax: self.syntax(start).implied(),
                })
            };
            Pattern::Wildcard(Box::new(WildcardPattern {
                syntax: self.syntax(start),
                ty,
            }))
        } else if self.peek() == Some(TokenKind::String) {
            let literal = self.bump_token().expect("peeked string").text;
            Pattern::StringLiteral(crate::StringLiteralPattern {
                syntax: self.syntax(start),
                literal,
            })
        } else if self.peek() == Some(TokenKind::Char) {
            let literal = self.bump_token().expect("peeked char").text;
            Pattern::CharLiteral(crate::CharLiteralPattern {
                syntax: self.syntax(start),
                literal,
            })
        } else if self.at(TokenKind::LParen) {
            self.parse_product_pattern(start, false, false)?
        } else {
            self.parse_named_pattern()?
        };
        if self.eat(TokenKind::At) {
            let Pattern::Binding(binding) = pattern else {
                return Err(self.error("the left side of `@` must be a binding pattern"));
            };
            let nested = Box::new(self.parse_pattern()?);
            pattern = Pattern::At(crate::AtPattern {
                syntax: self.syntax(start),
                binding: Box::new(*binding),
                pattern: nested,
            });
        }
        Ok(pattern)
    }

    /// Wraps a comma group as one slot, retaining singleton slot names.
    fn pattern_slot(mut elements: Vec<Pattern>, syntax: Syntax) -> Pattern {
        if elements.len() == 1 {
            elements.remove(0)
        } else {
            Pattern::Product(Box::new(ProductPattern {
                slotted: false,
                syntax,
                elements,
                rest: false,
                mutable: false,
                moved: false,
                annotation: None,
            }))
        }
    }

    fn type_slot(mut elements: Vec<TypeElement>, syntax: Syntax) -> TypeElement {
        if elements.len() == 1 {
            elements.remove(0)
        } else {
            TypeElement {
                syntax: syntax.clone(),
                name: None,
                label: false,
                ty: Type::Product(ProductType {
                    slotted: false,
                    syntax,
                    elements,
                    variadic: false,
                }),
                default: None,
                spread: false,
                mutable: false,
                moved: false,
            }
        }
    }

    fn expression_slot(mut elements: Vec<ProductElement>, syntax: Syntax) -> ProductElement {
        if elements.len() == 1 {
            elements.remove(0)
        } else {
            ProductElement {
                syntax: syntax.clone(),
                name: None,
                designated: false,
                value: Expression::Product(ProductExpression {
                    slotted: false,
                    syntax,
                    elements,
                }),
                spread: false,
                named_spread: false,
            }
        }
    }

    /// Parses a parenthesized product pattern. When `mutable`/`moved` is
    /// set, the whole destructured parameter is being marked as a single
    /// unit (e.g. `mut (a, b) => ...`), which cannot be combined with `mut`
    /// or `move` on the pattern's own direct elements.
    fn parse_product_pattern(
        &mut self,
        start: usize,
        mutable: bool,
        moved: bool,
    ) -> Result<Pattern, ParseError> {
        self.expect(TokenKind::LParen, "expected `(`")?;
        let mut elements = Vec::new();
        let mut slots = Vec::new();
        let mut slotted = false;
        let mut slot_start = self.position;
        let mut trailing_comma = false;
        let mut rest = false;
        if !self.at(TokenKind::RParen) {
            loop {
                if self.eat(TokenKind::Ellipsis) {
                    if elements.is_empty() && slots.is_empty() {
                        return Err(self.error("a rest element must follow another element"));
                    }
                    let pattern = self.parse_pattern()?;
                    if !matches!(pattern, Pattern::Binding(_) | Pattern::Wildcard(_)) {
                        return Err(self.error("a rest element must be a name or `_`"));
                    }
                    if slotted && !elements.is_empty() {
                        return Err(self.error("a rest element must be a slot of its own"));
                    }
                    elements.push(pattern);
                    rest = true;
                    trailing_comma = self.eat(TokenKind::Comma);
                    if !self.at(TokenKind::RParen) {
                        return Err(self.error("a rest element must end a product pattern"));
                    }
                    break;
                }
                elements.push(self.parse_pattern()?);
                trailing_comma = self.at(TokenKind::Comma);
                if self.at(TokenKind::Semicolon) {
                    slotted = true;
                    let syntax = self.syntax(slot_start);
                    slots.push(Self::pattern_slot(std::mem::take(&mut elements), syntax));
                    self.bump_token();
                    slot_start = self.position;
                    if self.at(TokenKind::RParen) {
                        break;
                    }
                } else if !self.eat(TokenKind::Comma) || self.at(TokenKind::RParen) {
                    break;
                }
            }
        }
        if slotted {
            if !elements.is_empty() {
                let syntax = self.syntax(slot_start);
                slots.push(Self::pattern_slot(elements, syntax));
            }
            elements = slots;
        }
        self.expect(TokenKind::RParen, "expected `)` after parameter")?;
        // `(Box value): Box I32` annotates the whole nominal pattern, since
        // `Box value: Box I32` already annotates `value`.
        if self.at(TokenKind::Colon) {
            let annotatable = !slotted
                && !trailing_comma
                && matches!(elements.as_slice(), [Pattern::Nominal(nominal)] if nominal.annotation.is_none());
            if !annotatable {
                return Err(self.error(NOMINAL_PATTERN_ANNOTATION_ERROR));
            }
            if mutable {
                return Err(self.error("`mut` can only modify a binding pattern"));
            }
            self.bump_token();
            let annotation = Some(self.parse_type()?);
            return Ok(Pattern::Product(Box::new(ProductPattern {
                slotted,
                syntax: self.syntax(start),
                elements,
                rest: false,
                mutable,
                moved,
                annotation,
            })));
        }
        if slotted && (mutable || moved) {
            return Err(self.error("mark individual slots of a slotted parameter"));
        }
        // A whole `move` passes the subject owned, so its elements move into
        // the bindings, the rest's into its new product. A whole `mut` would
        // ask for a subject that stays mutable, which a rest doesn't keep.
        if rest && mutable {
            return Err(self
                .error("a product pattern with a rest element cannot be marked `mut` as a whole"));
        }
        if mutable && elements.iter().any(pattern_element_marks_mutable) {
            return Err(self.error(
                "a whole mutable parameter cannot also mark individual product elements `mut`",
            ));
        }
        if moved && elements.iter().any(pattern_element_marks_moved) {
            return Err(self.error(
                "a whole move parameter cannot also mark individual product elements `move`",
            ));
        }
        Ok(Pattern::Product(Box::new(ProductPattern {
            slotted,
            syntax: self.syntax(start),
            elements,
            rest,
            mutable,
            moved,
            annotation: None,
        })))
    }

    fn parse_named_pattern(&mut self) -> Result<Pattern, ParseError> {
        let start = self.position;
        self.parse_named_pattern_from(start, false, false)
    }

    fn parse_named_pattern_from(
        &mut self,
        start: usize,
        mutable: bool,
        moved: bool,
    ) -> Result<Pattern, ParseError> {
        let first = match self.peek() {
            Some(TokenKind::Identifier) => self.bump_token().expect("peeked pattern").text,
            _ => return Err(self.error("expected pattern")),
        };
        let (namespace, name) =
            self.parse_qualified_name_from(first, "expected type name after namespace")?;
        let adjacent_argument = !(self.newline_terminates_expression
            && self.has_newline_before_next_token())
            && matches!(
                self.peek(),
                Some(
                    TokenKind::Identifier
                        | TokenKind::Mut
                        | TokenKind::Underscore
                        | TokenKind::LParen
                        | TokenKind::String
                        | TokenKind::Char
                        | TokenKind::Dollar
                )
            );
        if namespace.is_some() && !adjacent_argument {
            let argument = Box::new(Pattern::Product(Box::new(ProductPattern {
                slotted: false,
                syntax: self.syntax(start).implied(),
                elements: Vec::new(),
                rest: false,
                mutable: false,
                moved: false,
                annotation: None,
            })));
            return Ok(Pattern::Nominal(Box::new(NominalPattern {
                syntax: self.syntax(start),
                namespace,
                name,
                moved,
                argument,
                annotation: None,
            })));
        }
        if adjacent_argument {
            if mutable {
                return Err(self.error("`mut` can only modify a binding pattern"));
            }
            let argument = Box::new(self.parse_pattern()?);
            return Ok(Pattern::Nominal(Box::new(NominalPattern {
                syntax: self.syntax(start),
                namespace,
                name,
                moved,
                argument,
                annotation: None,
            })));
        }
        let ty = if self.eat(TokenKind::Colon) {
            self.parse_type()?
        } else {
            Type::Inferred(InferredType {
                syntax: self.syntax(start).implied(),
            })
        };
        Ok(Pattern::Binding(Box::new(BindingPattern {
            syntax: self.syntax(start),
            mutable,
            moved,
            name,
            resolution_name: None,
            ty,
        })))
    }

    /// Parses a type, treating function arrows as right-associative.
    fn parse_type(&mut self) -> Result<Type, ParseError> {
        let start = self.position;
        if self.at_operator("<") {
            if self.conversion_target {
                return Err(self.error("generic function types are not allowed in `as` targets"));
            }
            let (parameters, clause) = self.parse_bracketed_generics()?;
            let generics = clause.into_generics(self.annotation_syntax(start, 1), parameters);
            let body = self.parse_non_juxtaposed_function_type(self.position)?;
            Ok(Type::Forall(Box::new(crate::ForallType {
                syntax: self.annotation_syntax(start, 2),
                generics,
                body: Box::new(body),
            })))
        } else {
            self.parse_non_juxtaposed_function_type(start)
        }
    }

    fn parse_non_juxtaposed_function_type(&mut self, start: usize) -> Result<Type, ParseError> {
        let marker_start = self.position;
        let mutable_marker = self.eat(TokenKind::Mut).then(|| self.syntax(marker_start));
        let moved_marker = if mutable_marker.is_some() {
            if self.eat(TokenKind::Move) {
                return Err(self.error("a parameter type cannot be marked both `mut` and `move`"));
            }
            None
        } else if self.eat(TokenKind::Move) {
            let marker = self.syntax(marker_start);
            if self.eat(TokenKind::Mut) {
                return Err(self.error("a parameter type cannot be marked both `mut` and `move`"));
            }
            Some(marker)
        } else {
            None
        };
        let whole_mutable = mutable_marker.is_some();
        let whole_moved = moved_marker.is_some();
        let parameter = self.parse_type_union()?;
        if self.at(TokenKind::Star) && !self.conversion_target {
            return Err(self.error("juxtaposed parameters are now written `(A; B) -> R`"));
        }
        if (whole_mutable || whole_moved) && matches!(&parameter, Type::Product(p) if p.slotted) {
            return Err(self.error("mark individual slots of a slotted parameter type"));
        }
        if self.at(TokenKind::Arrow) {
            let arrow = self.bump_token().expect("peeked arrow");
            if whole_mutable && contains_mutable_type_element(&parameter) {
                return Err(self.error(
                    "a whole mutable parameter cannot also mark individual product elements `mut`",
                ));
            }
            if whole_moved && contains_move_type_element(&parameter) {
                return Err(self.error(
                    "a whole move parameter cannot also mark individual product elements `move`",
                ));
            }
            self.check_parameter_type_markers(&parameter)?;
            let resources = if self.at(TokenKind::LBrace) {
                if self.tokens[self.next_non_trivia(self.position)].span.start != arrow.span.end {
                    return Err(
                        self.error("an effect set must immediately follow `->`; write `->{...}`")
                    );
                }
                self.parse_effect_set(false)?
            } else {
                EffectSet::empty()
            };
            let result = self.parse_type()?;
            Ok(Type::Function(Box::new(FunctionType {
                syntax: self.syntax(start),
                parameter: Box::new(parameter),
                mutable_marker,
                moved_marker,
                effects: resources,
                result: Box::new(result),
            })))
        } else {
            if whole_mutable || contains_mutable_type_element(&parameter) {
                return Err(self.error("`mut` is only allowed on a function parameter type"));
            }
            if whole_moved || contains_move_type_element(&parameter) {
                return Err(self.error("`move` is only allowed on a function parameter type"));
            }
            Ok(parameter)
        }
    }

    fn parse_effect_set(&mut self, allow_bindings: bool) -> Result<EffectSet, ParseError> {
        let start = self.position;
        self.expect(TokenKind::LBrace, "expected `{` before effect set")?;
        let mut resources = Vec::new();
        let mut state = Vec::new();
        if !self.at(TokenKind::RBrace) {
            loop {
                if self.peek_text("state") {
                    self.bump_token();
                    let effect = if self.eat(TokenKind::Dot) {
                        let name = self
                            .expect(
                                TokenKind::Identifier,
                                "expected `read` or `write` after `state.`",
                            )?
                            .text;
                        match name.as_str() {
                            "read" => StateEffect::Read,
                            "write" => StateEffect::Write,
                            _ => {
                                return Err(self.error("expected `read` or `write` after `state.`"));
                            }
                        }
                    } else {
                        StateEffect::ReadWrite
                    };
                    state.push(effect);
                } else if self.at(TokenKind::Move) {
                    return Err(
                        self.error("resources cannot be moved; use an immutable or `mut` resource")
                    );
                } else {
                    let resource_start = self.position;
                    let mutable = self.eat(TokenKind::Mut);
                    let binding = if self.at(TokenKind::Identifier)
                        && self.peek_n(1) == Some(TokenKind::Colon)
                    {
                        if !allow_bindings {
                            return Err(self.error(
                                "resource names are only allowed in a function value's effect set",
                            ));
                        }
                        let binding_start = self.position;
                        let name = self.bump_token().unwrap().text;
                        let syntax = self.syntax(binding_start);
                        self.expect(TokenKind::Colon, "expected `:` after resource name")?;
                        Some(crate::NameExpression { syntax, name })
                    } else {
                        None
                    };
                    let value_type = self.parse_type_union()?;
                    resources.push(ResourceEffect {
                        syntax: self.syntax(resource_start),
                        binding,
                        value_type,
                        mutable,
                    });
                }
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
        }
        self.expect(TokenKind::RBrace, "expected `}` after effect set")?;
        Ok(EffectSet {
            syntax: self.syntax(start),
            variable: None,
            resources,
            state,
        })
    }

    /// Rejects `mut`/`move` nested below the direct elements of a function's
    /// product parameter type.
    fn check_parameter_type_markers(&self, parameter: &Type) -> Result<(), ParseError> {
        let Type::Product(product) = parameter else {
            return Ok(());
        };
        for element in &product.elements {
            if contains_mutable_type_element(&element.ty) {
                return Err(self.error(
                    "`mut` is only allowed on a direct element of a function parameter type",
                ));
            }
            if contains_move_type_element(&element.ty) {
                return Err(self.error(
                    "`move` is only allowed on a direct element of a function parameter type",
                ));
            }
        }
        Ok(())
    }

    /// Parses an unordered structural sum, tighter than a function arrow.
    fn parse_type_union(&mut self) -> Result<Type, ParseError> {
        let start = self.position;
        let first = self.parse_type_application()?;
        if !self.eat_operator("|") {
            return Ok(first);
        }
        let mut alternatives = vec![first, self.parse_type_application()?];
        while self.eat_operator("|") {
            alternatives.push(self.parse_type_application()?);
        }
        Ok(Type::Sum(SumType {
            syntax: self.syntax(start),
            alternatives,
        }))
    }

    fn parse_type_application(&mut self) -> Result<Type, ParseError> {
        let start = self.position;
        let mut ty = self.parse_type_postfix()?;
        while self.starts_type_atom()
            && !(self.newline_terminates_type
                && self.has_newline_before_next_token()
                && (self.any_newline_terminates_type
                    || (self.peek() == Some(TokenKind::Identifier)
                        && self.peek_n(1) == Some(TokenKind::Colon))))
        {
            let argument = self.parse_type_postfix()?;
            ty = Type::Application(TypeApplication {
                syntax: self.syntax(start),
                callee: Box::new(ty),
                argument: Box::new(argument),
                bracketed: false,
            });
        }
        Ok(ty)
    }

    fn parse_type_postfix(&mut self) -> Result<Type, ParseError> {
        let start = self.position;
        let mut ty = self.parse_type_atom()?;
        while self.at(TokenKind::LBrace) && !self.has_trivia_before_next_token() {
            let effects = self.parse_effect_set(false)?;
            ty = Type::EffectApplication(Box::new(crate::EffectApplication {
                syntax: self.syntax(start),
                callee: Box::new(ty),
                effects,
            }));
        }
        while self.at_operator("<") && !self.has_trivia_before_next_token() {
            let open = self.next_non_trivia(self.position);
            self.bump_token();
            let mut arguments = Vec::new();
            loop {
                arguments.push(self.parse_type()?);
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            let close = self.next_non_trivia(self.position);
            if !self.eat_operator(">") {
                return Err(self.error("expected `>` to close type arguments"));
            }
            self.type_brackets.borrow_mut().extend([open, close]);
            for argument in arguments {
                ty = Type::Application(TypeApplication {
                    syntax: self.syntax(start),
                    callee: Box::new(ty),
                    argument: Box::new(argument),
                    bracketed: true,
                });
            }
        }
        if self.at(TokenKind::LBracket) && !self.has_trivia_before_next_token() {
            return Err(self.error("array types are written `(T ^ N)`, not `T[N]`"));
        }
        Ok(ty)
    }

    fn starts_type_atom(&self) -> bool {
        matches!(
            self.peek(),
            Some(
                TokenKind::Underscore
                    | TokenKind::LParen
                    | TokenKind::LBracket
                    | TokenKind::Identifier
                    | TokenKind::Char
                    | TokenKind::Integer
                    | TokenKind::String
                    | TokenKind::Dollar
            )
        )
    }

    /// Parses a non-function type such as an inferred type, product, or name.
    /// Returns whether a product element starts with a `mut`/`move` marker that
    /// belongs to a function type's parameter (`mut T -> R`) rather than the element.
    fn is_marked_function_type_element_start(&self) -> bool {
        if !self.at(TokenKind::Mut) && !self.at(TokenKind::Move) {
            return false;
        }
        let mut candidate = self.clone();
        candidate.bump_token();
        candidate.eat(TokenKind::Mut);
        candidate.eat(TokenKind::Move);
        if candidate.peek() == Some(TokenKind::Identifier)
            && candidate.peek_n(1) == Some(TokenKind::Colon)
        {
            return false;
        }
        candidate.parse_type_union().is_ok() && candidate.at(TokenKind::Arrow)
    }

    fn parse_type_atom(&mut self) -> Result<Type, ParseError> {
        let start = self.position;
        if self.at(TokenKind::LBracket) {
            return Err(self.error("parameter products are written `(A; B)`"));
        }
        if self.eat(TokenKind::Dollar) {
            if self.quote_depth == 0 {
                return Err(self.error("splices are only allowed inside `quote`"));
            }
            let name = self
                .expect(TokenKind::Identifier, "expected a splice name after `$`")?
                .text;
            if self.eat(TokenKind::Dot) {
                self.expect(TokenKind::Dollar, "expected `$` before a spliced type name")?;
                let item = self
                    .expect(TokenKind::Identifier, "expected a splice name after `$`")?
                    .text;
                return Ok(Type::Named(NamedType {
                    syntax: self.syntax(start),
                    namespace: Some(format!("${name}")),
                    name: format!("${item}"),
                }));
            }
            return Ok(Type::Splice(SpliceExpression {
                syntax: self.syntax(start),
                name,
            }));
        }
        if self.eat(TokenKind::Underscore) {
            return Ok(Type::Inferred(InferredType {
                syntax: self.syntax(start),
            }));
        }
        if self.peek() == Some(TokenKind::Integer) {
            let literal = self.bump_token().expect("peeked integer").text;
            return Ok(Type::NumberLiteral(crate::NumberLiteralType {
                syntax: self.syntax(start),
                literal,
            }));
        }
        if self.peek() == Some(TokenKind::String) {
            let literal = self.bump_token().expect("peeked string").text;
            return Ok(Type::StringLiteral(crate::StringLiteralType {
                syntax: self.syntax(start),
                literal,
            }));
        }
        if self.eat(TokenKind::LParen) {
            let mut elements = Vec::new();
            let mut slots = Vec::new();
            let mut slotted = false;
            let mut slot_start = self.position;
            let mut variadic = false;
            if !self.at(TokenKind::RParen) {
                loop {
                    let element_start = self.position;
                    // `mut T -> R` / `move T -> R` is a function type element; only a
                    // marker with no following `->` marks the element itself.
                    let marked_function = self.is_marked_function_type_element_start();
                    let mutable = !marked_function && self.eat(TokenKind::Mut);
                    let moved = if marked_function {
                        false
                    } else if mutable {
                        if self.eat(TokenKind::Move) {
                            return Err(self.error(
                                "a product element cannot be marked both `mut` and `move`",
                            ));
                        }
                        false
                    } else if self.eat(TokenKind::Move) {
                        if self.eat(TokenKind::Mut) {
                            return Err(self.error(
                                "a product element cannot be marked both `mut` and `move`",
                            ));
                        }
                        true
                    } else {
                        false
                    };
                    // `[N]: A` names the element by an implementation parameter.
                    let label = self.at(TokenKind::LBracket)
                        && self.peek_n(1) == Some(TokenKind::Identifier)
                        && self.peek_n(2) == Some(TokenKind::RBracket)
                        && self.peek_n(3) == Some(TokenKind::Colon);
                    let name = if label {
                        self.bump_token();
                        let name = self.bump_token().expect("peeked identifier").text;
                        self.bump_token();
                        self.expect(TokenKind::Colon, "expected `:` after element label")?;
                        Some(name)
                    } else if self.peek() == Some(TokenKind::Identifier)
                        && self.peek_n(1) == Some(TokenKind::Colon)
                    {
                        let name = self.bump_token().expect("peeked identifier").text;
                        self.expect(TokenKind::Colon, "expected `:` after element name")?;
                        Some(name)
                    } else {
                        None
                    };

                    if self.eat(TokenKind::Ellipsis) {
                        if mutable {
                            return Err(self
                                .error("`mut` cannot modify a variadic marker or product spread"));
                        }
                        if moved {
                            return Err(self.error(
                                "`move` cannot modify a variadic marker or product spread",
                            ));
                        }
                        if self.at(TokenKind::RParen)
                            || (self.at(TokenKind::Comma)
                                && self.peek_n(1) == Some(TokenKind::RParen))
                        {
                            if name.is_some() {
                                return Err(self.error("a variadic marker cannot be named"));
                            }
                            variadic = true;
                        } else {
                            if name.is_some() {
                                return Err(self.error("a product spread cannot be named"));
                            }
                            let ty = self.parse_type()?;
                            elements.push(TypeElement {
                                syntax: self.syntax(element_start),
                                name: None,
                                label: false,
                                ty,
                                default: None,
                                spread: true,
                                mutable: false,
                                moved: false,
                            });
                        }
                    } else {
                        let ty = self.parse_type()?;
                        if elements.is_empty()
                            && !slotted
                            && name.is_none()
                            && !mutable
                            && !moved
                            && self.at(TokenKind::Caret)
                        {
                            self.bump_token();
                            if self.at(TokenKind::RParen) {
                                return Err(self.error("an array type must have a size"));
                            }
                            let count = self.parse_type()?;
                            self.expect(TokenKind::RParen, "expected `)` after array type")?;
                            return Ok(Type::Array(crate::ArrayType {
                                syntax: self.syntax(start),
                                element: Box::new(ty),
                                count: Box::new(count),
                            }));
                        }
                        let default = if self.eat(TokenKind::Equals) {
                            if name.is_none() {
                                return Err(self
                                    .error("only a named product field may have a default value"));
                            }
                            Some(Box::new(self.parse_expression()?))
                        } else {
                            None
                        };
                        elements.push(TypeElement {
                            syntax: self.syntax(element_start),
                            name,
                            label,
                            ty,
                            default,
                            spread: false,
                            mutable,
                            moved,
                        });
                    }

                    if self.at(TokenKind::Semicolon) {
                        slotted = true;
                        let syntax = self.syntax(slot_start);
                        slots.push(Self::type_slot(std::mem::take(&mut elements), syntax));
                        self.bump_token();
                        slot_start = self.position;
                        if self.at(TokenKind::RParen) {
                            break;
                        }
                    } else if !self.eat(TokenKind::Comma) || self.at(TokenKind::RParen) {
                        break;
                    }
                }
            }
            if slotted {
                if slots
                    .iter()
                    .chain(elements.iter())
                    .any(|element| element.default.is_some())
                {
                    return Err(self.error("slotted product slots cannot declare defaults"));
                }
                if variadic {
                    return Err(self.error("slotted products cannot be variadic"));
                }
                if !elements.is_empty() {
                    let syntax = self.syntax(slot_start);
                    slots.push(Self::type_slot(elements, syntax));
                }
                elements = slots;
            }
            self.expect(TokenKind::RParen, "expected `)` in type")?;
            return Ok(Type::Product(ProductType {
                slotted,
                syntax: self.syntax(start),
                elements,
                variadic,
            }));
        }
        let first = if self.at(TokenKind::Package) {
            self.bump_token().expect("peeked package keyword").text
        } else {
            self.expect(TokenKind::Identifier, "expected type")?.text
        };
        let (namespace, name) =
            self.parse_qualified_name_from(first, "expected type name after namespace")?;
        Ok(Type::Named(NamedType {
            syntax: self.syntax(start),
            namespace,
            name,
        }))
    }

    /// Comparison operators recognized at precedence 4 (non-associative).
    const COMPARISON_OPERATORS: [(&'static str, BinaryOperator); 6] = [
        ("==", BinaryOperator::Equal),
        ("!=", BinaryOperator::NotEqual),
        ("<=", BinaryOperator::LessEqual),
        (">=", BinaryOperator::GreaterEqual),
        ("<", BinaryOperator::Less),
        (">", BinaryOperator::Greater),
    ];

    /// Parses `|>` (precedence 1, left-associative). Each stage is one
    /// complete method call.
    fn parse_pipe_expression(&mut self) -> Result<Expression, ParseError> {
        let start = self.position;
        let mut receiver = self.parse_or_expression()?;
        loop {
            if self.newline_terminates_expression && self.has_newline_before_next_token() {
                break;
            }
            let operator_start = self.position;
            if !self.eat_operator("|>") {
                break;
            }
            let operator_syntax = self.syntax(operator_start);
            if self.newline_terminates_expression && self.has_newline_before_next_token() {
                return Err(self.error("expected a method stage on the same statement after `|>`"));
            }
            let stage = self.parse_call_without_try()?;
            if matches!(
                self.peek(),
                Some(
                    TokenKind::Plus
                        | TokenKind::Minus
                        | TokenKind::Star
                        | TokenKind::Slash
                        | TokenKind::Percent
                )
            ) || [
                "as", "==", "!=", "<", "<=", ">", ">=", "..", "..=", "&&", "||",
            ]
            .iter()
            .any(|op| self.peek_text(op))
            {
                return Err(
                    self.error("pipe stage arguments containing operators must be parenthesized")
                );
            }
            if !is_pipe_method_stage(&stage) {
                return Err(self.error("expected a companion or trait method stage after `|>`"));
            }
            receiver = Expression::Pipe(Box::new(PipeExpression {
                syntax: self.syntax(start),
                operator_syntax,
                receiver: Box::new(receiver),
                stage: Box::new(stage),
            }));
            receiver = self.parse_try_suffixes(receiver, start)?;
        }
        Ok(receiver)
    }

    fn parse_or_expression(&mut self) -> Result<Expression, ParseError> {
        let start = self.position;
        let mut expression = self.parse_and_expression()?;
        loop {
            if self.newline_terminates_expression && self.has_newline_before_next_token() {
                break;
            }
            let operator_start = self.position;
            if !self.eat_operator("||") {
                break;
            }
            let operator_syntax = self.syntax(operator_start);
            let right = self.parse_and_expression()?;
            expression = Expression::Binary(Box::new(BinaryExpression {
                syntax: self.syntax(start),
                operator_syntax,
                operator: BinaryOperator::Or,
                left: Box::new(expression),
                right: Box::new(right),
            }));
        }
        Ok(expression)
    }

    /// Parses `&&` (precedence 2, left-associative) as surface syntax.
    fn parse_and_expression(&mut self) -> Result<Expression, ParseError> {
        let start = self.position;
        let mut expression = self.parse_range_expression()?;
        loop {
            if self.newline_terminates_expression && self.has_newline_before_next_token() {
                break;
            }
            let operator_start = self.position;
            if !self.eat_operator("&&") {
                break;
            }
            let operator_syntax = self.syntax(operator_start);
            let right = self.parse_range_expression()?;
            expression = Expression::Binary(Box::new(BinaryExpression {
                syntax: self.syntax(start),
                operator_syntax,
                operator: BinaryOperator::And,
                left: Box::new(expression),
                right: Box::new(right),
            }));
        }
        Ok(expression)
    }

    /// Builds a reference to the prelude `Bool` type, tied to the operator's
    /// own span. Must be called immediately after consuming the operator
    /// token and before parsing the right operand; see
    /// `apply_trait_operator`.
    /// Parses a `..`/`..=` range expression (precedence 3, non-associative).
    fn parse_range_expression(&mut self) -> Result<Expression, ParseError> {
        let start = self.position;
        let left = self.parse_comparison_expression()?;
        if self.newline_terminates_expression && self.has_newline_before_next_token() {
            return Ok(left);
        }
        let operator_start = self.position;
        let operator = if self.eat_operator("..=") {
            BinaryOperator::RangeInclusive
        } else if self.eat_operator("..") {
            BinaryOperator::Range
        } else {
            return Ok(left);
        };
        let operator_syntax = self.syntax(operator_start);
        let right = self.parse_comparison_expression()?;
        let expression = Expression::Binary(Box::new(BinaryExpression {
            syntax: self.syntax(start),
            operator_syntax,
            operator,
            left: Box::new(left),
            right: Box::new(right),
        }));
        if !(self.newline_terminates_expression && self.has_newline_before_next_token())
            && (self.at_operator("..=") || self.at_operator(".."))
        {
            return Err(
                self.error("range operators cannot be chained; parenthesize to disambiguate")
            );
        }
        Ok(expression)
    }

    /// Parses `==`/`!=`/`<`/`<=`/`>`/`>=` (precedence 4, non-associative).
    fn parse_comparison_expression(&mut self) -> Result<Expression, ParseError> {
        let start = self.position;
        let left = self.parse_additive_expression()?;
        if self.newline_terminates_expression && self.has_newline_before_next_token() {
            return Ok(left);
        }
        let operator_start = self.position;
        let Some(operator) = self.eat_comparison_operator() else {
            return Ok(left);
        };
        let operator_syntax = self.syntax(operator_start);
        let right = self.parse_additive_expression()?;
        let expression = Expression::Binary(Box::new(BinaryExpression {
            syntax: self.syntax(start),
            operator_syntax,
            operator,
            left: Box::new(left),
            right: Box::new(right),
        }));
        if !(self.newline_terminates_expression && self.has_newline_before_next_token())
            && self.at_comparison_operator()
        {
            return Err(
                self.error("comparison operators cannot be chained; parenthesize to disambiguate")
            );
        }
        Ok(expression)
    }

    /// Parses `+`/`-` (precedence 6, left-associative).
    fn parse_additive_expression(&mut self) -> Result<Expression, ParseError> {
        let start = self.position;
        let mut expression = self.parse_multiplicative_expression()?;
        loop {
            if self.newline_terminates_expression && self.has_newline_before_next_token() {
                break;
            }
            let operator_start = self.position;
            let operator = if self.eat(TokenKind::Plus) {
                Some(BinaryOperator::Add)
            } else if self.eat(TokenKind::Minus) {
                Some(BinaryOperator::Subtract)
            } else {
                None
            };
            let Some(operator) = operator else {
                break;
            };
            let operator_syntax = self.syntax(operator_start);
            let right = self.parse_multiplicative_expression()?;
            expression = Expression::Binary(Box::new(BinaryExpression {
                syntax: self.syntax(start),
                operator_syntax,
                operator,
                left: Box::new(expression),
                right: Box::new(right),
            }));
        }
        Ok(expression)
    }

    /// Parses `*`/`/`/`%` (precedence 7, left-associative).
    fn parse_multiplicative_expression(&mut self) -> Result<Expression, ParseError> {
        let start = self.position;
        let mut expression = self.parse_conversion_expression()?;
        loop {
            if self.newline_terminates_expression && self.has_newline_before_next_token() {
                break;
            }
            let operator_start = self.position;
            let operator = if self.eat(TokenKind::Star) {
                Some(BinaryOperator::Multiply)
            } else if self.eat(TokenKind::Slash) {
                Some(BinaryOperator::Divide)
            } else if self.eat(TokenKind::Percent) {
                Some(BinaryOperator::Remainder)
            } else {
                None
            };
            let Some(operator) = operator else {
                break;
            };
            let operator_syntax = self.syntax(operator_start);
            let right = self.parse_conversion_expression()?;
            expression = Expression::Binary(Box::new(BinaryExpression {
                syntax: self.syntax(start),
                operator_syntax,
                operator,
                left: Box::new(expression),
                right: Box::new(right),
            }));
        }
        Ok(expression)
    }

    /// Parses left-associative `value as Type` between prefix operators and
    /// multiplication.
    fn parse_conversion_expression(&mut self) -> Result<Expression, ParseError> {
        let start = self.position;
        let mut expression = self.parse_call_expression()?;
        loop {
            if self.newline_terminates_expression && self.has_newline_before_next_token() {
                break;
            }
            let operator_start = self.position;
            if !self.eat(TokenKind::As) {
                break;
            }
            let operator_syntax = self.syntax(operator_start);

            let newline_terminates_type = self.newline_terminates_type;
            let any_newline_terminates_type = self.any_newline_terminates_type;
            let conversion_target = self.conversion_target;
            self.newline_terminates_type = true;
            self.any_newline_terminates_type = true;
            self.conversion_target = true;
            let ty = self.parse_type();
            self.newline_terminates_type = newline_terminates_type;
            self.any_newline_terminates_type = any_newline_terminates_type;
            self.conversion_target = conversion_target;
            let ty = ty?;
            expression = Expression::Conversion(Box::new(ConversionExpression {
                syntax: self.syntax(start),
                operator_syntax,
                value: Box::new(expression),
                ty,
            }));
        }
        Ok(expression)
    }

    /// Parses the prefix operators `-` (arithmetic negation) and `!` (logical
    /// negation). They bind tighter than application and every binary
    /// operator but looser than access, so `-a.b` negates `a.b`, `-f x` is
    /// `(-f) x` and `-a * b` is `(-a) * b`. Prefix operators stack: `- -x` and
    /// `!!x` parse as nested `UnaryExpression`s. Negating a call needs
    /// parentheses (`-(f x)`), except that `await` takes its own operand first.
    ///
    /// An `argument` leaves a following `?` for the call it belongs to:
    /// `f !x ?` is `(f !x) ?`, while `!x ?` on its own is `!(x ?)`.
    fn parse_prefix_expression(&mut self, argument: bool) -> Result<Expression, ParseError> {
        let start = self.position;
        let operator = if self.eat(TokenKind::Minus) {
            UnaryOperator::Negate
        } else if self.eat(TokenKind::Bang) {
            UnaryOperator::Not
        } else {
            return self.parse_access_expression();
        };
        let operator_syntax = self.syntax(start);
        let operand = if matches!(self.peek(), Some(TokenKind::Minus | TokenKind::Bang)) {
            self.parse_prefix_expression(argument)?
        } else if argument {
            self.parse_access_expression()?
        } else if self.peek_text("await") && self.is_await_operand_start() {
            self.parse_call_expression()?
        } else {
            let operand_start = self.position;
            let operand = self.parse_access_expression()?;
            self.parse_try_suffixes(operand, operand_start)?
        };
        Ok(Expression::Unary(Box::new(UnaryExpression {
            syntax: self.syntax(start),
            operator_syntax,
            operator,
            operand: Box::new(operand),
        })))
    }

    fn eat_comparison_operator(&mut self) -> Option<BinaryOperator> {
        for (text, operator) in Self::COMPARISON_OPERATORS {
            if self.eat_operator(text) {
                return Some(operator);
            }
        }
        None
    }

    fn at_comparison_operator(&self) -> bool {
        Self::COMPARISON_OPERATORS
            .iter()
            .any(|(text, _)| self.at_operator(text))
    }

    /// Parses juxtaposition-based function calls.
    fn parse_call_expression(&mut self) -> Result<Expression, ParseError> {
        let start = self.position;
        let expression = self.parse_call_without_try()?;
        self.parse_try_suffixes(expression, start)
    }

    /// Applies any postfix `?` operators to the call, `await`, or `|>` stage
    /// that ends at the cursor. `?` ends the application on its left, so a
    /// juxtaposed argument cannot follow it without parentheses; an access
    /// chain (`f x ?.field`) can.
    fn parse_try_suffixes(
        &mut self,
        mut expression: Expression,
        start: usize,
    ) -> Result<Expression, ParseError> {
        while !(self.newline_terminates_expression && self.has_newline_before_next_token())
            && self.at_operator("?")
        {
            let operator_start = self.position;
            self.eat_operator("?");
            let operator_syntax = self.syntax(operator_start);
            expression = Expression::Try(Box::new(TryExpression {
                syntax: self.syntax(start),
                operator_syntax,
                operand: Box::new(expression),
            }));
            expression = self.parse_access_suffixes(expression, start)?;
            if self.starts_argument() {
                return Err(self.error("`?` ends a call; parenthesize it to apply the result"));
            }
        }
        Ok(expression)
    }

    /// Parses an `await` or juxtaposition call without a trailing `?`.
    fn parse_call_without_try(&mut self) -> Result<Expression, ParseError> {
        let start = self.position;
        if self.peek_text("await") && self.is_await_operand_start() {
            self.bump_token();
            let operand = self.parse_call_without_try()?;
            return Ok(Expression::Await(AwaitExpression {
                syntax: self.syntax(start),
                operand: Box::new(operand),
            }));
        }
        let mut expression = self.parse_prefix_expression(false)?;
        while self.starts_argument()
            || (self.at_operator("<")
                && self.angle_argument_end().is_some_and(|end| {
                    self.macro_punctuation_arguments
                        || self.angle_syntax_arguments
                        || (!self.has_trivia_before_next_token()
                            && self.angle_header_punctuation(end))
                        || (matches!(expression, Expression::Call(_))
                            && !self.has_trivia_before_next_token()
                            && self
                                .tokens
                                .get(self.next_non_trivia(end + 1))
                                .is_some_and(|token| token.kind == TokenKind::LBrace))
                }))
            || (self.at(TokenKind::Ellipsis)
                && !(self.newline_terminates_expression && self.has_newline_before_next_token()))
        {
            let spread = self.eat(TokenKind::Ellipsis);
            if spread && self.eat(TokenKind::Equals) {
                return Err(self.error("`...=` is not allowed at call sites; use `...expr`"));
            }
            let checkpoint = self.position;
            let next_syntax_id = self.next_syntax_id;
            let argument = if self.at_operator("<") {
                let end = self.angle_argument_end().expect("checked angle argument");
                let argument_start = self.position;
                // Record nested angle delimiters for formatting without treating
                // comparisons inside ordinary groups as angle punctuation.
                let mut groups = 0usize;
                for index in self.next_non_trivia(argument_start)..=end {
                    match self.tokens[index].kind {
                        TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => groups += 1,
                        TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                            groups = groups.saturating_sub(1)
                        }
                        TokenKind::Operator
                            if groups == 0
                                && matches!(self.tokens[index].text.as_str(), "<" | ">") =>
                        {
                            self.type_brackets.borrow_mut().push(index)
                        }
                        _ => {}
                    }
                }
                // A declaration header can also contain type arguments inside
                // parenthesized defaults. Let its grammar classify those tokens.
                let mut header = self.clone();
                let _ = header.parse_bracketed_generics_with(true);
                self.position = end + 1;
                Expression::SyntaxArgument(SyntaxArgumentExpression {
                    syntax: self.syntax(argument_start),
                })
            } else {
                let argument = if self.at(TokenKind::Bang) {
                    self.parse_prefix_expression(true)
                } else {
                    self.parse_access_expression()
                };
                match argument {
                    Ok(argument) => argument,
                    Err(error)
                        if self
                            .tokens
                            .get(self.next_non_trivia(checkpoint))
                            .is_some_and(|token| {
                                matches!(
                                    token.kind,
                                    TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace
                                )
                            }) =>
                    {
                        self.position = checkpoint;
                        self.next_syntax_id = next_syntax_id;
                        self.parse_syntax_argument().map_err(|_| error)?
                    }
                    Err(error) => return Err(error),
                }
            };
            expression = Expression::Call(CallExpression {
                spread,
                syntax: self.syntax(start),
                callee: Box::new(expression),
                argument: Box::new(argument),
            });
        }
        Ok(expression)
    }

    fn angle_header_punctuation(&self, end: usize) -> bool {
        let mut groups = 0usize;
        self.tokens[self.next_non_trivia(self.position)..end]
            .iter()
            .any(|token| {
                match token.kind {
                    TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => groups += 1,
                    TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                        groups = groups.saturating_sub(1)
                    }
                    TokenKind::Comma | TokenKind::Equals | TokenKind::Where if groups == 0 => {
                        return true;
                    }
                    _ => {}
                }
                false
            })
    }

    /// Looks for an explicitly requested angle group. Ordinary brackets protect
    /// comparisons in nested expressions from being read as angle delimiters.
    fn angle_argument_end(&self) -> Option<usize> {
        let first = self.next_non_trivia(self.position);
        if self.tokens.get(first)?.text != "<" {
            return None;
        }
        let mut depth = 0usize;
        let mut groups = Vec::new();
        for (index, token) in self.tokens.iter().enumerate().skip(first) {
            match token.kind {
                TokenKind::LParen => groups.push(TokenKind::RParen),
                TokenKind::LBracket => groups.push(TokenKind::RBracket),
                TokenKind::LBrace => groups.push(TokenKind::RBrace),
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                    if groups.pop() != Some(token.kind) {
                        return None;
                    }
                }
                TokenKind::Operator if groups.is_empty() && token.text == "<" => depth += 1,
                TokenKind::Operator if groups.is_empty() && token.text == ">" => {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        return Some(index);
                    }
                }
                _ => {}
            }
        }
        None
    }

    /// Captures one balanced delimited macro argument whose contents are
    /// interpreted during macro matching.
    fn parse_syntax_argument(&mut self) -> Result<Expression, ParseError> {
        let start = self.position;
        let close = match self.peek() {
            Some(TokenKind::LParen) => TokenKind::RParen,
            Some(TokenKind::LBracket) => TokenKind::RBracket,
            Some(TokenKind::LBrace) => TokenKind::RBrace,
            _ => return Err(self.error("expected a delimited syntax argument")),
        };
        self.bump_token();
        let mut delimiters = vec![close];
        while let Some(kind) = self.peek() {
            match kind {
                TokenKind::LParen => {
                    self.bump_token();
                    delimiters.push(TokenKind::RParen);
                }
                TokenKind::LBracket => {
                    self.bump_token();
                    delimiters.push(TokenKind::RBracket);
                }
                TokenKind::LBrace => {
                    self.bump_token();
                    delimiters.push(TokenKind::RBrace);
                }
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                    if delimiters.last().copied() != Some(kind) {
                        return Err(self.error("mismatched delimiter in syntax argument"));
                    }
                    self.bump_token();
                    delimiters.pop();
                    if delimiters.is_empty() {
                        return Ok(Expression::SyntaxArgument(SyntaxArgumentExpression {
                            syntax: self.syntax(start),
                        }));
                    }
                }
                _ => {
                    self.bump_token();
                }
            }
        }
        Err(self.error("expected closing delimiter after syntax argument"))
    }

    fn parse_explicit_type_argument(&mut self) -> Result<Type, ParseError> {
        if self.at_operator("<") {
            return Err(self.error("generic function type arguments must be parenthesized"));
        }
        self.parse_type()
    }

    /// Parses chained named or positional product access.
    fn parse_access_expression(&mut self) -> Result<Expression, ParseError> {
        let start = self.position;
        let expression = self.parse_atom()?;
        self.parse_access_suffixes(expression, start)
    }

    /// Parses the `.name`, `.0`, `.*`, `.<T>` and `[index]` suffixes that
    /// follow `expression`, which began at token `start`.
    fn parse_access_suffixes(
        &mut self,
        mut expression: Expression,
        start: usize,
    ) -> Result<Expression, ParseError> {
        loop {
            if self.eat(TokenKind::Dot) {
                if self.eat_operator("<") {
                    let mut arguments = vec![self.parse_explicit_type_argument()?];
                    while self.eat(TokenKind::Comma) {
                        arguments.push(self.parse_explicit_type_argument()?);
                    }
                    if !self.eat_operator(">") {
                        return Err(self.error("expected `>` to close call-site type arguments"));
                    }
                    expression = Expression::TypeApplication(Box::new(TypeApplicationExpression {
                        syntax: self.syntax(start),
                        value: Box::new(expression),
                        arguments,
                    }));
                    continue;
                }
                let accessor = if self.eat(TokenKind::Star) {
                    Accessor::Representation
                } else {
                    match self.peek() {
                        Some(TokenKind::Identifier | TokenKind::Package) => {
                            Accessor::Name(self.bump_token().expect("peeked name").text)
                        }
                        Some(TokenKind::Integer) => {
                            let token = self.bump_token().expect("peeked index");
                            if !token.text.bytes().all(|byte| byte.is_ascii_digit()) {
                                return Err(ParseError {
                                    offset: token.span.start,
                                    location: self.location(token.span.start),
                                    message: "a product index must be plain decimal digits"
                                        .to_owned(),
                                });
                            }
                            Accessor::Index(token.text)
                        }
                        _ => {
                            return Err(self.error(
                                "expected a product element name, index, or `*` after `.`",
                            ));
                        }
                    }
                };
                expression = Expression::Access(AccessExpression {
                    syntax: self.syntax(start),
                    value: Box::new(expression),
                    accessor,
                });
            } else if !self.has_trivia_before_next_token() && self.eat(TokenKind::LBracket) {
                let index = self.parse_expression()?;
                self.expect(TokenKind::RBracket, "expected `]` after product index")?;
                expression = Expression::Index(crate::IndexExpression {
                    syntax: self.syntax(start),
                    value: Box::new(expression),
                    index: Box::new(index),
                });
            } else {
                break;
            }
        }
        Ok(expression)
    }

    /// Parses a primary expression without call, access, or binary operators.
    fn parse_atom(&mut self) -> Result<Expression, ParseError> {
        if let Some(path) = self.quote_expression_start() {
            return self
                .parse_quote_expression(path)
                .map(|node| Expression::Quote(Box::new(node)));
        }
        if self.at(TokenKind::Resource) && self.is_resource_expression_start() {
            return self
                .parse_resource_expression()
                .map(|value| Expression::Resource(Box::new(value)));
        }
        if self.at(TokenKind::With) && self.is_with_resource_expression_start() {
            return self
                .parse_with_resource_expression()
                .map(|value| Expression::With(Box::new(value)));
        }
        if self.is_coro_expression_start() {
            return self
                .parse_coro_expression()
                .map(|node| Expression::Coro(Box::new(node)));
        }
        match self.peek() {
            Some(TokenKind::Match) => self.parse_match_expression().map(Expression::Match),
            Some(TokenKind::Loop) => self
                .parse_loop_expression()
                .map(|node| Expression::Loop(Box::new(node))),
            Some(TokenKind::Pub) => {
                let start = self.position;
                self.expect(TokenKind::Pub, "expected `pub`")?;
                let (_, kind) = self.parse_visibility_after_pub()?;
                Ok(Expression::VisibilityArgument(VisibilitySyntax {
                    syntax: self.syntax(start),
                    kind,
                }))
            }
            Some(TokenKind::LBrace) => self.parse_block_expression().map(Expression::Block),
            Some(TokenKind::LBracket) => self.parse_syntax_argument(),
            Some(TokenKind::LParen) => self.parse_product_expression(),
            Some(TokenKind::Identifier | TokenKind::Package | TokenKind::Underscore) => {
                let start = self.position;
                let name = self.bump_token().expect("peeked name").text;
                Ok(Expression::Name(NameExpression {
                    syntax: self.syntax(start),
                    name,
                }))
            }
            Some(TokenKind::String) => {
                let start = self.position;
                let token = self.bump_token().expect("peeked string").clone();
                let syntax = self.syntax(start);
                self.parse_string_or_template(token, syntax)
            }
            Some(TokenKind::Char) => {
                let start = self.position;
                let literal = self.bump_token().expect("peeked char").text;
                Ok(Expression::Char(CharExpression {
                    syntax: self.syntax(start),
                    literal,
                }))
            }
            Some(TokenKind::Byte) => {
                let start = self.position;
                let literal = self.bump_token().expect("peeked byte").text;
                Ok(Expression::Byte(ByteExpression {
                    syntax: self.syntax(start),
                    literal,
                }))
            }
            Some(TokenKind::Integer) => {
                let start = self.position;
                let literal = self.bump_token().expect("peeked integer").text;
                Ok(Expression::Integer(IntegerExpression {
                    syntax: self.syntax(start),
                    literal,
                }))
            }
            Some(TokenKind::Float) => {
                let start = self.position;
                let literal = self.bump_token().expect("peeked float").text;
                Ok(Expression::Float(FloatExpression {
                    syntax: self.syntax(start),
                    literal,
                }))
            }
            Some(TokenKind::Dollar) if self.quote_depth > 0 => {
                let start = self.position;
                self.expect(TokenKind::Dollar, "expected `$`")?;
                let name = self
                    .expect(TokenKind::Identifier, "expected a splice name after `$`")?
                    .text;
                Ok(Expression::Splice(SpliceExpression {
                    syntax: self.syntax(start),
                    name,
                }))
            }
            Some(TokenKind::Dollar) => Err(self.error("splices are only allowed inside `quote`")),
            Some(TokenKind::Equals | TokenKind::FatArrow) if self.macro_punctuation_arguments => {
                let start = self.position;
                self.bump_token();
                Ok(Expression::SyntaxArgument(SyntaxArgumentExpression {
                    syntax: self.syntax(start),
                }))
            }
            _ => Err(self.error("expected expression")),
        }
    }

    fn parse_string_or_template(
        &mut self,
        token: SyntaxToken,
        syntax: Syntax,
    ) -> Result<Expression, ParseError> {
        let literal = token.text;
        let content = literal
            .strip_prefix('"')
            .and_then(|value| value.strip_suffix('"'))
            .ok_or_else(|| self.error("unterminated string literal"))?;
        if !has_unescaped_dollar(content) {
            return Ok(Expression::String(StringExpression { syntax, literal }));
        }
        let string = EmbeddingString {
            literal: &literal,
            span: token.span,
            origin: token.origin,
            hygiene: token.hygiene,
        };
        let mut parts = Vec::new();
        let mut segment_start = 0;
        while let Some(interpolation) =
            next_interpolation(content, segment_start).map_err(|message| self.error(message))?
        {
            push_template_literal(
                &mut parts,
                &content[segment_start..interpolation.start],
                &syntax,
            )?;
            let range = interpolation.expression;
            let expression =
                self.parse_embedded_template_expression(&string, range.start + 1..range.end + 1)?;
            parts.push(StringTemplatePart::Interpolation(StringInterpolation {
                expression: Box::new(expression),
                format: interpolation.format,
            }));
            segment_start = interpolation.end;
        }
        push_template_literal(&mut parts, &content[segment_start..], &syntax)?;
        Ok(Expression::StringTemplate(StringTemplateExpression {
            syntax,
            parts,
        }))
    }

    /// Parses the expression at `range` in `string`'s literal.
    fn parse_embedded_template_expression(
        &mut self,
        string: &EmbeddingString,
        range: Range<usize>,
    ) -> Result<Expression, ParseError> {
        let mut tokens = lex(&string.literal[range.clone()]);
        for token in &mut tokens {
            // The code was written where its string was.
            token.hygiene = string.hygiene;
            token.origin =
                string.origin_at(range.start + token.span.start..range.start + token.span.end);
            token.span.start += string.span.start + range.start;
            token.span.end += string.span.start + range.start;
        }
        let mut grammar = Grammar::with_line_starts(
            Arc::from(tokens),
            Arc::clone(&self.source),
            Arc::clone(&self.line_starts),
            self.next_syntax_id,
            self.source_name.clone(),
        );
        grammar.start = self.start;
        grammar.source_len = self.source_len;
        let expression = grammar.parse_expression()?;
        if grammar.peek().is_some() {
            return Err(grammar.error("expected one complete interpolation expression"));
        }
        self.next_syntax_id = grammar.next_syntax_id;
        Ok(expression)
    }

    fn quote_expression_start(&self) -> Option<Vec<String>> {
        let mut position = self.next_non_trivia(self.position);
        let mut path = vec![
            self.tokens
                .get(position)?
                .kind
                .eq(&TokenKind::Identifier)
                .then(|| self.tokens[position].text.clone())?,
        ];
        position += 1;
        loop {
            position = self.next_non_trivia(position);
            if self.tokens.get(position)?.kind != TokenKind::Dot {
                break;
            }
            position = self.next_non_trivia(position + 1);
            let token = self.tokens.get(position)?;
            if token.kind != TokenKind::Identifier {
                return None;
            }
            path.push(token.text.clone());
            position += 1;
        }
        position = self.next_non_trivia(position);
        (matches!(path.last()?.as_str(), "quote" | "parse_quote")
            && self.tokens.get(position)?.kind == TokenKind::LBrace)
            .then_some(path)
    }

    fn parse_quote_expression(&mut self, path: Vec<String>) -> Result<QuoteExpression, ParseError> {
        let start = self.position;
        for _ in 0..path.len() - 1 {
            self.expect(TokenKind::Identifier, "expected quotation macro path")?;
            self.expect(TokenKind::Dot, "expected `.` in quotation macro path")?;
        }
        let quote = self.expect(TokenKind::Identifier, "expected `quote` or `parse_quote`")?;
        debug_assert!(quote.text == "quote" || quote.text == "parse_quote");
        let kind = if quote.text == "parse_quote" {
            QuoteKind::ParseQuote
        } else {
            QuoteKind::Quote
        };
        self.expect(TokenKind::LBrace, "expected `{` after `quote`")?;
        self.quote_depth += 1;
        let previous = self.brace_terminates_expression;
        self.brace_terminates_expression = true;
        let template_start = self.position;
        let next_syntax_id = self.next_syntax_id;
        let expression = self.parse_expression();
        let template = match expression {
            Ok(expression) if self.at(TokenKind::RBrace) => {
                Ok(crate::QuoteTemplate::Expression(Box::new(expression)))
            }
            _ => {
                self.position = template_start;
                self.next_syntax_id = next_syntax_id;
                let mut items = Vec::new();
                while !self.at(TokenKind::RBrace) && self.peek().is_some() {
                    match self.parse_item() {
                        Ok(item) => {
                            items.push(item);
                            self.eat(TokenKind::Semicolon);
                        }
                        Err(_) => {
                            items.clear();
                            break;
                        }
                    }
                }
                if self.at(TokenKind::RBrace) && !items.is_empty() {
                    Ok(if items.len() == 1 {
                        crate::QuoteTemplate::Item(Box::new(items.remove(0)))
                    } else {
                        crate::QuoteTemplate::Items(items)
                    })
                } else {
                    self.position = template_start;
                    self.next_syntax_id = next_syntax_id;
                    let mut depth = 0usize;
                    while self.peek().is_some() {
                        if self.at(TokenKind::RBrace) && depth == 0 {
                            break;
                        }
                        let token = self.bump_token().expect("peeked quote token");
                        match token.kind {
                            TokenKind::LBrace => depth += 1,
                            TokenKind::RBrace => depth = depth.saturating_sub(1),
                            _ => {}
                        }
                    }
                    Ok(crate::QuoteTemplate::Raw)
                }
            }
        };
        self.brace_terminates_expression = previous;
        self.quote_depth -= 1;
        let template = template?;
        let contents = self.syntax(template_start);
        self.expect(TokenKind::RBrace, "expected `}` after quoted syntax")?;
        Ok(QuoteExpression {
            syntax: self.syntax(start),
            kind,
            path,
            contents,
            template,
        })
    }

    fn parse_quoted_identifier(&mut self, message: &'static str) -> Result<String, ParseError> {
        if self.quote_depth > 0 && self.eat(TokenKind::Dollar) {
            return self
                .expect(
                    TokenKind::Identifier,
                    "expected an identifier splice after `$`",
                )
                .map(|token| format!("${}", token.text));
        }
        self.expect(TokenKind::Identifier, message)
            .map(|token| token.text)
    }

    fn parse_match_expression(&mut self) -> Result<MatchExpression, ParseError> {
        let start = self.position;
        self.expect(TokenKind::Match, "expected `match`")?;
        let previous = self.brace_terminates_expression;
        self.brace_terminates_expression = true;
        let subject = self.parse_expression();
        self.brace_terminates_expression = previous;
        let subject = Box::new(subject?);
        self.expect(TokenKind::LBrace, "expected `{` before match arms")?;
        let mut arms = Vec::new();
        while !self.at(TokenKind::RBrace) {
            if self.peek().is_none() {
                return Err(self.error("unterminated match expression"));
            }
            let arm_start = self.position;
            let pattern = self.parse_pattern()?;
            if pattern_has_move(&pattern) {
                return Err(self.error("`move` is only allowed on a function parameter"));
            }
            self.expect(TokenKind::FatArrow, "expected `=>` after match pattern")?;
            let body = self.parse_expression()?;
            arms.push(MatchArm {
                syntax: self.syntax(arm_start),
                pattern,
                body,
            });
            if !self.eat(TokenKind::Comma) && !self.at(TokenKind::RBrace) {
                return Err(self.error("expected `,` after match arm"));
            }
        }
        self.expect(TokenKind::RBrace, "expected `}` after match arms")?;
        if arms.is_empty() {
            return Err(self.error("a match expression requires at least one arm"));
        }
        Ok(MatchExpression {
            syntax: self.syntax(start),
            subject,
            arms,
        })
    }

    fn parse_loop_expression(&mut self) -> Result<LoopExpression, ParseError> {
        let start = self.position;
        self.expect(TokenKind::Loop, "expected `loop`")?;
        let body = self.parse_block_expression()?;
        Ok(LoopExpression {
            syntax: self.syntax(start),
            body,
        })
    }

    fn parse_coro_expression(&mut self) -> Result<CoroExpression, ParseError> {
        let start = self.position;
        let keyword = self.expect(TokenKind::Identifier, "expected `coro`")?;
        if keyword.text != "coro" {
            return Err(self.error("expected `coro`"));
        }
        let body = self.parse_block_expression()?;
        Ok(CoroExpression {
            syntax: self.syntax(start),
            body,
        })
    }

    fn parse_resource_expression(&mut self) -> Result<ResourceExpression, ParseError> {
        let start = self.position;
        self.expect(TokenKind::Resource, "expected `resource`")?;
        let resource = self.parse_type_union()?;
        Ok(ResourceExpression {
            syntax: self.syntax(start),
            resource,
        })
    }

    fn is_resource_expression_start(&self) -> bool {
        self.peek_n(1).is_some_and(is_type_atom_start)
    }

    fn is_with_resource_expression_start(&self) -> bool {
        let mut candidate = self.clone();
        candidate.bump_token();
        candidate.eat(TokenKind::Mut);
        candidate.parse_type_union().is_ok() && candidate.at(TokenKind::Equals)
    }

    fn parse_with_resource_expression(&mut self) -> Result<WithResourceExpression, ParseError> {
        let start = self.position;
        self.expect(TokenKind::With, "expected `with`")?;
        let mutable = self.eat(TokenKind::Mut);
        let resource = self.parse_type_union()?;
        self.expect(TokenKind::Equals, "expected `=` after resource type")?;
        let previous = self.brace_terminates_expression;
        self.brace_terminates_expression = true;
        let value = self.parse_expression();
        self.brace_terminates_expression = previous;
        let value = Box::new(value?);
        let body = self.parse_block_expression()?;
        Ok(WithResourceExpression {
            syntax: self.syntax(start),
            resource,
            mutable,
            value,
            body,
        })
    }

    /// Parses a brace-delimited sequence of items.
    fn parse_block_expression(&mut self) -> Result<BlockExpression, ParseError> {
        let start = self.position;
        self.expect(TokenKind::LBrace, "expected `{`")?;
        // A line break ends a block's statements wherever the block appears.
        // A source file turns this on for every item, but a macro argument
        // fragment (such as a `when` arm) starts with it off.
        let previous = self.newline_terminates_expression;
        self.newline_terminates_expression = true;
        let items = self.parse_block_items();
        self.newline_terminates_expression = previous;
        let items = items?;
        self.expect(TokenKind::RBrace, "expected `}`")?;
        Ok(BlockExpression {
            syntax: self.syntax(start),
            items,
        })
    }

    /// Parses a block's items up to, but not including, its closing `}`.
    fn parse_block_items(&mut self) -> Result<Vec<Item>, ParseError> {
        let mut items = Vec::new();
        while !self.at(TokenKind::RBrace) {
            if self.peek().is_none() {
                return Err(self.error("unterminated block expression"));
            }
            items.push(self.parse_block_item()?);
            self.eat(TokenKind::Semicolon);
        }
        Ok(items)
    }

    /// Parses a parenthesized product expression with optional element names,
    /// or a `(value ^ count)` repeated product.
    fn parse_product_expression(&mut self) -> Result<Expression, ParseError> {
        let start = self.position;
        self.expect(TokenKind::LParen, "expected `(`")?;
        let previous_brace_termination = self.brace_terminates_expression;
        self.brace_terminates_expression = false;
        let mut elements = Vec::new();
        let mut slots = Vec::new();
        let mut slotted = false;
        let mut slot_start = self.position;
        let mut saw_designated = false;
        if !self.at(TokenKind::RParen) {
            loop {
                let element_start = self.position;
                let designated = self.peek() == Some(TokenKind::Dot)
                    && self.peek_n(1) == Some(TokenKind::Identifier)
                    && self.peek_n(2) == Some(TokenKind::Colon);
                let name = if designated {
                    self.bump_token();
                    let name = self
                        .bump_token()
                        .expect("peeked designated element name")
                        .text;
                    self.expect(
                        TokenKind::Colon,
                        "expected `:` after designated element name",
                    )?;
                    Some(name)
                } else if self.peek() == Some(TokenKind::Identifier)
                    && self.peek_n(1) == Some(TokenKind::Colon)
                {
                    let name = self.bump_token().expect("peeked element name").text;
                    self.expect(TokenKind::Colon, "expected `:` after element name")?;
                    Some(name)
                } else {
                    None
                };
                let spread = self.eat(TokenKind::Ellipsis);
                let named_spread = spread && self.eat(TokenKind::Equals);
                if saw_designated && !designated {
                    return Err(self.error(
                        "positional product elements and spreads must precede designated initializers",
                    ));
                }
                saw_designated |= designated;
                if spread && name.is_some() {
                    return Err(self.error("a product value spread cannot be named"));
                }
                let value = self.parse_expression()?;
                if elements.is_empty()
                    && !slotted
                    && name.is_none()
                    && !designated
                    && !spread
                    && self.at(TokenKind::Caret)
                {
                    self.bump_token();
                    let count = self.parse_type()?;
                    let close = self.expect(
                        TokenKind::RParen,
                        "expected `)` after repeated product; an array length must be a type",
                    );
                    self.brace_terminates_expression = previous_brace_termination;
                    close?;
                    return Ok(Expression::RepeatedProduct(RepeatedProductExpression {
                        syntax: self.syntax(start),
                        value: Box::new(value),
                        count: Box::new(count),
                    }));
                }
                elements.push(ProductElement {
                    syntax: self.syntax(element_start),
                    name,
                    designated,
                    value,
                    spread,
                    named_spread,
                });
                if self.at(TokenKind::Semicolon) {
                    slotted = true;
                    let syntax = self.syntax(slot_start);
                    slots.push(Self::expression_slot(std::mem::take(&mut elements), syntax));
                    saw_designated = false;
                    self.bump_token();
                    slot_start = self.position;
                    if self.at(TokenKind::RParen) {
                        break;
                    }
                } else if !self.eat(TokenKind::Comma) || self.at(TokenKind::RParen) {
                    break;
                }
            }
        }
        if slotted {
            if !elements.is_empty() {
                let syntax = self.syntax(slot_start);
                slots.push(Self::expression_slot(elements, syntax));
            }
            elements = slots;
        }
        let close = self.expect(TokenKind::RParen, "expected `)` after product");
        self.brace_terminates_expression = previous_brace_termination;
        close?;
        Ok(Expression::Product(ProductExpression {
            slotted,
            syntax: self.syntax(start),
            elements,
        }))
    }

    /// Whether the token after a contextual `await` keyword begins an operand,
    /// as opposed to `await` being used as an ordinary identifier.
    fn is_await_operand_start(&self) -> bool {
        let mut candidate = self.clone();
        candidate.bump_token();
        candidate.starts_atom()
    }

    /// Whether the cursor is at a contextual `coro { ... }` expression rather
    /// than an identifier named `coro`.
    fn is_coro_expression_start(&self) -> bool {
        self.peek_text("coro") && self.peek_n(1) == Some(TokenKind::LBrace)
    }

    /// Whether the next token can begin a juxtaposed argument: an atom, or a
    /// `!` applied to one. `-` doesn't count, since it is also a binary
    /// operator (`f -x` is a subtraction).
    fn starts_argument(&self) -> bool {
        self.starts_atom()
            || self.peek() == Some(TokenKind::Bang)
                && !(self.newline_terminates_expression && self.has_newline_before_next_token())
    }

    /// Returns whether the next token can begin an atom in the current context.
    fn starts_atom(&self) -> bool {
        if self.newline_terminates_expression && self.has_newline_before_next_token() {
            return false;
        }
        if self.brace_terminates_expression && self.peek() == Some(TokenKind::LBrace) {
            return false;
        }
        matches!(
            self.peek(),
            Some(
                TokenKind::LBrace
                    | TokenKind::LParen
                    | TokenKind::LBracket
                    | TokenKind::Match
                    | TokenKind::Loop
                    | TokenKind::Pub
                    | TokenKind::Resource
                    | TokenKind::With
                    | TokenKind::Identifier
                    | TokenKind::Underscore
                    | TokenKind::Dollar
                    | TokenKind::String
                    | TokenKind::Char
                    | TokenKind::Byte
                    | TokenKind::Integer
                    | TokenKind::Float
            )
        ) || self.macro_punctuation_arguments
            && matches!(self.peek(), Some(TokenKind::Equals | TokenKind::FatArrow))
    }

    fn starts_declaration_macro_tail(&self) -> bool {
        if self.peek() != Some(TokenKind::Equals) {
            return false;
        }
        match self.peek_n(1) {
            Some(TokenKind::LBrace) => true,
            Some(TokenKind::Identifier) => self.peek_n(2) == Some(TokenKind::FatArrow),
            Some(TokenKind::LParen) => {
                let mut depth = 0usize;
                let mut offset = 1usize;
                loop {
                    match self.peek_n(offset) {
                        Some(TokenKind::LParen) => depth += 1,
                        Some(TokenKind::RParen) => {
                            depth = depth.saturating_sub(1);
                            if depth == 0 {
                                return self.peek_n(offset + 1) == Some(TokenKind::FatArrow);
                            }
                        }
                        None => return false,
                        _ => {}
                    }
                    offset += 1;
                }
            }
            _ => false,
        }
    }

    fn parse_value_name(&mut self, message: &'static str) -> Result<String, ParseError> {
        if self.peek() == Some(TokenKind::Identifier) {
            Ok(self.bump_token().expect("peeked value name").text)
        } else {
            Err(self.error(message))
        }
    }

    fn parse_qualified_name_from(
        &mut self,
        first: String,
        message: &'static str,
    ) -> Result<(Option<String>, String), ParseError> {
        let mut parts = vec![first];
        while self.peek() == Some(TokenKind::Dot)
            && matches!(
                self.peek_n(1),
                Some(TokenKind::Identifier | TokenKind::Package)
            )
        {
            self.eat(TokenKind::Dot);
            parts.push(self.bump_token().ok_or_else(|| self.error(message))?.text);
        }
        let name = parts.pop().expect("qualified name has a first component");
        Ok(((!parts.is_empty()).then(|| parts.join(".")), name))
    }

    fn parse_binding_name(&mut self) -> Result<String, ParseError> {
        self.parse_value_name("expected binding name")
    }

    fn parse_import_name(&mut self) -> Result<SelectedImport, ParseError> {
        let name = self.parse_value_name("expected imported item name")?;
        let alias = if self.eat(TokenKind::As) {
            Some(self.parse_value_name("expected import alias after `as`")?)
        } else {
            None
        };
        Ok(SelectedImport { name, alias })
    }

    /// Returns the next non-trivia token kind without consuming it.
    fn peek(&self) -> Option<TokenKind> {
        self.peek_n(0)
    }

    /// Returns the `n`th non-trivia token kind without consuming it.
    fn peek_n(&self, n: usize) -> Option<TokenKind> {
        let mut position = self.position;
        for index in 0..=n {
            position = self.next_non_trivia(position);
            let token = self.tokens.get(position)?;
            if index == n {
                return Some(token.kind);
            }
            position += 1;
        }
        None
    }

    fn peek_text(&self, expected: &str) -> bool {
        self.tokens
            .get(self.next_non_trivia(self.position))
            .is_some_and(|token| token.text == expected)
    }

    /// Returns whether the next non-trivia token has `kind`.
    fn at(&self, kind: TokenKind) -> bool {
        self.peek() == Some(kind)
    }

    /// Consumes the next non-trivia token when it has `kind`.
    fn eat(&mut self, kind: TokenKind) -> bool {
        if self.at(kind) {
            self.bump_token();
            true
        } else {
            false
        }
    }

    fn eat_operator(&mut self, expected: &str) -> bool {
        let position = self.next_non_trivia(self.position);
        if self
            .tokens
            .get(position)
            .is_some_and(|token| token.kind == TokenKind::Operator && token.text == expected)
        {
            self.position = position + 1;
            true
        } else {
            false
        }
    }

    /// Returns whether the next non-trivia token is an exact-text operator
    /// token, without consuming it.
    fn at_operator(&self, expected: &str) -> bool {
        self.tokens
            .get(self.next_non_trivia(self.position))
            .is_some_and(|token| token.kind == TokenKind::Operator && token.text == expected)
    }

    /// Consumes a required token or reports `message` at the cursor.
    fn expect(
        &mut self,
        kind: TokenKind,
        message: &'static str,
    ) -> Result<SyntaxToken, ParseError> {
        if self.at(kind) {
            Ok(self.bump_token().expect("peeked token"))
        } else {
            Err(self.error(message))
        }
    }

    /// Consumes and returns the next non-trivia token.
    fn bump_token(&mut self) -> Option<SyntaxToken> {
        self.position = self.next_non_trivia(self.position);
        let token = self.tokens.get(self.position)?.clone();
        self.position += 1;
        Some(token)
    }

    /// Advances an arbitrary token index past trivia.
    fn next_non_trivia(&self, mut position: usize) -> usize {
        while self
            .tokens
            .get(position)
            .is_some_and(|token| token.kind.is_trivia())
        {
            position += 1;
        }
        position
    }

    /// Collects outer doc comments in the trivia immediately preceding the
    /// next token. Each `///` token is equivalent to one `@doc` modifier.
    fn leading_doc_comments(&self, start: usize) -> Vec<String> {
        let end = self.next_non_trivia(start);
        let mut line_start = start == 0
            || self.tokens[..start]
                .last()
                .is_some_and(|token| token.kind == TokenKind::Newline);
        let mut docs = Vec::new();
        for token in &self.tokens[start..end] {
            match token.kind {
                TokenKind::Newline => line_start = true,
                TokenKind::Whitespace => {}
                TokenKind::LineComment => {
                    if line_start
                        && !token.text.starts_with("////")
                        && let Some(doc) = token.text.strip_prefix("///")
                    {
                        docs.push(doc.to_owned());
                    }
                    line_start = false;
                }
                _ => line_start = false,
            }
        }
        docs
    }

    fn doc_comment_modifiers(&mut self, start: usize) -> Vec<ModifierInvocation> {
        let docs = self.leading_doc_comments(start);
        let modifiers: Vec<_> = docs
            .into_iter()
            .map(|doc| ModifierInvocation {
                syntax: self.syntax(start),
                namespace: None,
                name: "doc".to_owned(),
                argument: None,
                doc: Some(doc),
            })
            .collect();
        if !modifiers.is_empty() {
            self.position = self.next_non_trivia(start);
        }
        modifiers
    }

    /// Returns whether skipped trivia before the next token contains a newline.
    /// Whether a line break separates the cursor from the next token. A line
    /// indented past the start of the current statement continues it, so
    /// its break does not count.
    fn has_newline_before_next_token(&self) -> bool {
        let next = self.next_non_trivia(self.position);
        self.tokens[self.position..next]
            .iter()
            .any(|token| token.kind == TokenKind::Newline)
            && !self.continues_statement(next)
    }

    /// Whether the token at `index`, the first on its line, is indented past
    /// the first token of the current statement.
    fn continues_statement(&self, index: usize) -> bool {
        let Some(anchor) = self.statement_anchor else {
            return false;
        };
        if index >= self.tokens.len() {
            return false;
        }
        if self.tab_indentation.get().is_none()
            && (self.line_indented_with_tab(index) || self.line_indented_with_tab(anchor))
        {
            self.tab_indentation.set(Some(index));
        }
        self.column_of(index) > self.column_of(anchor)
    }

    /// Makes the statement starting at `start` the one later lines continue,
    /// returning the previous anchor.
    fn anchor_statement(&mut self, start: usize) -> Option<usize> {
        let anchor = self.next_non_trivia(start);
        if anchor < self.tokens.len() {
            self.statement_starts.borrow_mut().push(anchor);
        }
        std::mem::replace(
            &mut self.statement_anchor,
            (anchor < self.tokens.len()).then_some(anchor),
        )
    }

    fn column_of(&self, index: usize) -> usize {
        match column_within(&self.tokens, index) {
            (column, true) => column,
            (column, false) => column + self.first_line_column,
        }
    }

    fn line_indented_with_tab(&self, index: usize) -> bool {
        let line_start = match self.tokens[..index]
            .iter()
            .rposition(|token| token.kind == TokenKind::Newline)
        {
            Some(newline) => newline + 1,
            None if self.first_line_column == 0 => 0,
            None => return false,
        };
        self.tokens[line_start..index]
            .iter()
            .take_while(|token| token.kind == TokenKind::Whitespace)
            .any(|token| token.text.contains('\t'))
    }

    /// Rejects tab indentation on a line whose column decided whether a line
    /// break continued a statement; tab width would change its meaning.
    fn check_tab_indentation(&self) -> Result<(), ParseError> {
        let Some(index) = self.tab_indentation.get() else {
            return Ok(());
        };
        let offset = self.tokens[index].span.start;
        Err(ParseError {
            offset,
            location: self.location(offset),
            message: "tabs cannot indent a line whose indentation decides whether it continues a statement; indent with spaces".to_owned(),
        })
    }

    fn has_trivia_before_next_token(&self) -> bool {
        self.position < self.next_non_trivia(self.position)
    }

    /// Builds syntax metadata for tokens consumed since `start`.
    fn annotation_syntax(&mut self, start: usize, kind: usize) -> Syntax {
        let base = self.next_syntax_id;
        let mut syntax = self.syntax(start);
        self.next_syntax_id = base;
        syntax.id = SyntaxId::annotation_node(base, kind);
        syntax
    }

    fn syntax(&mut self, start: usize) -> Syntax {
        let tokens = &self.tokens[start..self.position];
        let span_start = tokens
            .first()
            .map_or(self.source_len, |token| token.span.start);
        let span_end = tokens.last().map_or(span_start, |token| token.span.end);
        let diagnostic_start = tokens
            .iter()
            .find(|token| !token.kind.is_trivia())
            .map_or(span_start, |token| token.span.start);
        let id = SyntaxId(self.next_syntax_id);
        self.next_syntax_id += 1;
        let identifier_origins = tokens
            .iter()
            .filter_map(|token| {
                token
                    .origin
                    .as_ref()
                    .map(|origin| (token.text.clone(), origin.clone()))
            })
            .collect();
        // Tokens produced by macro expansion carry an `origin` that points back
        // into real user source. When present, anchor the node there rather than
        // at an offset into the synthetic token stream a fragment parse runs
        // over — otherwise diagnostics report a line/column inside an internal
        // reconstruction. Ordinary parses never set `origin`, so this is a no-op
        // for them.
        let span = span_from_token_origins(tokens).unwrap_or_else(|| Span::User {
            source: self.source_name.clone(),
            range: span_start..span_end,
            location: Some(self.location(diagnostic_start)),
        });
        Syntax {
            pipe_stage: false,
            implied: false,
            id,
            span,
            tokens: Arc::clone(&self.tokens),
            token_range: start..self.position,
            definition_module: None,
            expansion_mark: None,
            identifier_origins,
        }
    }

    /// Creates a parse error at the next non-trivia token.
    fn error(&self, message: impl Into<String>) -> ParseError {
        let position = self.next_non_trivia(self.position);
        let offset = self
            .tokens
            .get(position)
            .map_or(self.source_len, |token| token.span.start);
        ParseError {
            offset,
            location: self.location(offset),
            message: message.into(),
        }
    }

    /// The source between two offsets into the file the tokens' spans index.
    fn source_text(&self, range: Range<usize>) -> &str {
        let start = range.start - self.start.offset;
        &self.source[start..range.end - self.start.offset]
    }

    fn location(&self, offset: usize) -> SourceLocation {
        // Re-parsed macro fragments carry tokens whose spans point into the
        // original file; never slice past this parser's source.
        let offset = offset
            .saturating_sub(self.start.offset)
            .min(self.source.len());
        let line = self
            .line_starts
            .partition_point(|start| *start <= offset)
            .max(1);
        let line_start = self.line_starts[line - 1].min(offset);
        let column = self
            .source
            .get(line_start..offset)
            .map_or(0, |text| text.chars().count());
        if line == 1 {
            SourceLocation {
                line: self.start.line,
                column: self.start.column + column,
            }
        } else {
            SourceLocation {
                line: self.start.line + line - 1,
                column: column + 1,
            }
        }
    }
}

fn pattern_element_marks_mutable(pattern: &Pattern) -> bool {
    match pattern {
        Pattern::Binding(binding) => binding.mutable,
        Pattern::At(at) => at.binding.mutable,
        _ => false,
    }
}

fn pattern_element_marks_moved(pattern: &Pattern) -> bool {
    match pattern {
        Pattern::Binding(binding) => binding.moved,
        Pattern::At(at) => at.binding.moved,
        Pattern::Nominal(nominal) => nominal.moved,
        _ => false,
    }
}

fn contains_mutable_type_element(ty: &Type) -> bool {
    match ty {
        Type::Product(product) => product
            .elements
            .iter()
            .any(|element| element.mutable || contains_mutable_type_element(&element.ty)),
        Type::Sum(sum) => sum.alternatives.iter().any(contains_mutable_type_element),
        // A function type's own parameter marks are legitimate; only look
        // below them.
        Type::Function(function) => {
            let parameter = match function.parameter.as_ref() {
                Type::Product(product) => product
                    .elements
                    .iter()
                    .any(|element| contains_mutable_type_element(&element.ty)),
                parameter => contains_mutable_type_element(parameter),
            };
            parameter || contains_mutable_type_element(&function.result)
        }
        Type::Application(application) => {
            contains_mutable_type_element(&application.callee)
                || contains_mutable_type_element(&application.argument)
        }
        Type::EffectApplication(application) => {
            contains_mutable_type_element(&application.callee)
                || application
                    .effects
                    .resources
                    .iter()
                    .any(|resource| contains_mutable_type_element(&resource.value_type))
        }
        Type::Forall(ty) => contains_mutable_type_element(&ty.body),
        Type::Array(array) => contains_mutable_type_element(&array.element),
        _ => false,
    }
}

fn contains_move_type_element(ty: &Type) -> bool {
    match ty {
        Type::Product(product) => product
            .elements
            .iter()
            .any(|element| element.moved || contains_move_type_element(&element.ty)),
        Type::Sum(sum) => sum.alternatives.iter().any(contains_move_type_element),
        // A function type's own parameter marks are legitimate; only look
        // below them.
        Type::Function(function) => {
            let parameter = match function.parameter.as_ref() {
                Type::Product(product) => product
                    .elements
                    .iter()
                    .any(|element| contains_move_type_element(&element.ty)),
                parameter => contains_move_type_element(parameter),
            };
            parameter || contains_move_type_element(&function.result)
        }
        Type::Application(application) => {
            contains_move_type_element(&application.callee)
                || contains_move_type_element(&application.argument)
        }
        Type::EffectApplication(application) => {
            contains_move_type_element(&application.callee)
                || application
                    .effects
                    .resources
                    .iter()
                    .any(|resource| contains_move_type_element(&resource.value_type))
        }
        Type::Forall(ty) => contains_move_type_element(&ty.body),
        Type::Array(array) => contains_move_type_element(&array.element),
        _ => false,
    }
}

/// Derives a node span from the provenance of its tokens when they were
/// produced by macro expansion. Returns the `origin` of the first non-trivia
/// token that carries one, so the node is anchored at a real source position
/// instead of an offset into a synthetic reconstruction. Ordinary parse tokens
/// never carry an `origin`, so this returns `None` and the caller falls back to
/// the token-stream span.
fn span_from_token_origins(tokens: &[SyntaxToken]) -> Option<Span> {
    tokens
        .iter()
        .filter(|token| !token.kind.is_trivia())
        .find_map(|token| match &token.origin {
            Some(origin @ Span::User { .. }) => Some(origin.clone()),
            _ => None,
        })
}

/// Counts the characters between the start of `index`'s line and that token.
/// The flag is false when the line starts before `tokens` does.
pub(crate) fn column_within(tokens: &[SyntaxToken], index: usize) -> (usize, bool) {
    let mut column = 0;
    for token in tokens[..index].iter().rev() {
        if token.kind == TokenKind::Newline {
            return (column, true);
        }
        if let Some(newline) = token.text.rfind(['\n', '\r']) {
            return (column + token.text[newline + 1..].chars().count(), true);
        }
        column += token.text.chars().count();
    }
    (column, false)
}

fn line_starts(source: &str) -> Vec<usize> {
    let bytes = source.as_bytes();
    let mut starts = vec![0];
    let mut offset = 0;
    while offset < bytes.len() {
        match bytes[offset] {
            b'\r' if bytes.get(offset + 1) == Some(&b'\n') => {
                offset += 2;
                starts.push(offset);
            }
            b'\r' | b'\n' => {
                offset += 1;
                starts.push(offset);
            }
            _ => offset += 1,
        }
    }
    starts
}

/// Splits the outer application spine of a trait use into its compile-time
/// arguments. Parenthesized types remain product nodes, so they continue to
/// group a complex type into one argument just as they do for type application.
fn split_trait_arguments(mut ty: Type) -> Vec<Type> {
    let mut arguments = Vec::new();
    while let Type::Application(application) = ty {
        if application.bracketed {
            ty = Type::Application(application);
            break;
        }
        arguments.push(*application.argument);
        ty = *application.callee;
    }
    arguments.push(ty);
    arguments.reverse();
    arguments
}

fn attach_parsed_docs(item: &mut Item, docs: Vec<String>) -> bool {
    match item {
        Item::Submodule(value) => value.docs.extend(docs),
        Item::TypeDeclaration(value) => value.docs.extend(docs),
        Item::MacroDeclaration(value) => value.docs.extend(docs),
        Item::TraitDeclaration(value) => value.docs.extend(docs),
        Item::Binding(value) => value.docs.extend(docs),
        _ => return false,
    }
    true
}

fn companion_target_name(ty: &Type) -> Option<String> {
    match ty {
        Type::Named(named) => Some(named.name.clone()),
        Type::Application(application) => companion_target_name(&application.callee),
        Type::EffectApplication(application) => companion_target_name(&application.callee),
        Type::Splice(splice) => Some(format!("${}", splice.name)),
        _ => None,
    }
}

/// Returns whether `pattern` marks any binding `mut`. Function parameter
/// patterns reject this: parameter mutability is declared in the function's
/// effect set instead.
fn pattern_has_mutable(pattern: &Pattern) -> bool {
    match pattern {
        Pattern::Binding(binding) => binding.mutable,
        Pattern::At(at) => at.binding.mutable || pattern_has_mutable(&at.pattern),
        Pattern::Product(product) => product.elements.iter().any(pattern_has_mutable),
        Pattern::Nominal(nominal) => pattern_has_mutable(&nominal.argument),
        Pattern::Wildcard(_)
        | Pattern::StringLiteral(_)
        | Pattern::CharLiteral(_)
        | Pattern::Splice(_) => false,
    }
}

/// Parameter effects can address only the whole parameter or one direct
/// element of its top-level product. A marker deeper than that cannot be
/// represented by `mut`/`mut N`, so reject it during parsing.
fn parameter_has_nested_mutable(pattern: &Pattern) -> bool {
    match pattern {
        Pattern::Binding(_) => false,
        Pattern::At(at) => pattern_has_mutable(&at.pattern),
        Pattern::Product(product) => product.elements.iter().any(|element| match element {
            Pattern::Binding(_) => false,
            Pattern::At(at) => pattern_has_mutable(&at.pattern),
            other => pattern_has_mutable(other),
        }),
        other => pattern_has_mutable(other),
    }
}

/// Returns whether `pattern` marks any binding `move`. `move` has no meaning
/// outside function parameter position, so callers other than
/// `parse_function_expression` reject it outright.
fn pattern_has_move(pattern: &Pattern) -> bool {
    match pattern {
        Pattern::Binding(binding) => binding.moved,
        Pattern::At(at) => at.binding.moved || pattern_has_move(&at.pattern),
        Pattern::Product(product) => product.elements.iter().any(pattern_has_move),
        Pattern::Nominal(nominal) => nominal.moved || pattern_has_move(&nominal.argument),
        Pattern::Wildcard(_)
        | Pattern::StringLiteral(_)
        | Pattern::CharLiteral(_)
        | Pattern::Splice(_) => false,
    }
}

/// The `move` counterpart of `parameter_has_nested_mutable`: only the whole
/// parameter or one direct element of its top-level product may be marked.
/// A nominal destructure may itself carry the marker, in which case only its
/// argument is checked for a nested one.
fn parameter_has_nested_move(pattern: &Pattern) -> bool {
    match pattern {
        Pattern::Binding(_) => false,
        Pattern::At(at) => pattern_has_move(&at.pattern),
        Pattern::Product(product) => product.elements.iter().any(|element| match element {
            Pattern::Binding(_) => false,
            Pattern::At(at) => pattern_has_move(&at.pattern),
            Pattern::Nominal(nominal) if nominal.moved => pattern_has_move(&nominal.argument),
            other => pattern_has_move(other),
        }),
        Pattern::Nominal(nominal) => pattern_has_move(&nominal.argument),
        other => pattern_has_move(other),
    }
}

/// Whether a macro body's tail position is a bare function expression, which
/// signals the removed curried `a => b => body` spelling rather than the
/// juxtaposed `(a; b) => body` form. Looks through a type ascription so the
/// diagnostic still fires on `a => b => T :: body`.
/// Whether a parsed `|>` stage is a method call: after looking through
/// grouping parentheses and the call's arguments, its head is a method name,
/// a qualified `Namespace.method`, or either with explicit `.<T>` arguments.
/// This only validates; the stage itself stays exactly as written.
fn is_pipe_method_stage(stage: &Expression) -> bool {
    fn head(expression: &Expression) -> &Expression {
        match expression {
            Expression::Product(product) if product.is_grouping() => {
                head(&product.elements[0].value)
            }
            Expression::Call(call) => head(&call.callee),
            expression => expression,
        }
    }
    fn is_method(expression: &Expression) -> bool {
        match expression {
            Expression::Name(_) => true,
            Expression::Access(access) => matches!(access.accessor, Accessor::Name(_)),
            Expression::TypeApplication(application) => is_method(&application.value),
            _ => false,
        }
    }
    is_method(head(stage))
}

fn macro_body_is_bare_function(expression: &Expression) -> bool {
    match expression {
        Expression::Function(_) => true,
        Expression::TypeApplication(application) => macro_body_is_bare_function(&application.value),
        Expression::TypeAscription(ascription) => macro_body_is_bare_function(&ascription.value),
        _ => false,
    }
}

fn is_type_atom_start(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Underscore | TokenKind::LParen | TokenKind::LBracket | TokenKind::Identifier
    )
}
