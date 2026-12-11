//! Warnings about programs that compile.

use staple_compiler::{NameResolver, Program, ProgramLoader, TypeChecker, check_warnings};
use staple_syntax::{DiagnosticCode, Severity, Span};
use std::path::Path;

fn warnings_of(program: Program) -> Vec<staple_syntax::Diagnostic> {
    let resolved = NameResolver::new()
        .resolve_program(program)
        .unwrap_or_else(|errors| panic!("resolve: {errors:?}"));
    let typed = TypeChecker::new()
        .check(resolved)
        .unwrap_or_else(|errors| panic!("check: {errors:?}"));
    let warnings = check_warnings(&typed);
    for warning in &warnings {
        assert_eq!(warning.severity, Severity::Warning);
        assert!(warning.code.is_some());
    }
    warnings
}

fn warnings(source: &str) -> Vec<staple_syntax::Diagnostic> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    warnings_of(
        ProgramLoader::new()
            .with_standard_library_root(root.join("stdlib"))
            .load_source(source, root)
            .unwrap_or_else(|error| panic!("load: {error}")),
    )
}

/// The text each warning covers, in order.
fn warned(source: &str) -> Vec<&str> {
    warnings(source)
        .into_iter()
        .map(|warning| {
            let Span::User { range, .. } = warning.span else {
                panic!("no position: {warning:?}");
            };
            &source[range]
        })
        .collect()
}

#[test]
fn unused_locals_are_reported() {
    let source = "\
pub def f = (n: I32) => {
    let plain = 1
    let mut changeable = 1
    let (left, right) = (1, 2)
    def local_def = () => 1
    const LOCAL = 1
    match n {
        other => right,
    }
}
";
    assert_eq!(
        warned(source),
        ["plain", "changeable", "left", "local_def", "LOCAL", "other"]
    );
}

#[test]
fn unused_private_top_level_names_are_reported() {
    let source = "\
let a = 1
def b = () => 1
const C = 1
let (d, e) = (1, 2)
pub let f = 1
pub def g = () => e
pub const H = 1
extern \"C\" { putchar: I32 -> I32 }
mod inner {
    def i = () => 1
    pub def j = () => 1
}
";
    assert_eq!(warned(source), ["a", "b", "C", "d", "i"]);
}

#[test]
fn messages_say_what_is_unused() {
    let messages = |source: &str| {
        warnings(source)
            .into_iter()
            .map(|warning| {
                assert_eq!(warning.code, Some(DiagnosticCode::UnusedVariables));
                warning.message
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        messages("let a = 1\ndef b = () => 1\nconst C = 1\n"),
        [
            "unused variable `a`; if this is intended, name it `_a`",
            "unused definition `b`; if this is intended, name it `_b`",
            "unused constant `C`; if this is intended, name it `_C`",
        ]
    );
    assert_eq!(
        messages("pub def f = (n: I32) => match n { Nonne => 1 }\n"),
        [
            "unused variable `Nonne`: `Nonne` is not a known constructor, so this pattern matches any value"
        ]
    );
}

#[test]
fn a_shadowed_variable_that_is_never_read_is_reported() {
    let found =
        warnings("pub def f = () => {\n    let value = 1\n    let value = 2\n    value\n}\n");
    assert_eq!(found.len(), 1, "{found:?}");
    let Span::User { location, .. } = &found[0].span else {
        panic!("{found:?}");
    };
    assert_eq!(location.as_ref().unwrap().line, 2);
    assert_eq!(location.as_ref().unwrap().column, 9);
}

#[test]
fn used_names_are_not_reported() {
    let source = "\
use std.io.println
let top = 1
def helper = (x: I32) => x
pub def f = (unused: I32) => {
    let _quiet = 1
    let _ = 2
    let captured = 3
    let closure = () => captured
    let text = 4
    let mut assigned = 5
    assigned = 6
    let piped = 7
    println \"${text} ${closure ()}\"
    piped |> helper
}
mod inner {
    use super.top
    pub def g = () => top
}
";
    assert_eq!(warned(source), Vec::<&str>::new());
}

#[test]
fn a_string_uses_only_the_names_it_interpolates() {
    let source = "\
use std.io.println
use std.syntax.(parse_quote, Expr)
macro twice = e: Expr => Expr :: parse_quote { ($e, $e).0 }
macro discard: Expr -> Expr = _: Expr => parse_quote { 1 }
macro show: Expr -> Expr = e => {
    parse_quote { $e }
}
pub def f = (n: I32, s: String) => {
    let word = 1
    let scale = 1
    let shown = 1
    let braced = \"a\"
    let debugged = 1
    let nested = 1
    let in_if = 1
    let copied = 1
    let passed = 1
    let dropped = 1
    let escaped = 1
    let point = (scale: 2, x: 1)
    println \"a word ${s} \\$escaped ${point.scale}\"
    println \"é $shown ${braced} ${debugged:?} ${\"x ${nested}\"}\"
    if (n == 1) {
        let word = 2
        println \"word ${in_if}\"
    }
    println (twice \"word ${copied}\")
    println (show \"word ${passed}\")
    discard \"${dropped}\"
}
";
    assert_eq!(warned(source), ["word", "scale", "escaped", "word"]);
}

#[test]
fn a_shadowed_variable_is_reported_beside_an_interpolation_of_another() {
    let source = "\
use std.io.println
use std.syntax.(parse_quote, Expr)
macro show: Expr -> Expr = e => {
    parse_quote { $e }
}
pub def f = (n: I32) => {
    let value = 1
    let value = 2
    println \"${value}\"
    let shown = 1
    let shown = 2
    println (show \"${shown}\")
}
";
    let found = warnings(source);
    let lines = found
        .iter()
        .map(|warning| match &warning.span {
            Span::User { location, .. } => location.as_ref().unwrap().line,
            Span::Compiler => panic!("{warning:?}"),
        })
        .collect::<Vec<_>>();
    assert_eq!(lines, [7, 10], "{found:?}");
}

#[test]
fn another_thing_with_the_same_name_is_not_a_use() {
    let source = "\
use std.io.println
mod shapes {
    pub def corner = () => 1
    pub def side = () => 2
}
type Wide = I32
let scale = 1
let value = 2
let corner = 3
pub def f = (p: (scale: I32, x: I32), n: I32) => {
    let Wide = 5
    let other: Wide = 6
    let made = (value: 7, x: 1)
    if (n == 1) {
        let Wide = 8
        let inner: Wide = 9
        println \"${p.scale} ${made.value} ${inner}\"
        println \"${shapes.corner ()} ${other}\"
    }
    println \"${p.scale} ${shapes.side ()}\"
}
";
    assert_eq!(warned(source), ["scale", "value", "corner", "Wide", "Wide"]);
}

#[test]
fn names_in_code_that_is_not_resolved_are_used() {
    let source = "\
use std.syntax.(parse_quote, Expr, Ident, Item)
def square = (x: U8) => x * x
pub const AREA: U8 = square 7
def in_macro = (x: I32) => x
def in_helper = (x: I32) => x
def in_item = (x: I32) => x
def helper: Expr -> Expr = e => parse_quote { in_helper $e }
macro user: Expr -> Expr = e => {
    parse_quote { in_macro $e }
}
macro @remove: Item -> Item = _ => parse_quote { def _replacement = () => 1 }
@remove
def removed = () => in_item 1
";
    assert_eq!(warned(source), Vec::<&str>::new());
}

#[test]
fn a_recursive_definition_counts_as_used() {
    let source = "pub mod\ndef f: I32 -> I32 = n => f n\n";
    assert_eq!(warned(source), Vec::<&str>::new());
}

#[test]
fn names_in_macro_arguments_are_checked() {
    let source = "\
use std.io.println
pub def f = (n: I32) => {
    if (n == 1) {
        let in_if = 1
        println \"one\"
    }
    for unused in (0..3) { println \"x\" }
    for used in (0..3) { println \"${used}\" }
}
";
    assert_eq!(warned(source), ["in_if", "unused"]);
}

#[test]
fn names_that_macros_write_or_mention_are_not_reported() {
    let source = "\
use std.syntax.(parse_quote, Expr)
macro discard: Expr -> Expr = _: Expr => parse_quote { 1 }
macro wrap = e: Expr => Expr :: parse_quote {
    {
        let written = 1
        template_helper $e
    }
}
macro uncalled = e: Expr => Expr :: parse_quote { uncalled_helper $e }
def template_helper = (x: I32) => x
def uncalled_helper = (x: I32) => x
pub def f = () => {
    let discarded = 1
    discard discarded
}
pub def g = () => wrap 1
";
    assert_eq!(warned(source), Vec::<&str>::new());
}

#[test]
fn an_argument_copied_by_a_macro_is_reported_only_if_no_copy_uses_it() {
    let source = "\
use std.syntax.(parse_quote, Expr)
macro twice = e: Expr => Expr :: parse_quote { ($e, $e).0 }
pub def f = () => twice {
    let used = 1
    let unused = 2
    used
}
";
    assert_eq!(warned(source), ["unused"]);
}

#[test]
fn allow_silences_an_item() {
    let source = "\
@allow(unused_variables)
pub def f = () => {
    let quiet = 1
    2
}
pub def g = () => {
    let loud = 1
    @allow(unused_variables)
    let quiet = 1
    2
}
@allow(unused_variables)
let top = 1
";
    assert_eq!(warned(source), ["loud"]);
}

#[test]
fn allow_silences_a_file() {
    let source =
        "@allow(unused_variables)\npub mod\n\nlet a = 1\npub def f = () => { let b = 1; 2 }\n";
    assert_eq!(warned(source), Vec::<&str>::new());
}

#[test]
fn allowing_an_unknown_warning_is_reported() {
    let source = "@allow(nonsense)\npub def f = () => 1\n";
    let found = warnings(source);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].code, Some(DiagnosticCode::UnknownCode));
    assert_eq!(found[0].message, "there is no warning named `nonsense`");
    assert_eq!(warned(source), ["nonsense"]);
}

#[test]
fn allow_requires_names() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    for modifier in ["@allow(\"unused_variables\")", "@allow(1 + 1)"] {
        let program = ProgramLoader::new()
            .with_standard_library_root(root.join("stdlib"))
            .load_source(&format!("{modifier}\npub def f = () => 1\n"), root)
            .unwrap_or_else(|error| panic!("load: {error}"));
        let errors = NameResolver::new().resolve_program(program).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|error| error.message.contains("`@allow` requires the names")),
            "{modifier}: {errors:?}"
        );
    }
}
