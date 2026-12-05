//! An unannotated lambda passed as an argument, directly or through an
//! unannotated `let`, is checked against the parameter's effect row by its
//! real effects.

// Test binaries compile the standard library many times over; mimalloc keeps
// the compiler's small allocations from dominating the suite.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use staple_compiler::{NameResolver, ProgramLoader, TypeChecker, TypedModule};
use staple_syntax::Diagnostic;
use std::path::Path;

fn check(source: &str) -> Result<TypedModule, Vec<Diagnostic>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let program = ProgramLoader::new()
        .with_standard_library_root(root.join("stdlib"))
        .load_source(source, root)
        .unwrap_or_else(|error| panic!("load: {error}"));
    let resolved = NameResolver::new().resolve_program(program)?;
    TypeChecker::new().check(resolved)
}

fn accepted(source: &str) {
    if let Err(diagnostics) = check(source) {
        panic!("expected the program to check, got {diagnostics:?}");
    }
}

/// Asserts the program is rejected with a diagnostic containing `needle`.
fn rejected(source: &str, needle: &str) {
    let diagnostics = check(source)
        .err()
        .expect("expected the program to be rejected");
    assert!(
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains(needle)),
        "no diagnostic contains {needle:?}: {diagnostics:?}",
    );
}

const PURE_CALL: &str = "def call = f: (() ->{} I32) => f ()\n";

#[test]
fn an_io_lambda_argument_is_rejected_by_a_pure_parameter() {
    rejected(
        &format!(
            "use std.io.println\n{PURE_CALL}def main = () => {{\n    let x = call (() => {{ println \"hi\"; 1 }})\n    ()\n}}\n"
        ),
        "found `() ->{IO} I32`",
    );
}

#[test]
fn a_lambda_writing_a_captured_binding_is_rejected_by_a_pure_parameter() {
    rejected(
        &format!(
            "{PURE_CALL}def main = () => {{\n    let mut n = 0\n    let x = call (() => {{ n = n + 1; n }})\n    ()\n}}\n"
        ),
        "found `() ->{state} I32`",
    );
}

#[test]
fn a_lambda_writing_a_module_binding_is_rejected_by_a_pure_parameter() {
    rejected(
        &format!(
            "let mut counter = 0\n{PURE_CALL}def main = () => {{\n    let x = call (() => {{ counter = counter + 1; 1 }})\n    ()\n}}\n"
        ),
        "found `() ->{state} I32`",
    );
}

#[test]
fn a_let_bound_lambda_writing_state_is_rejected_by_a_pure_parameter() {
    rejected(
        &format!(
            "{PURE_CALL}def main = () => {{\n    let mut n = 0\n    let g = () => {{ n = n + 1; n }}\n    let x = call g\n    ()\n}}\n"
        ),
        "found `() ->{state} I32`",
    );
}

#[test]
fn a_let_bound_io_lambda_is_rejected_by_a_pure_parameter() {
    rejected(
        &format!(
            "use std.io.println\n{PURE_CALL}def main = () => {{\n    let g = () => {{ println \"hi\"; 1 }}\n    let x = call g\n    ()\n}}\n"
        ),
        "found `() ->{IO} I32`",
    );
}

/// The lambda's state effect comes from the function it calls, not its own
/// body.
#[test]
fn a_lambda_calling_a_state_writing_function_is_rejected_by_a_pure_parameter() {
    rejected(
        &format!(
            "let mut counter = 0\ndef bump = () => {{ counter = counter + 1; 1 }}\n{PURE_CALL}def main = () => {{\n    let x = call (() => bump ())\n    ()\n}}\n"
        ),
        "{state}",
    );
}

#[test]
fn an_adapter_rejects_a_lambda_writing_state() {
    rejected(
        concat!(
            "use std.io.println\n",
            "def main = () => {\n",
            "    let mut total = 0\n",
            "    let xs = (0 .. 3) |> map (x => { total = total + x; x }) |> to_list\n",
            "    println \"${total}\"\n",
            "}\n",
        ),
        "found `move I32 ->{state} I32`",
    );
}

#[test]
fn a_lambda_reading_state_is_accepted_by_a_state_read_parameter() {
    accepted(concat!(
        "def call = f: (() ->{state.read} I32) => f ()\n",
        "def main = () => {\n",
        "    let mut n = 0\n",
        "    let x = call (() => n)\n",
        "    ()\n",
        "}\n",
    ));
}

#[test]
fn a_lambda_within_the_parameter_row_is_accepted() {
    accepted(concat!(
        "use std.io.(IO, println)\n",
        "def call = f: (() ->{IO} I32) => f ()\n",
        "def main = () => {\n",
        "    let a = call (() => { println \"hi\"; 1 })\n",
        "    let b = call (() => 1)\n",
        "    ()\n",
        "}\n",
    ));
}

/// The parameter's types still reach an unannotated lambda parameter when
/// the parameter's row is not empty.
#[test]
fn a_lambda_takes_its_parameter_types_from_an_effectful_parameter() {
    accepted(concat!(
        "use std.io.(IO, println)\n",
        "def each: (I32 ->{IO} ()) ->{IO} () = f => f 1\n",
        "def main = () => each (x => println \"${x + 1}\")\n",
    ));
}

#[test]
fn a_lambda_passed_to_an_effect_parameter_is_accepted() {
    accepted(concat!(
        "use std.io.(IO, println)\n",
        "def apply: <effect E> (() ->{E} I32) ->{E} I32 = <effect E> f => f ()\n",
        "def main = () => {\n",
        "    let x = apply (() => { println \"hi\"; 1 })\n",
        "    ()\n",
        "}\n",
    ));
}

#[test]
fn a_pure_lambda_is_accepted_by_a_pure_parameter() {
    accepted(&format!(
        "{PURE_CALL}def main = () => {{\n    let x = call (() => 1)\n    ()\n}}\n"
    ));
}
