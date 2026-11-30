//! Trait-method and method calls whose argument or receiver is `Never`. The
//! checker stops before it resolves such a callee, so lowering must treat the
//! call as unreachable and evaluate only the diverging operand.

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

fn lower(source: &str) -> LoweredModule {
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
    Lowerer::new()
        .lower(&typed)
        .unwrap_or_else(|errors| panic!("lower: {errors:?}"))
}

/// Builds and runs a program, returning its exit status and output.
#[cfg(unix)]
fn execute(source: &str) -> std::process::Output {
    let lowered = lower(source);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!(
        "staple-diverging-receivers-{}-{nonce}",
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
    output
}

#[cfg(unix)]
fn assert_panics(source: &str, expected: &str) {
    let output = execute(source);
    assert_eq!(
        output.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8(output.stderr).unwrap(), expected);
}

#[cfg(unix)]
#[test]
fn trait_path_call_on_a_never_argument_panics() {
    assert_panics(
        concat!(
            "def run = () => {\n",
            "    let _x: I32 = Clone.clone (panic \"reached\")\n",
            "}\n",
            "run ()\n",
        ),
        "panic: reached at <stdin>.sta:2:32\n",
    );
}

#[cfg(unix)]
#[test]
fn method_call_on_a_never_receiver_panics() {
    assert_panics(
        concat!(
            "def run = () => {\n",
            "    let _x = (panic \"reached\").to_string ()\n",
            "}\n",
            "run ()\n",
        ),
        "panic: reached at <stdin>.sta:2:15\n",
    );
}

#[cfg(unix)]
#[test]
fn top_level_calls_on_never_operands_panic() {
    assert_panics(
        "let _x: I32 = Clone.clone (panic \"reached\")\n",
        "panic: reached at <stdin>.sta:1:28\n",
    );
    assert_panics(
        "let _x: String = (panic \"reached\").to_string ()\n",
        "panic: reached at <stdin>.sta:1:19\n",
    );
}
