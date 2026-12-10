//! Prefix operators bind tighter than application, and a `!` with its operand
//! is one argument.

mod common;

// Test binaries compile the standard library many times over; mimalloc keeps
// the compiler's small allocations from dominating the suite.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use inkwell::context::Context;
use staple_compiler::{
    CodeGenerator, LoweredModule, Lowerer, NameResolver, ProgramLoader, TypeChecker,
};
use std::{
    path::Path,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

fn check(source: &str) -> Result<staple_compiler::TypedModule, Vec<String>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let program = ProgramLoader::new()
        .with_standard_library_root(root.join("stdlib"))
        .load_source(source, root)
        .unwrap_or_else(|error| panic!("load: {error}"));
    let resolved = NameResolver::new()
        .resolve_program(program)
        .unwrap_or_else(|errors| panic!("resolve: {errors:?}"));
    TypeChecker::new().check(resolved).map_err(|errors| {
        errors
            .into_iter()
            .map(|diagnostic| format!("{diagnostic:?}"))
            .collect()
    })
}

fn lower(source: &str) -> LoweredModule {
    let typed = check(source).unwrap_or_else(|errors| panic!("check: {errors:?}"));
    Lowerer::new()
        .lower(&typed)
        .unwrap_or_else(|errors| panic!("lower: {errors:?}"))
}

/// Builds and runs a program, returning its standard output.
#[cfg(unix)]
fn run(source: &str) -> String {
    let lowered = lower(source);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!(
        "staple-prefix-operators-{}-{nonce}",
        std::process::id()
    ));
    let object = base.with_extension("o");
    let context = Context::create();
    CodeGenerator::new(&context)
        .emit_object(&lowered, &object, None)
        .unwrap_or_else(|errors| panic!("emit: {errors:?}"));
    let link = common::linker(&[&object], &base).output().unwrap();
    assert!(
        link.status.success(),
        "link: {}",
        String::from_utf8_lossy(&link.stderr)
    );
    let output = Command::new(&base).output().unwrap();
    let _ = std::fs::remove_file(object);
    let _ = std::fs::remove_file(base);
    assert!(
        output.status.success(),
        "execution: {:?}\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[cfg(unix)]
#[test]
fn a_prefixed_operand_is_one_argument() {
    let output = run(r#"
use std.cinterop.*
use std.ptr.*
use std.syntax.*
use std.clone.Clone
extern "c" {
    printf: (RawPtr<CChar>, ...) -> I32
}
type Flags wrap (ready: Bool, count: I32)
def is_small = n: I32 => Bool :: n < 3
def both = (a: Bool; b: Bool) => Bool :: a && b
def say = text: CString => () :: { printf text; () }

macro pass: Expr -> Expr = value => {
    let cloned = Clone.clone value
    parse_quote { $cloned }
}
macro negate_spliced: Expr -> Expr = value => {
    let call: Expr = parse_quote { is_small $value }
    parse_quote { !($call) }
}

def test = () => () :: {
    let ready: Bool = False
    let flags = Flags (ready: False, count: 0)
    if !ready { say (c_string "name\n") }
    if ! ready { say (c_string "spaced\n") }
    if !flags.*.ready { say (c_string "access\n") }
    if !(is_small 5) { say (c_string "call\n") }
    if !!ready { say (c_string "wrong\n") } else { say (c_string "double\n") }
    if (both !ready !flags.*.ready) { say (c_string "function\n") }
    if (pass !ready) { say (c_string "macro\n") }
    if (negate_spliced 5) { say (c_string "spliced\n") }
    let mut done: Bool = False
    while !done { done = True; say (c_string "while\n") }
}
test ()
"#);
    assert_eq!(
        output,
        "name\nspaced\naccess\ncall\ndouble\nfunction\nmacro\nspliced\nwhile\n"
    );
}

const HINT: &str = "to negate the call";

#[test]
fn negating_a_function_that_is_then_applied_suggests_parentheses() {
    let cases = [
        ("!is_small 4", "write `!(is_small 4)`"),
        ("(!is_small 4)", "write `!(is_small 4)`"),
        ("-double 4", "write `-(double 4)`"),
        ("!!is_small 4", "write `!!(is_small 4)`"),
        ("!both 1 2", "write `!(both 1 2)`"),
        ("!any 4", "write `!(any 4)`"),
        ("!Tools.small 4", "write `!(Tools.small 4)`"),
        ("!Picker.pick 4", "write `!(Picker.pick 4)`"),
    ];
    for (expression, hint) in cases {
        let errors = check(&format!(
            "def is_small = n: I32 => Bool :: n < 3\n\
             def any = <T> (x: T) => Bool :: True\n\
             def both = (a: I32; b: I32) => Bool :: a < b\n\
             def double = n: I32 => I32 :: n * 2\n\
             trait Picker P {{\n    type Item\n    pick: P -> Item\n}}\n\
             impl Picker I32 {{\n    type Item = Bool\n    pick = n => n < 3\n}}\n\
             type Tools wrap I32\n\
             companion Tools {{ pub def small = n: I32 => Bool :: n < 3 }}\n\
             def result = () => {expression}\n"
        ))
        .expect_err(expression);
        let text = errors.join("\n");
        assert!(
            text.contains(hint) && text.contains(HINT),
            "{expression}: {text}"
        );
        assert_eq!(text.matches(HINT).count(), 1, "{expression}: {text}");
    }
}

#[test]
fn applying_a_negated_value_does_not_suggest_negating_a_call() {
    let errors = check("let flag = True\ndef result = () => !flag 4\n").unwrap_err();
    assert!(!errors.join("\n").contains(HINT), "{errors:?}");
}

#[test]
fn an_application_under_a_prefix_is_not_one_macro_argument() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let program = ProgramLoader::new()
        .with_standard_library_root(root.join("stdlib"))
        .load_source(
            "def small = n: I32 => Bool :: n < 3\n\
             pub def main = () => { if !small 4 { () } }\n",
            root,
        )
        .unwrap_or_else(|error| panic!("load: {error}"));
    let errors = NameResolver::new()
        .resolve_program(program)
        .expect_err("`if` takes one condition");
    assert!(
        errors
            .iter()
            .any(|error| error.message.contains("while expanding macro `if`")),
        "{errors:?}"
    );
}
