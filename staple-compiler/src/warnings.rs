//! Warnings: likely mistakes that don't stop a program from compiling.
//!
//! [`check_warnings`] runs on a checked program, over facts that expansion and
//! name resolution left in [`WarningFacts`]. Only the code being built is
//! checked, not its dependencies or the standard library.
//!
//! An unused name is one that nothing refers to once macros are expanded. The
//! written program may still mention it in code that name resolution doesn't
//! see: a macro argument that the macro dropped, a macro's body, a
//! compile-time function, the initializer of a `const`, or an item that
//! `@feature` removed. So the name is looked up in the tokens of such code,
//! and a mention there that resolution can't account for counts as a use.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use staple_syntax::{
    Diagnostic, DiagnosticCode, Severity, Span, Syntax, SyntaxToken, TokenKind,
    interpolated_expressions, lex,
};

use crate::macro_expand::ExpansionNotes;
use crate::program::source_location_at;
use crate::{ModuleId, Program, SymbolId, TypedModule};

/// What an unused name is, for its message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnusedKind {
    Variable,
    /// Bound by a `match` arm.
    ArmVariable,
    Definition,
    Constant,
}

#[derive(Debug, Clone)]
struct Candidate {
    symbol: SymbolId,
    name: String,
    kind: UnusedKind,
    local: bool,
    range: Range<usize>,
}

/// What [`check_warnings`] needs to know from expansion and name resolution.
#[derive(Debug, Clone, Default)]
pub(crate) struct WarningFacts {
    notes: ExpansionNotes,
    /// The modules whose warnings are reported.
    reported: HashSet<ModuleId>,
    /// Names to report if they are unused, by source.
    candidates: BTreeMap<Arc<str>, Vec<Candidate>>,
    /// Where resolution knows what an identifier refers to or declares.
    accounted: HashSet<(Arc<str>, usize)>,
    /// Where parameters are declared.
    parameters: HashSet<(Arc<str>, usize)>,
    /// Code that isn't resolved as it is written, or not at all.
    unresolved: Vec<Span>,
}

impl WarningFacts {
    pub fn set_reported(&mut self, program: &Program) {
        let own_package = program.package_of(program.entry());
        let standard_library = match program.package_graph() {
            Some(_) => None,
            None => program
                .standard_library_core()
                .and_then(|core| program.module(core).path.parent()),
        };
        self.reported = program
            .modules()
            .iter()
            .filter(|module| {
                program.package_of(module.id) == own_package
                    && standard_library.is_none_or(|directory| !module.path.starts_with(directory))
            })
            .map(|module| module.id)
            .collect();
    }

    pub fn with_notes(self, notes: ExpansionNotes) -> Self {
        Self { notes, ..self }
    }

    pub fn add_unresolved(&mut self, span: &Span) {
        self.unresolved.push(span.clone());
    }

    /// Records that resolution knows what the `name` written in `syntax` is:
    /// the first one in it, or with `last` the last.
    pub fn account_for(&mut self, module: ModuleId, syntax: &Syntax, name: &str, last: bool) {
        if self.reported.contains(&module)
            && let Some((source, range)) = syntax.name_position(name, last)
        {
            self.accounted.insert((source, range.start));
        }
    }

    /// Records that the `name` written at `syntax` is a parameter. Those are
    /// never reported, even if a macro also declares the name another way.
    pub fn add_parameter(&mut self, module: ModuleId, syntax: &Syntax, name: &str) {
        self.account_for(module, syntax, name, false);
        if self.reported.contains(&module)
            && let Some((source, range)) = syntax.name_position(name, false)
        {
            self.parameters.insert((source, range.start));
        }
    }

    /// Records a name to report if it is unused. `syntax` declares it.
    pub fn add_candidate(
        &mut self,
        module: ModuleId,
        symbol: SymbolId,
        syntax: &Syntax,
        name: &str,
        kind: UnusedKind,
        local: bool,
    ) {
        if self.reported.contains(&module)
            && !name.starts_with('_')
            // A macro may declare a local that its caller named, as `for`
            // does. Any other declaration it writes is its own business.
            && (!syntax.is_generated() || (local && kind == UnusedKind::Variable))
            && let Some((source, range)) = syntax.name_position(name, false)
        {
            self.candidates.entry(source).or_default().push(Candidate {
                symbol,
                name: name.to_owned(),
                kind,
                local,
                range,
            });
        }
    }
}

/// The warnings for a program without errors, in source order.
pub fn check_warnings(module: &TypedModule) -> Vec<Diagnostic> {
    let resolved = module.resolved();
    let program = resolved.program();
    let facts = resolved.warning_facts();
    let mut warnings = Vec::new();

    let mut files: HashMap<Arc<str>, SourceFile> = HashMap::new();
    for module in program.modules() {
        let syntax = &module.syntax.syntax;
        if facts.reported.contains(&module.id)
            && let Span::User {
                source: Some(source),
                ..
            } = &syntax.span
        {
            let tokens = syntax.token_stream();
            let file = files.entry(source.clone()).or_default();
            if tokens.len() > file.tokens.len() {
                file.tokens = tokens;
            }
        }
    }

    let mut unresolved: HashMap<&str, Vec<Range<usize>>> = HashMap::new();
    for span in facts
        .unresolved
        .iter()
        .chain(&facts.notes.macro_code)
        .chain(program.removed_items())
    {
        if let Span::User {
            source: Some(source),
            range,
            ..
        } = span
        {
            unresolved.entry(source).or_default().push(range.clone());
        }
    }
    let accounted: HashSet<&(Arc<str>, usize)> = facts
        .accounted
        .iter()
        .chain(&facts.notes.macro_names)
        .collect();

    let referenced = resolved.referenced_symbols();
    for (source, candidates) in &facts.candidates {
        let Some(file) = files.get(source) else {
            continue;
        };
        let unresolved = unresolved
            .get(source.as_ref())
            .map_or(&[][..], Vec::as_slice);
        // A macro may have copied a declaration. It is used if a copy is.
        let mut declared: BTreeMap<usize, (&Candidate, bool)> = BTreeMap::new();
        for candidate in candidates {
            declared
                .entry(candidate.range.start)
                .or_insert((candidate, false))
                .1 |= referenced.contains(&candidate.symbol);
        }
        for (start, (candidate, used)) in declared {
            let Some(index) = file.identifier_at(start, &candidate.name) else {
                continue;
            };
            if used
                || facts.parameters.contains(&(source.clone(), start))
                || facts
                    .notes
                    .allows(DiagnosticCode::UnusedVariables, source, start)
                || file.mentions(index, candidate, |offset| {
                    !unresolved.iter().any(|range| range.contains(&offset))
                        || accounted.contains(&(source.clone(), offset))
                })
            {
                continue;
            }
            warnings.push(Diagnostic::warning(
                DiagnosticCode::UnusedVariables,
                file.span(source, candidate.range.clone()),
                unused_message(candidate),
            ));
        }
    }

    for (module, name, span) in &facts.notes.unknown {
        if facts.reported.contains(module)
            && let Span::User {
                source: Some(source),
                range,
                ..
            } = span
            && !facts
                .notes
                .allows(DiagnosticCode::UnknownCode, source, range.start)
        {
            let warning = Diagnostic::warning(
                DiagnosticCode::UnknownCode,
                span.clone(),
                format!("there is no warning named `{name}`"),
            );
            // An item may be expanded more than once.
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }
    }

    warnings.sort_by(|left, right| position(&left.span).cmp(&position(&right.span)));
    debug_assert!(
        warnings
            .iter()
            .all(|warning| warning.severity == Severity::Warning)
    );
    warnings
}

fn position(span: &Span) -> (Option<&str>, usize) {
    match span {
        Span::User { source, range, .. } => (source.as_deref(), range.start),
        Span::Compiler => (None, 0),
    }
}

fn unused_message(candidate: &Candidate) -> String {
    let name = &candidate.name;
    let kind = match candidate.kind {
        UnusedKind::Variable | UnusedKind::ArmVariable => "variable",
        UnusedKind::Definition => "definition",
        UnusedKind::Constant => "constant",
    };
    if candidate.kind == UnusedKind::ArmVariable && name.starts_with(char::is_uppercase) {
        return format!(
            "unused variable `{name}`: `{name}` is not a known constructor, so this pattern matches any value"
        );
    }
    format!("unused {kind} `{name}`; if this is intended, name it `_{name}`")
}

/// A file's tokens, which cover its text from end to end.
#[derive(Default)]
struct SourceFile<'a> {
    tokens: &'a [SyntaxToken],
}

impl SourceFile<'_> {
    /// The token at `offset`, if it is the identifier `name`.
    fn identifier_at(&self, offset: usize, name: &str) -> Option<usize> {
        let index = self
            .tokens
            .binary_search_by_key(&offset, |token| token.span.start)
            .ok()?;
        let token = &self.tokens[index];
        (token.kind == TokenKind::Identifier && token.text == name).then_some(index)
    }

    /// Whether the text where `candidate`, declared at token `index`, is in
    /// scope mentions its name at an offset that isn't `accounted` for.
    fn mentions(
        &self,
        index: usize,
        candidate: &Candidate,
        accounted: impl Fn(usize) -> bool,
    ) -> bool {
        let scope = if candidate.local {
            self.enclosing_braces(index)
        } else {
            0..self.tokens.len()
        };
        tokens_mention(&self.tokens[scope], 0, candidate, &|offset| {
            offset == self.tokens[index].span.start || accounted(offset)
        })
    }

    /// The tokens between the innermost braces around token `index`.
    fn enclosing_braces(&self, index: usize) -> Range<usize> {
        let mut depth = 0usize;
        let start = (0..index)
            .rev()
            .find(|other| match self.tokens[*other].kind {
                TokenKind::RBrace => {
                    depth += 1;
                    false
                }
                TokenKind::LBrace if depth == 0 => true,
                TokenKind::LBrace => {
                    depth -= 1;
                    false
                }
                _ => false,
            });
        let mut depth = 0usize;
        let end = (index..self.tokens.len()).find(|other| match self.tokens[*other].kind {
            TokenKind::LBrace => {
                depth += 1;
                false
            }
            TokenKind::RBrace if depth == 0 => true,
            TokenKind::RBrace => {
                depth -= 1;
                false
            }
            _ => false,
        });
        start.unwrap_or(0)..end.unwrap_or(self.tokens.len())
    }

    fn span(&self, source: &Arc<str>, range: Range<usize>) -> Span {
        let text = self
            .tokens
            .iter()
            .take_while(|token| token.span.start < range.start)
            .map(|token| token.text.as_str())
            .collect::<String>();
        Span::User {
            source: Some(source.clone()),
            location: Some(source_location_at(&text, range.start)),
            range,
        }
    }
}

/// Whether `tokens` mention `candidate`'s name somewhere that isn't `accounted`
/// for. Their spans count from `base` in the file.
fn tokens_mention(
    tokens: &[SyntaxToken],
    base: usize,
    candidate: &Candidate,
    accounted: &dyn Fn(usize) -> bool,
) -> bool {
    tokens.iter().enumerate().any(|(index, token)| {
        let start = base + token.span.start;
        match token.kind {
            // Interpolated code is part of its string's token.
            TokenKind::String => interpolated_expressions(&token.text)
                .into_iter()
                .any(|range| {
                    tokens_mention(
                        &lex(&token.text[range.clone()]),
                        start + range.start,
                        candidate,
                        accounted,
                    )
                }),
            TokenKind::Identifier => {
                token.text == candidate.name
                    && !accounted(start)
                    // `.name` and `name:` don't name a local.
                    && !(candidate.local
                        && (first_significant(tokens[..index].iter().rev())
                            == Some(TokenKind::Dot)
                            || first_significant(tokens[index + 1..].iter())
                                == Some(TokenKind::Colon)))
            }
            _ => false,
        }
    })
}

fn first_significant<'a>(tokens: impl Iterator<Item = &'a SyntaxToken>) -> Option<TokenKind> {
    tokens
        .map(|token| token.kind)
        .find(|kind| !kind.is_trivia())
}
