//! A name that a macro binds and a name of its caller are different names,
//! even when they are spelled alike. Each of these macros binds `tmp`, as its
//! caller does.
#![cfg(unix)]

use inkwell::context::Context;
use staple_compiler::{CodeGenerator, Lowerer, NameResolver, ProgramLoader, TypeChecker};
use std::{
    path::Path,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

const MACROS: &str = r#"
use std.io.println
use std.syntax.(Expr, Syntax, quote, parse_quote)

macro same: Expr -> Expr = value => parse_quote { $value }
macro add: Expr -> Expr = value => parse_quote {
    {
        let tmp = 1
        tmp + $value
    }
}
macro quoted_add = value: Expr => quote {
    {
        let tmp = 1
        tmp + $value
    }
}
macro compiled_add: Expr -> Syntax = value => {
    let _ = Clone.clone value
    quote {
        {
            let tmp = 1
            tmp + $value
        }
    }
}

let tmp = 10
"#;

/// Builds and runs a program, returning its standard output.
fn run(source: &str) -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let program = ProgramLoader::new()
        .with_standard_library_root(root.join("stdlib"))
        .load_source(source, root)
        .unwrap_or_else(|error| panic!("load: {error}"));
    let resolved = NameResolver::new()
        .resolve_program(program)
        .unwrap_or_else(|errors| panic!("resolve: {errors:?}"));
    let typed = TypeChecker::new()
        .check(resolved)
        .unwrap_or_else(|errors| panic!("check: {errors:?}"));
    let lowered = Lowerer::new()
        .lower(&typed)
        .unwrap_or_else(|errors| panic!("lower: {errors:?}"));
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!(
        "staple-macro-hygiene-{}-{nonce}",
        std::process::id()
    ));
    let object = base.with_extension("o");
    let context = Context::create();
    CodeGenerator::new(&context)
        .emit_object(&lowered, &object, None)
        .unwrap_or_else(|errors| panic!("emit: {errors:?}"));
    let link = crate::common::linker(&[&object], &base).output().unwrap();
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

/// What `source` prints after the macros and the caller's `tmp`.
fn printed(source: &str) -> String {
    run(&format!("{MACROS}{source}"))
}

#[test]
fn a_macro_without_a_result_type_does_not_capture_the_callers_names() {
    assert_eq!(
        printed(
            r#"
println "${add tmp} ${quoted_add tmp} ${compiled_add tmp}"
"#
        ),
        "11 11 11\n"
    );
}

#[test]
fn an_interpolation_reads_the_names_where_its_string_was_written() {
    assert_eq!(
        printed(
            r#"
macro show: Expr -> Expr = value => parse_quote {
    {
        let tmp = $value
        "$tmp ${tmp + 1} ${add tmp}"
    }
}
macro quoted_show = value: Expr => quote {
    {
        let tmp = $value
        "$tmp ${tmp + 1} ${add tmp}"
    }
}
macro after: Expr -> Expr = value => parse_quote {
    {
        let tmp = 99
        $value
    }
}
println (show 5)
println (quoted_show 5)
println (after "$tmp ${tmp + 1}")
"#
        ),
        "5 6 6\n5 6 6\n10 11\n"
    );
}

#[test]
fn a_macro_can_pass_a_name_it_binds_to_another_macro() {
    assert_eq!(
        printed(
            r#"
macro passes: Expr -> Expr = value => parse_quote {
    {
        let tmp = 100
        same tmp + $value
    }
}
macro nests: Expr -> Expr = value => parse_quote {
    {
        let tmp = 100
        quoted_add (tmp + $value)
    }
}
macro branches: Expr -> Expr = value => parse_quote {
    {
        let tmp = 100
        if (tmp == 100) { tmp } else { $value }
    }
}
println "${passes tmp} ${nests tmp} ${branches tmp}"
"#
        ),
        "110 111 100\n"
    );
}

#[test]
fn a_macro_can_pass_a_name_the_caller_does_not_have() {
    assert_eq!(
        printed(
            r#"
macro doubles: Expr -> Expr = value => parse_quote {
    {
        let mine = $value
        let total = if (mine == 4) { mine + mine } else { 0 }
        "$total"
    }
}
println (doubles 4)
"#
        ),
        "8\n"
    );
}
