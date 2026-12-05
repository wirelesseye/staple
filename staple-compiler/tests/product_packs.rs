//! Product packs: a trait implemented once for products of every length, by
//! recursing on a head element and a rest element `...T`.

mod common;

// Test binaries compile the standard library many times over; mimalloc keeps
// the compiler's small allocations from dominating the suite.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use inkwell::context::Context;
use staple_compiler::{CodeGenerator, Lowerer, NameResolver, ProgramLoader, TypeChecker};
use staple_syntax::Diagnostic;
use std::{
    path::Path,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

fn check(source: &str) -> Result<staple_compiler::TypedModule, Vec<Diagnostic>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let program = ProgramLoader::new()
        .with_standard_library_root(root.join("stdlib"))
        .load_source(source, root)
        .unwrap_or_else(|error| panic!("load: {error}"));
    let resolved = NameResolver::new().resolve_program(program)?;
    TypeChecker::new().check(resolved)
}

fn check_errors(source: &str) -> Vec<String> {
    check(source)
        .expect_err("source should fail checking")
        .into_iter()
        .map(|diagnostic| diagnostic.message)
        .collect()
}

#[cfg(unix)]
fn run(source: &str) -> String {
    let typed = check(source).unwrap_or_else(|errors| panic!("check: {errors:?}"));
    let lowered = Lowerer::new()
        .lower(&typed)
        .unwrap_or_else(|errors| panic!("lower: {errors:?}"));
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("staple-packs-{}-{nonce}", std::process::id()));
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

/// `Make` builds a value from a counter, so each output shows which
/// implementation produced each position and in what order.
const MAKE: &str = r#"
trait Make T {
    make: I32 -> T
}

impl Make I32 {
    make = n => n
}

impl Make Bool {
    make = n => n > 0
}

impl<H, T where Make H, Make T> Make (H, ...T) {
    make = n => (Make.make.<H> n, ...Make.make.<T> (n + 1))
}

impl<H, T where Make H, Make T> Make (H; ...T) {
    make = n => (Make.make.<H> n; ...Make.make.<T> (n + 10))
}
"#;

#[cfg(unix)]
#[test]
fn rest_implementations_build_products_of_every_length() {
    let output = run(&format!(
        "{MAKE}{}",
        r#"
use std.io.println

let pair: (I32, Bool) = Make.make 0
println "${pair:?}"
let four: (I32, I32, I32, Bool) = Make.make 5
println "${four:?}"
let named: (x: I32, y: I32) = Make.make 7
println "${named:?}"
let slotted: (I32; I32; Bool) = Make.make 1
println "${slotted:?}"
"#
    ));
    assert_eq!(
        output,
        "(0, True)\n(5, 6, 7, True)\n(x: 7, y: 8)\n(1; 11; True)\n"
    );
}

/// A pack is a list of element types, so a product element stays one
/// element: `(I32, (I32, Bool))` recurses into the pair instead of
/// flattening it, and its instance stays apart from `(I32, I32, Bool)`'s.
#[cfg(unix)]
#[test]
fn nested_products_stay_nested() {
    let output = run(&format!(
        "{MAKE}{}",
        r#"
use std.io.println

let nested: (I32, (I32, Bool)) = Make.make 1
println "${nested:?}"
let flat: (I32, I32, Bool) = Make.make 1
println "${flat:?}"
let mixed: ((I32, I32), I32, (Bool, I32)) = Make.make (0 - 1)
println "${mixed:?}"
"#
    ));
    assert_eq!(
        output,
        "(1, (2, True))\n(1, 2, True)\n((-1, 0), 0, (True, 2))\n"
    );
}

/// A value of type `(...T)` can be bound before it is spread, whatever the
/// pack's length turns out to be.
#[cfg(unix)]
#[test]
fn pack_values_can_be_bound() {
    let output = run(r#"
use std.io.println

trait Make T {
    make: I32 -> T
}

impl Make I32 {
    make = n => n
}

impl<H, T where Make H, Make T> Make (H, ...T) {
    make = n => {
        let rest = Make.make.<T> (n + 1)
        (Make.make.<H> n, ...rest)
    }
}

let flat: (I32, I32, I32) = Make.make 1
println "${flat:?}"
let nested: (I32, (I32, I32)) = Make.make 1
println "${nested:?}"
"#);
    assert_eq!(output, "(1, 2, 3)\n(1, (2, 3))\n");
}

#[test]
fn rest_headers_match_only_products_of_their_kind() {
    let only_rest = r#"
trait Count T {
    count: () -> T
}

impl Count I32 {
    count = () => 1
}

impl<H, T where Count H, Count T> Count (H; ...T) {
    count = () => (Count.count.<H> (); ...Count.count.<T> ())
}
"#;
    check(&format!(
        "{only_rest}def ok = () => (I32; I32) :: Count.count ()\n"
    ))
    .unwrap_or_else(|errors| panic!("check: {errors:?}"));
    // A plain product doesn't match a slotted rest header.
    let errors = check_errors(&format!(
        "{only_rest}def plain = () => (I32, I32) :: Count.count ()\n"
    ));
    assert!(
        errors
            .iter()
            .any(|message| message.contains("no trait implementation")),
        "{errors:?}"
    );
    // The two-position minimum: `(H; ...T)` never matches `Bool` as `(Bool)`.
    let errors = check_errors(&format!(
        "{only_rest}def single = () => Bool :: Count.count ()\n"
    ));
    assert!(
        errors
            .iter()
            .any(|message| message.contains("no trait implementation")),
        "{errors:?}"
    );
}

#[test]
fn rest_headers_overlap_matching_products() {
    let errors = check_errors(&format!(
        "{MAKE}{}",
        r#"
impl Make (I32, I32) {
    make = n => (n, n)
}
"#
    ));
    assert!(
        errors
            .iter()
            .any(|message| message.contains("duplicate trait implementation")),
        "{errors:?}"
    );
    // A product too short for the rest header's prefix doesn't overlap it.
    check(
        r#"
trait Pick T {
    pick: () -> T
}

impl<A, B, C, T> Pick (A, B, C, ...T) {
    pick = () => Pick.pick ()
}

impl Pick (I32, I32) {
    pick = () => (1, 2)
}
"#,
    )
    .unwrap_or_else(|errors| panic!("check: {errors:?}"));
}

#[test]
fn packs_may_only_end_a_top_level_header_product() {
    let base = "trait Other T {\n    other: () -> T\n}\n";
    for header in [
        "impl<T> Other (...T, ...T) {\n    other = () => Other.other ()\n}\n",
        "impl<T> Other List<(I32, ...T)> {\n    other = () => Other.other ()\n}\n",
    ] {
        let errors = check_errors(&format!("{base}{header}"));
        assert!(
            errors
                .iter()
                .any(|message| message.contains("must end a top-level product")),
            "{header}: {errors:?}"
        );
    }
    let errors = check_errors(&format!(
        "{base}{}",
        "impl<H, T> Other (H, ...T, List<T>) {\n    other = () => Other.other ()\n}\n"
    ));
    assert!(
        errors
            .iter()
            .any(|message| message.contains("rest element")),
        "{errors:?}"
    );
}
