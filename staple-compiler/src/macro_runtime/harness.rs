//! Test-only support for running macro code in-process.
//!
//! A check program is the same program the closure check resolves and type
//! checks. Here it is lowered and emitted, then executed by LLVM's JIT with
//! the syntax runtime's symbols mapped to their host functions. A check program
//! holds the whole standard library, as a real build does, and costs seconds to
//! compile, so a test puts its probes in one program and runs them together.

use std::path::{Path, PathBuf};

use staple_project::PackageId;
use staple_syntax::{Diagnostic, Item};

use crate::macro_expand::check_program::{CheckMode, build_check_program_with, check_programs};
use crate::macro_expand::lower_quote::TemplateTable;
use crate::{
    CodeGenerator, LoweredModule, Lowerer, NameResolver, Program, ProgramLoader, TypeChecker,
    TypedModule,
};

pub(crate) fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the compiler crate is in the workspace")
        .to_path_buf()
}

pub(crate) fn standard_library_root() -> PathBuf {
    workspace_root().join("stdlib")
}

/// One package's check program, built from the closures of the macros that
/// were invoked (or of every macro).
pub(crate) struct CheckRun {
    pub(crate) package: Option<PackageId>,
    pub(crate) program: Program,
    pub(crate) templates: TemplateTable,
    /// The expanded program the check program was built from. It shares the
    /// check program's module ids, and it still declares every macro, which a
    /// closure-only check program doesn't.
    pub(crate) expanded: Program,
}

/// Expands `source` with the closure check on, and builds each package's
/// check program.
pub(crate) fn check_runs(source: &str, mode: CheckMode) -> Vec<CheckRun> {
    check_runs_with(source, mode, true)
}

/// Like [`check_runs`], but a dependency package contributes only the closure
/// items a checked macro reaches. That is enough for an executable test and
/// keeps unrelated library code out of the JIT.
pub(crate) fn check_runs_with(
    source: &str,
    mode: CheckMode,
    whole_dependencies: bool,
) -> Vec<CheckRun> {
    check_runs_from(source, mode, whole_dependencies, &standard_library_root())
}

fn check_runs_from(
    source: &str,
    mode: CheckMode,
    whole_dependencies: bool,
    library: &std::path::Path,
) -> Vec<CheckRun> {
    let root = workspace_root();
    let program = ProgramLoader::new()
        .with_standard_library_root(library.to_path_buf())
        .load_source(source, &root)
        .expect("the source should load");
    let (program, analysis, _) =
        crate::macro_expand::expand_program_checked(program, true, Some(mode), false)
            .expect("the source should expand");
    let snapshot = analysis.check.expect("the check snapshot is kept");
    let mut next = analysis.next_syntax_id;
    if whole_dependencies {
        return check_programs(&program, &snapshot, &mut next)
            .into_iter()
            .map(|(package, _macros, check, templates)| CheckRun {
                package,
                program: check,
                templates,
                expanded: program.clone(),
            })
            .collect();
    }
    let mut packages = Vec::new();
    for checked in &snapshot.macros {
        let package = program.package_of(checked.module);
        if !packages.contains(&package) {
            packages.push(package);
        }
    }
    packages
        .into_iter()
        .map(|package| {
            let checked = snapshot
                .macros
                .iter()
                .filter(|checked| program.package_of(checked.module) == package)
                .collect::<Vec<_>>();
            let (check, templates) =
                build_check_program_with(&program, &snapshot, package, &checked, &mut next, false);
            CheckRun {
                package,
                program: check,
                templates,
                expanded: program.clone(),
            }
        })
        .collect()
}

/// The check program of the package `source` itself defines, with every macro
/// checked. Falls back to the first program when no package owns the source.
pub(crate) fn check_run_for(source: &str) -> CheckRun {
    check_run_for_with(source, true)
}

/// Like [`check_run_for`], choosing whether dependencies are whole programs
/// or only the closure items reached.
pub(crate) fn check_run_for_with(source: &str, whole_dependencies: bool) -> CheckRun {
    let mode = if whole_dependencies {
        CheckMode::All
    } else {
        CheckMode::Invoked
    };
    let mut runs = check_runs_with(source, mode, whole_dependencies);
    assert!(
        !runs.is_empty(),
        "the source should produce a check program"
    );
    if runs.len() == 1 {
        return runs.remove(0);
    }
    // The source's own package has the closure items; dependency packages can
    // have no entry items at all.
    let own = runs
        .iter()
        .rposition(|run| !entry_items(run).is_empty())
        .unwrap_or(runs.len() - 1);
    runs.remove(own)
}

/// Resolves and type-checks a check program.
pub(crate) fn check(run: &CheckRun) -> Result<TypedModule, Vec<Diagnostic>> {
    let next_syntax_id = run.program.next_syntax_id();
    let (resolved, diagnostics) =
        NameResolver::pre_expanded(next_syntax_id).resolve_program_recovering(run.program.clone());
    if !diagnostics.is_empty() {
        return Err(diagnostics);
    }
    let resolved = resolved.ok_or_else(|| {
        vec![Diagnostic::new(
            staple_syntax::Span::Compiler,
            "the check program could not be resolved",
        )]
    })?;
    TypeChecker::new().check(resolved)
}

/// Lowers a checked check program.
pub(crate) fn lower(module: &TypedModule) -> Result<LoweredModule, Vec<Diagnostic>> {
    Lowerer::new().lower(module)
}

/// Resolves, checks and lowers a check program for execution. Dependency
/// packages are linked from their prebuilt objects, so the JIT only emits the
/// package under test and the generic templates it instantiates.
pub(crate) fn lower_run(run: &CheckRun) -> Result<LoweredModule, Vec<Diagnostic>> {
    lower(&check(run)?)
}

/// Finds the concrete instance symbol a source function's name lowered to.
pub(crate) fn instance_symbol(lowered: &LoweredModule, name: &str) -> Option<String> {
    lowered.planned_instance_names(name).into_iter().next()
}

/// [`check_run_for`] against a standard library at `library`, for a test that
/// needs internals macro code can't reach.
#[cfg(test)]
pub(crate) fn check_run_with_library(source: &str, library: &std::path::Path) -> CheckRun {
    let mut runs = check_runs_from(source, CheckMode::All, true, library);
    assert!(
        !runs.is_empty(),
        "the source should produce a check program"
    );
    let own = runs
        .iter()
        .rposition(|run| !entry_items(run).is_empty())
        .unwrap_or(runs.len() - 1);
    runs.remove(own)
}

/// Runs `f` with a JIT engine holding `lowered`.
///
/// The syntax runtime's symbols are mapped from its table, so compiled macro
/// code calls the host's implementations. A test that provides its own extern
/// function maps it inside `f`.
pub(crate) fn with_jit<T>(
    lowered: &LoweredModule,
    f: impl FnOnce(&inkwell::execution_engine::ExecutionEngine<'_>) -> T,
) -> T {
    with_jit_threshold(lowered, None, f)
}

/// Like [`with_jit`], with the allocated bytes that start the first collection.
pub(crate) fn with_jit_threshold<T>(
    lowered: &LoweredModule,
    collection_threshold: Option<u64>,
    f: impl FnOnce(&inkwell::execution_engine::ExecutionEngine<'_>) -> T,
) -> T {
    let context = inkwell::context::Context::create();
    let text = CodeGenerator::new(&context)
        .compile_module(lowered)
        .expect("the check program should emit");
    let buffer = inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
        text.as_bytes(),
        "macro-check",
    );
    let llvm = context
        .create_module_from_ir(buffer)
        .expect("the IR should parse");
    llvm.verify().expect("the IR should verify");
    if let Some(threshold) = collection_threshold {
        llvm.get_global("__staple_gc_threshold")
            .expect("the collector is linked")
            .set_initializer(&context.i64_type().const_int(threshold, false));
    }
    let engine = llvm
        .create_jit_execution_engine(inkwell::OptimizationLevel::None)
        .expect("the JIT should start");
    for intrinsic in crate::macro_runtime::intrinsics::INTRINSICS {
        if let Some(function) = llvm.get_function(intrinsic.symbol)
            && let Some(binding) = crate::macro_runtime::intrinsics::binding_for(intrinsic.symbol)
        {
            engine.add_global_mapping(&function, binding.address());
        }
    }
    // `main` sets the collector's stack bottom, registers the global roots and
    // runs every module initializer, so plain functions and their globals are
    // ready. Its frame is gone once it returns, so the bottom then moves to this
    // frame, which outlives every call `f` makes.
    type Main = unsafe extern "C" fn() -> i32;
    let main = unsafe { engine.get_function::<Main>("main") }.expect("a whole program has `main`");
    assert_eq!(
        unsafe { main.call() },
        0,
        "module initialization should succeed"
    );
    type SetStackBottom = unsafe extern "C" fn(*mut u8);
    let set_stack_bottom =
        unsafe { engine.get_function::<SetStackBottom>("__staple_gc_set_stack_bottom") }
            .expect("the collector is linked");
    let mut marker = 0u8;
    unsafe { set_stack_bottom.call(&mut marker) };
    f(&engine)
}

/// Makes `run`'s quotation templates the ones compiled quotations fill.
pub(crate) fn install_templates(run: &CheckRun) {
    crate::macro_runtime::quote::install_templates(std::sync::Arc::new(run.templates.clone()));
}

/// One recorded macro call, made again through its compiled entry function.
pub(crate) struct CallOutcome {
    pub(crate) call: crate::macro_expand::compiled_call::RecordedCall,
    /// The compiled result, read by the macro's result category, or why it
    /// could not be read.
    pub(crate) compiled: Result<crate::macro_expand::compiled_call::ExpandedSyntax, String>,
    /// The marks the compiled call used: the first and the next unused one.
    pub(crate) marks: (u64, u64),
}

impl CallOutcome {
    pub(crate) fn name(&self) -> &str {
        &self.call.declaration.name
    }

    pub(crate) fn compiled_text(&self) -> String {
        match &self.compiled {
            Ok(result) => result.text(),
            Err(message) => panic!("`{}` failed: {message}", self.name()),
        }
    }
}

/// The first mark compiled calls use, far from any expansion's own, so a test
/// can tell which marks the compiled call stamped.
pub(crate) const FIRST_COMPILED_MARK: u64 = 1_000_000;

/// Expands `source` while recording its macro calls, then makes every call of
/// a macro `source` defines again through the macro's compiled entry function.
pub(crate) fn compiled_calls(source: &str) -> Vec<CallOutcome> {
    use crate::macro_expand::check_program::entry_function_name;
    use crate::macro_expand::compiled_call::{compiled_result, record_calls};
    use crate::macro_runtime::quote::{CallContext, begin_call, next_mark};

    let (run, calls) = record_calls(|| check_run_for(source));
    let entry = run.program.entry();
    let calls = calls
        .into_iter()
        .filter(|call| call.definition_module == entry)
        .collect::<Vec<_>>();
    let lowered = lower_run(&run).expect("the macros should lower");
    install_templates(&run);
    let mut next_syntax_id = run.program.next_syntax_id();
    with_jit(&lowered, |engine| {
        // A function takes its closure environment first, which a top-level
        // function doesn't use.
        type Entry = unsafe extern "C" fn(*const usize, u64) -> u64;
        let mut mark = FIRST_COMPILED_MARK;
        calls
            .into_iter()
            .map(|call| {
                let name = entry_function_name(&call.declaration);
                let symbol =
                    instance_symbol(&lowered, &crate::resolve::mangle_function_name(&name))
                        .unwrap_or_else(|| panic!("`{name}` is instantiated"));
                let function = unsafe { engine.get_function::<Entry>(&symbol) }
                    .unwrap_or_else(|_| panic!("`{symbol}` is emitted"));
                begin_call(CallContext {
                    definition_module: call.definition_module,
                    next_mark: mark,
                    call_site: call.call_site.clone(),
                    identifier_mark: None,
                });
                let arguments = crate::macro_runtime::args::insert_arguments(&call.arguments);
                let result = unsafe { function.call(std::ptr::null(), arguments) };
                let syntax = crate::macro_runtime::arena::with_arena(|arena| {
                    arena.syntax(result.into()).cloned()
                })
                .expect("an entry function returns syntax");
                crate::macro_runtime::arena::reset();
                let marks = (mark, next_mark());
                mark = marks.1;
                let compiled = compiled_result(&call.result, syntax, &mut next_syntax_id);
                CallOutcome {
                    call,
                    compiled,
                    marks,
                }
            })
            .collect()
    })
}

/// Items of the check program's entry module.
pub(crate) fn entry_items(run: &CheckRun) -> &[Item] {
    &run.program.module(run.program.entry()).syntax.items
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::macro_expand::check_program::CheckMode;

    /// The checked standard-library program lowers. A program with no entry
    /// point leaves closure items unreachable, which is not a failure.
    #[test]
    fn the_standard_library_check_program_lowers() {
        let runs = check_runs("def main = () => 0\n", CheckMode::All);
        assert!(!runs.is_empty(), "the standard library has macros");
        for run in &runs {
            let module = check(run).expect("the check program should check");
            match lower(&module) {
                Ok(_) => {}
                Err(diagnostics) => {
                    let real = diagnostics
                        .iter()
                        .map(ToString::to_string)
                        .filter(|message| {
                            !message.contains("is not reachable from any runtime root")
                        })
                        .collect::<Vec<_>>();
                    assert!(real.is_empty(), "{real:#?}");
                }
            }
        }
    }

    /// Compiles `source` once and runs each named zero-argument `I32` probe.
    fn run_probes(source: &str, probes: &[(&str, i32)]) {
        let source = format!(
            "use std.syntax.*\n{source}\nmacro touch = () => {{\n    let _ = {}\n    syntax_from_string \"()\"\n}}\n",
            probes
                .iter()
                .map(|(name, _)| format!("{name} ()"))
                .collect::<Vec<_>>()
                .join(" + ")
        );
        let run = check_run_for(&source);
        let lowered = lower_run(&run).expect("the probes should lower");
        install_templates(&run);
        with_jit(&lowered, |engine| {
            type Probe = unsafe extern "C" fn(*const usize) -> i32;
            for (name, expected) in probes {
                let symbol = instance_symbol(&lowered, name)
                    .unwrap_or_else(|| panic!("`{name}` is instantiated"));
                let probe = unsafe { engine.get_function::<Probe>(&symbol).unwrap() };
                eprintln!("running {name}");
                assert_eq!(unsafe { probe.call(std::ptr::null()) }, *expected, "{name}");
            }
        });
    }

    #[test]
    fn streams_and_text_run_through_the_intrinsics() {
        run_probes(
            r#"
def round_trip: () -> I32 = () => match (string_from_syntax (syntax_from_string "one two") == "one two") {
    True => 1,
    False => 0,
}
def empty_stream: () -> I32 = () => match (is_empty (stream (syntax_from_string "  "))) {
    True => 1,
    False => 0,
}
def non_empty_stream: () -> I32 = () => match (is_empty (stream (syntax_from_string "one"))) {
    True => 0,
    False => 1,
}
def parses_all: () -> I32 = () => match (Parse.parse_all.<Syntax> (syntax_from_string "one two")) {
    Ok value => match (string_from_syntax value == "one two") { True => 1, False => 0 },
    ParseError _ => 0,
}
def direct_error: () -> I32 = () => {
    let input = stream (syntax_from_string "one two")
    let error = error_at ...(input; "unexpected syntax")
    match error {
        ParseError (message) => match (message == "unexpected syntax at line 1, column 1") { True => 1, False => 0 },
    }
}
"#,
            &[
                ("round_trip", 1),
                ("empty_stream", 1),
                ("non_empty_stream", 1),
                ("parses_all", 1),
                ("direct_error", 1),
            ],
        );
    }

    #[test]
    fn parse_implementations_run_in_compiled_code() {
        run_probes(
            r#"
def expr_is_greedy: () -> I32 = () => {
    let mut input = stream (syntax_from_string "a + b, c")
    let value: Expr = match (Parse.parse.<Expr> input) {
        Ok value => value,
        ParseError _ => Ident "missing",
    }
    match (string_from_syntax (Splice.splice value) == "a + b") {
        True => match (string_from_syntax (remaining input) == ", c") { True => 1, False => 0 },
        False => 0,
    }
}
def option_backtracks: () -> I32 = () => {
    let mut input = stream (syntax_from_string "y")
    let absent: Option<Ident<"x">> = None
    let value: Option<Ident<"x">> = match (Parse.parse.<Option<Ident<"x">>> input) {
        Ok value => value,
        ParseError _ => absent,
    }
    match value {
        None => match (string_from_syntax (remaining input) == "y") { True => 1, False => 0 },
        Some _ => 0,
    }
}
def comma_product_allows_one_trailing_comma: () -> I32 = () => {
    let parsed: Result<(Ident<String>, Ident<String>), ParseError> =
        Parse.parse_all.<(Ident<String>, Ident<String>)> (syntax_from_string "a, b,")
    match parsed {
        Ok (first, second) => match (first.* == "a") {
            True => match (second.* == "b") { True => 1, False => 0 },
            False => 0,
        },
        ParseError _ => 0,
    }
}
def syntax_node_reads_one_atom: () -> I32 = () => {
    let mut input = stream (syntax_from_string "(a b) c")
    let node: SyntaxNode = match (Parse.parse.<SyntaxNode> input) {
        Ok value => value,
        ParseError _ => Comma,
    }
    match (string_from_syntax (Splice.splice node) == "(a b)") {
        True => match (string_from_syntax (remaining input) == " c") { True => 1, False => 0 },
        False => 0,
    }
}
def syntax_node_reads_a_not_with_its_atom: () -> I32 = () => {
    let mut input = stream (syntax_from_string "!(a b) !!c d")
    let first: SyntaxNode = match (Parse.parse.<SyntaxNode> input) {
        Ok value => value,
        ParseError _ => Comma,
    }
    let second: SyntaxNode = match (Parse.parse.<SyntaxNode> input) {
        Ok value => value,
        ParseError _ => Comma,
    }
    match (string_from_syntax (Splice.splice first) == "!(a b)") {
        True => match (string_from_syntax (Splice.splice second) == "!!c") {
            True => match (string_from_syntax (remaining input) == " d") { True => 1, False => 0 },
            False => 0,
        },
        False => 0,
    }
}
def fork_commits: () -> I32 = () => {
    let mut input = stream (syntax_from_string "a b")
    let mut fork = input
    let first: Ident<String> = match (Parse.parse.<Ident<String>> fork) {
        Ok value => value,
        ParseError _ => Ident "missing",
    }
    input = fork
    let second: Ident<String> = match (Parse.parse.<Ident<String>> input) {
        Ok value => value,
        ParseError _ => Ident "missing",
    }
    match (first.* == "a") {
        True => match (second.* == "b") { True => 1, False => 0 },
        False => 0,
    }
}
def failed_parse_leaves_the_stream: () -> I32 = () => {
    let mut input = stream (syntax_from_string "=")
    match (Parse.parse.<Ident<String>> input) {
        Ok _ => 0,
        ParseError _ => match (string_from_syntax (remaining input) == "=") { True => 1, False => 0 },
    }
}
def delimiter_parses: () -> I32 = () => {
    let parsed: Result<Parenthesized<Sequence<Ident<String>>>, ParseError> =
        Parse.parse_all.<Parenthesized<Sequence<Ident<String>>>> (syntax_from_string "(a b)")
    match parsed {
        Ok value => match (string_from_syntax (Splice.splice value) == "(a b)") { True => 1, False => 0 },
        ParseError _ => 0,
    }
}
def sequence_parses: () -> I32 = () => {
    let parsed: Result<Sequence<Ident<String>>, ParseError> =
        Parse.parse_all.<Sequence<Ident<String>>> (syntax_from_string "a b c")
    match parsed {
        Ok value => match (string_from_syntax (Splice.splice value) == "a b c") { True => 1, False => 0 },
        ParseError _ => 0,
    }
}
def separated_parses: () -> I32 = () => {
    let parsed: Result<Separated<Ident<String>, Comma>, ParseError> =
        Parse.parse_all.<Separated<Ident<String>, Comma>> (syntax_from_string "a, b,")
    match parsed {
        Ok value => match (string_from_syntax (Splice.splice value) == "a, b,") { True => 1, False => 0 },
        ParseError _ => 0,
    }
}
def separated_keeps_its_comments: () -> I32 = () => {
    let parsed: Result<Separated<Expr, Comma>, ParseError> =
        Parse.parse_all.<Separated<Expr, Comma>> (syntax_from_string "f a,  g b // note\n, h")
    match parsed {
        Ok value => match (string_from_syntax (Splice.splice value) == "f a,  g b // note\n, h") { True => 1, False => 0 },
        ParseError _ => 0,
    }
}
def sequence_keeps_its_layout: () -> I32 = () => {
    let parsed: Result<Sequence<Item>, ParseError> =
        Parse.parse_all.<Sequence<Item>> (syntax_from_string "type A = I32\n// B\ntype B = I32")
    match parsed {
        Ok value => match (string_from_syntax (Splice.splice value) == "type A = I32\n// B\ntype B = I32") { True => 1, False => 0 },
        ParseError _ => 0,
    }
}
def unchanged_list_splices_to_one_handle: () -> I32 = () => {
    let parsed: Result<Sequence<Ident<String>>, ParseError> =
        Parse.parse_all.<Sequence<Ident<String>>> (syntax_from_string "a  b")
    match parsed {
        Ok value => {
            let first = Splice.splice value
            match (same_syntax ...(first; Splice.splice value)) {
                True => match (string_from_syntax first == "a  b") { True => 1, False => 0 },
                False => 0,
            }
        },
        ParseError _ => 0,
    }
}
def visibility_parses: () -> I32 = () => {
    let parsed: Result<Visibility, ParseError> =
        Parse.parse_all.<Visibility> (syntax_from_string "pub(package)")
    match parsed {
        Ok value => match value { Package => 1, Public => 0, Private => 0 },
        ParseError _ => 0,
    }
}
def type_parses: () -> I32 = () => {
    let parsed: Result<Type, ParseError> = Parse.parse_all.<Type> (syntax_from_string "I32")
    match parsed {
        Ok value => match (string_from_syntax (Splice.splice value) == "I32") { True => 1, False => 0 },
        ParseError _ => 0,
    }
}
def pattern_parses: () -> I32 = () => {
    let parsed: Result<Pattern, ParseError> = Parse.parse_all.<Pattern> (syntax_from_string "Some x")
    match parsed {
        Ok value => match (string_from_syntax (Splice.splice value) == "Some x") { True => 1, False => 0 },
        ParseError _ => 0,
    }
}
def item_parses: () -> I32 = () => {
    let parsed: Result<Item, ParseError> = Parse.parse_all.<Item> (syntax_from_string "type Foo = I32")
    match parsed {
        Ok value => match (string_from_syntax (Splice.splice value) == "type Foo = I32") { True => 1, False => 0 },
        ParseError _ => 0,
    }
}
def modifier_parses: () -> I32 = () => {
    let parsed: Result<Modifier, ParseError> = Parse.parse_all.<Modifier> (syntax_from_string "@mark")
    match parsed {
        Ok value => match (string_from_syntax (Splice.splice value) == "@mark") { True => 1, False => 0 },
        ParseError _ => 0,
    }
}
def bracketed_parses: () -> I32 = () => {
    let parsed: Result<Bracketed<Sequence<Ident<String>>>, ParseError> =
        Parse.parse_all.<Bracketed<Sequence<Ident<String>>>> (syntax_from_string "[a b]")
    match parsed {
        Ok value => match (string_from_syntax (Splice.splice value) == "[a b]") { True => 1, False => 0 },
        ParseError _ => 0,
    }
}
def identifier_spelling_is_checked: () -> I32 = () => {
    match (Parse.parse_all.<Ident<"else">> (syntax_from_string "other")) {
        Ok _ => 0,
        ParseError (message) => match (message == "expected Ident<\"else\"> at line 1, column 1") {
            True => 1,
            False => 0,
        },
    }
}
def identifier_spelling_accepts_its_name: () -> I32 = () => {
    match (Parse.parse_all.<Ident<"else">> (syntax_from_string "else")) {
        Ok value => match (string_from_syntax (Splice.splice value) == "else") { True => 1, False => 0 },
        ParseError _ => 0,
    }
}
def parse_errors_name_the_position: () -> I32 = () => {
    match (Parse.parse_all.<Equals> (syntax_from_string "not-equals")) {
        Ok _ => 0,
        ParseError (message) => match (message == "expected Equals at line 1, column 1") {
            True => 1,
            False => 0,
        },
    }
}
type I = Ident<String>
def outcome_is: (String; String) -> I32 = (outcome; expected) => match (outcome == expected) {
    True => 1,
    False => 0,
}
def pair_parses: () -> I32 = () => match (Parse.parse_all.<(Ident<String>, Ident<String>)> (syntax_from_string "a, b")) {
    Ok _ => outcome_is "ok" "ok",
    ParseError (message) => outcome_is message "ok",
}
def pair_takes_one_trailing_comma: () -> I32 = () => match (Parse.parse_all.<(Ident<String>, Ident<String>)> (syntax_from_string "a, b,")) {
    Ok _ => outcome_is "ok" "ok",
    ParseError (message) => outcome_is message "ok",
}
def pair_leaves_a_second_trailing_comma: () -> I32 = () => match (Parse.parse_all.<(Ident<String>, Ident<String>)> (syntax_from_string "a, b,,")) {
    Ok _ => outcome_is "ok" "unexpected syntax at line 1, column 5",
    ParseError (message) => outcome_is message "unexpected syntax at line 1, column 5",
}
def pair_needs_a_comma_between: () -> I32 = () => match (Parse.parse_all.<(Ident<String>, Ident<String>)> (syntax_from_string "a b")) {
    Ok _ => outcome_is "ok" "expected Comma at line 1, column 3",
    ParseError (message) => outcome_is message "expected Comma at line 1, column 3",
}
def pair_needs_a_comma_after: () -> I32 = () => match (Parse.parse_all.<(Ident<String>, Ident<String>)> (syntax_from_string "a, b c")) {
    Ok _ => outcome_is "ok" "expected Comma at line 1, column 6",
    ParseError (message) => outcome_is message "expected Comma at line 1, column 6",
}
def pair_reports_a_missing_element: () -> I32 = () => match (Parse.parse_all.<(Ident<String>, Ident<String>)> (syntax_from_string "a,")) {
    Ok _ => outcome_is "ok" "expected Ident<String> at end of input",
    ParseError (message) => outcome_is message "expected Ident<String> at end of input",
}
def pair_reports_a_missing_second: () -> I32 = () => match (Parse.parse_all.<(Ident<String>, Ident<String>)> (syntax_from_string "a")) {
    Ok _ => outcome_is "ok" "expected Ident<String> at end of input",
    ParseError (message) => outcome_is message "expected Ident<String> at end of input",
}
def pair_reports_a_leading_comma: () -> I32 = () => match (Parse.parse_all.<(Ident<String>, Ident<String>)> (syntax_from_string ", a, b")) {
    Ok _ => outcome_is "ok" "expected Ident<String> at line 1, column 1",
    ParseError (message) => outcome_is message "expected Ident<String> at line 1, column 1",
}
def triple_rejects_an_empty_element: () -> I32 = () => match (Parse.parse_all.<(Ident<String>, Ident<String>, Ident<String>)> (syntax_from_string "a, b,, c")) {
    Ok _ => outcome_is "ok" "expected Ident<String> at line 1, column 6",
    ParseError (message) => outcome_is message "expected Ident<String> at line 1, column 6",
}
def triple_reports_a_missing_third: () -> I32 = () => match (Parse.parse_all.<(Ident<String>, Ident<String>, Ident<String>)> (syntax_from_string "a, b")) {
    Ok _ => outcome_is "ok" "expected Ident<String> at end of input",
    ParseError (message) => outcome_is message "expected Ident<String> at end of input",
}
def triple_takes_one_trailing_comma: () -> I32 = () => match (Parse.parse_all.<(Ident<String>, Ident<String>, Ident<String>)> (syntax_from_string "a, b, c,")) {
    Ok _ => outcome_is "ok" "ok",
    ParseError (message) => outcome_is message "ok",
}
def slotted_pair_parses: () -> I32 = () => match (Parse.parse_all.<(Ident<String>; Ident<String>)> (syntax_from_string "a b")) {
    Ok _ => outcome_is "ok" "ok",
    ParseError (message) => outcome_is message "ok",
}
def slotted_pair_reports_a_missing_second: () -> I32 = () => match (Parse.parse_all.<(Ident<String>; Ident<String>)> (syntax_from_string "a")) {
    Ok _ => outcome_is "ok" "expected Ident<String> at end of input",
    ParseError (message) => outcome_is message "expected Ident<String> at end of input",
}
def slotted_pair_leaves_the_rest: () -> I32 = () => match (Parse.parse_all.<(Ident<String>; Ident<String>)> (syntax_from_string "a b c")) {
    Ok _ => outcome_is "ok" "unexpected syntax at line 1, column 5",
    ParseError (message) => outcome_is message "unexpected syntax at line 1, column 5",
}
def nine_commas_parse: () -> I32 = () => match (Parse.parse_all.<(I, I, I, I, I, I, I, I, I)> (syntax_from_string "a, b, c, d, e, f, g, h, i")) {
    Ok _ => outcome_is "ok" "ok",
    ParseError (message) => outcome_is message "ok",
}
def nine_slots_parse: () -> I32 = () => match (Parse.parse_all.<(I; I; I; I; I; I; I; I; I)> (syntax_from_string "a b c d e f g h i")) {
    Ok _ => outcome_is "ok" "ok",
    ParseError (message) => outcome_is message "ok",
}
"#,
            &[
                ("expr_is_greedy", 1),
                ("option_backtracks", 1),
                ("fork_commits", 1),
                ("failed_parse_leaves_the_stream", 1),
                ("delimiter_parses", 1),
                ("sequence_parses", 1),
                ("separated_parses", 1),
                ("separated_keeps_its_comments", 1),
                ("sequence_keeps_its_layout", 1),
                ("unchanged_list_splices_to_one_handle", 1),
                ("visibility_parses", 1),
                ("type_parses", 1),
                ("pattern_parses", 1),
                ("item_parses", 1),
                ("modifier_parses", 1),
                ("bracketed_parses", 1),
                ("comma_product_allows_one_trailing_comma", 1),
                ("syntax_node_reads_one_atom", 1),
                ("syntax_node_reads_a_not_with_its_atom", 1),
                ("identifier_spelling_is_checked", 1),
                ("identifier_spelling_accepts_its_name", 1),
                ("parse_errors_name_the_position", 1),
                ("pair_parses", 1),
                ("pair_takes_one_trailing_comma", 1),
                ("pair_leaves_a_second_trailing_comma", 1),
                ("pair_needs_a_comma_between", 1),
                ("pair_needs_a_comma_after", 1),
                ("pair_reports_a_missing_element", 1),
                ("pair_reports_a_missing_second", 1),
                ("pair_reports_a_leading_comma", 1),
                ("triple_rejects_an_empty_element", 1),
                ("triple_reports_a_missing_third", 1),
                ("triple_takes_one_trailing_comma", 1),
                ("slotted_pair_parses", 1),
                ("slotted_pair_reports_a_missing_second", 1),
                ("slotted_pair_leaves_the_rest", 1),
                ("nine_commas_parse", 1),
                ("nine_slots_parse", 1),
            ],
        );
    }

    /// A union of spellings names no single identifier to accept, so code
    /// generation rejects it instead of accepting its first member.
    #[test]
    fn identifier_spelling_sets_do_not_compile() {
        let source = r#"use std.syntax.*
def either: () -> I32 = () => match (Parse.parse_all.<Ident<"a" | "b">> (syntax_from_string "b")) {
    Ok _ => 1,
    ParseError _ => 0,
}
macro touch = () => {
    let _ = either ()
    syntax_from_string "()"
}
"#;
        let run = check_run_for(source);
        let lowered = lower_run(&run).expect("the probe should lower");
        let context = inkwell::context::Context::create();
        let diagnostics = CodeGenerator::new(&context)
            .compile_module(&lowered)
            .expect_err("a spelling set should not emit");
        assert!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic.to_string().contains(
                    "an identifier spelling must be one string literal, found \"a\" | \"b\""
                )),
            "{diagnostics:#?}"
        );
    }

    #[test]
    fn node_views_round_trip_and_rebuild() {
        run_probes(
            r#"
def text_is: (Syntax; String) -> I32 = (syntax; expected) => match (string_from_syntax syntax == expected) {
    True => 1,
    False => 0,
}
def expr_round_trip: () -> I32 = () => {
    let syntax = syntax_from_string "f x"
    text_is (Splice.splice (expr_from_syntax syntax)) "f x"
}
def constructed_call: () -> I32 = () => {
    let call: CallExpr = CallExpr (callee: Ident "f", argument: Ident "x")
    text_is (Splice.splice call) "f x"
}
def changed_call: () -> I32 = () => {
    let syntax = syntax_from_string "f x"
    let value = expr_from_syntax syntax
    let call: CallExpr = match value { node: CallExpr => node, _ => CallExpr (callee: Ident "f", argument: Ident "x") }
    let mut changed = call
    changed.argument = Ident "y"
    text_is (Splice.splice changed) "f y"
}
def type_round_trip: () -> I32 = () => {
    let syntax = syntax_from_string "I32"
    text_is (Splice.splice (type_from_syntax syntax)) "I32"
}
def constructed_product: () -> I32 = () => {
    let empty: Sequence<ProductTypeField> = Sequence ()
    let ty: Type = ProductType empty
    text_is (Splice.splice ty) "()"
}
def pattern_round_trip: () -> I32 = () => {
    let syntax = syntax_from_string "x"
    text_is (Splice.splice (pattern_from_syntax syntax)) "x"
}
def constructed_pattern: () -> I32 = () => {
    let name: Ident<String> = Ident "Some"
    let argument: Pattern = BindingPattern (Ident "x")
    let pattern: Pattern = NominalPattern (name: name, argument: argument)
    text_is (Splice.splice pattern) "Some x"
}
def item_round_trip: () -> I32 = () => {
    let syntax = syntax_from_string "type Foo = I32"
    text_is (Splice.splice (item_from_syntax syntax)) "type Foo = I32"
}
def modifier_round_trip: () -> I32 = () => {
    let syntax = syntax_from_string "@mark"
    text_is (Splice.splice (modifier_from_syntax syntax)) "@mark"
}
def type_parameters_round_trip: () -> I32 = () => {
    let syntax = syntax_from_string "<T>"
    text_is (Splice.splice (type_parameters_from_syntax syntax)) "<T>"
}
def constructed_field_splice: () -> I32 = () => {
    let field = product_type_field_from_syntax (syntax_from_string "x: I32")
    text_is (Splice.splice field) "x: I32"
}
def constructed_fields_one: () -> I32 = () => {
    let x = product_type_field_from_syntax (syntax_from_string "x: I32")
    let tail: Sequence<ProductTypeField> = Sequence ()
    let fields: Sequence<ProductTypeField> = Sequence (first: x, rest: tail)
    text_is (Splice.splice fields) "x: I32"
}
def splice_product_sum: () -> I32 = () => {
    let x = product_type_field_from_syntax (syntax_from_string "x: I32")
    let tail: Sequence<ProductTypeField> = Sequence ()
    let fields: Sequence<ProductTypeField> = Sequence (first: x, rest: tail)
    let value: Type = ProductType fields
    let product: ProductType = match value { node: ProductType => node, _ => ProductType (Sequence ()) }
    text_is (Splice.splice product) "(x: I32)"
}
def constructed_product_fields: () -> I32 = () => {
    let x = product_type_field_from_syntax (syntax_from_string "x: I32")
    let y = product_type_field_from_syntax (syntax_from_string "y: I32")
    let tail: Sequence<ProductTypeField> = Sequence ()
    let middle: Sequence<ProductTypeField> = Sequence (first: y, rest: tail)
    let fields: Sequence<ProductTypeField> = Sequence (first: x, rest: middle)
    let value: Type = ProductType fields
    text_is (Splice.splice value) "(x: I32, y: I32)"
}
def product_round_trip: () -> I32 = () => {
    let syntax = syntax_from_string "(x: I32, y: I32)"
    text_is (Splice.splice (type_from_syntax syntax)) "(x: I32, y: I32)"
}
def delimiter_round_trip: () -> I32 = () => {
    let contents = syntax_from_string "x"
    let value: Parenthesized<Syntax> = Parenthesized contents
    text_is (Splice.splice value) "(x)"
}
def syntax_node_sum: () -> I32 = () => {
    let value: SyntaxNode = Ident "x"
    text_is (Splice.splice value) "x"
}
def type_body_round_trip: () -> I32 = () => {
    let syntax = syntax_from_string "= I32"
    text_is (Splice.splice (type_body_from_syntax syntax)) "= I32"
}
def modified_item_round_trip: () -> I32 = () => {
    let syntax = syntax_from_string "@mark type Foo = I32"
    text_is (Splice.splice (item_from_syntax syntax)) "@mark type Foo = I32"
}
def constructed_modifier: () -> I32 = () => {
    let namespace: Sequence<Ident<String>> = Sequence ()
    let name: Ident<String> = Ident "mark"
    let value: Modifier = ModifierCall (namespace: namespace, name: name, argument: None)
    text_is (Splice.splice value) "@mark"
}
def constructed_item: () -> I32 = () => {
    let name: Ident<String> = Ident "Foo"
    let declared_type = type_from_syntax (syntax_from_string "Foo")
    let type_parameters: Sequence<Ident<String>> = Sequence ()
    let resources: Sequence<ResourceDependency> = Sequence ()
    let value: Item = TypeDeclarationItem (name: name, declared_type: declared_type, type_parameters: type_parameters, body: None, resource_dependencies: resources)
    text_is (Splice.splice value) "type Foo"
}
def constructed_type_parameters: () -> I32 = () => {
    let name: Ident<String> = Ident "T"
    let declaration = syntax_from_string "T"
    let argument = type_from_syntax (syntax_from_string "T")
    let parameter: TypeParameter = TypeParameter (name: name, default: None, declaration: declaration, argument: argument)
    let tail: Sequence<TypeParameter> = Sequence ()
    let parameters: Sequence<TypeParameter> = Sequence (first: parameter, rest: tail)
    let header = syntax_from_string "<T>"
    let arguments = Clone.clone header
    let value: TypeParameters = TypeParameters (parameters: parameters, declaration: header, arguments: arguments, bounds: syntax_from_string "")
    text_is (Splice.splice value) "<T>"
}
def from_iterator_one: () -> I32 = () => {
    let a: Ident = Ident "a"
    let tail: Sequence<Ident> = Sequence ()
    let seed: Sequence<Ident> = Sequence (first: a, rest: tail)
    let copy = Clone.clone seed
    let sequence = FromIterator.insert_all.<Sequence<Ident>, Ident, Sequence<Ident>> seed copy
    text_is (Splice.splice sequence) "a a"
}
def constructed_sequence: () -> I32 = () => {
    let a: Ident<String> = Ident "a"
    let b: Ident<String> = Ident "b"
    let tail: Sequence<Ident<String>> = Sequence ()
    let middle: Sequence<Ident<String>> = Sequence (first: b, rest: tail)
    let sequence: Sequence<Ident<String>> = Sequence (first: a, rest: middle)
    text_is (Splice.splice sequence) "a b"
}
def same_expr: () -> I32 = () => {
    let syntax = syntax_from_string "f x"
    match (same_syntax (Splice.splice (expr_from_syntax syntax)) syntax) { True => 1, False => 0 }
}
def same_type: () -> I32 = () => {
    let syntax = syntax_from_string "I32"
    match (same_syntax (Splice.splice (type_from_syntax syntax)) syntax) { True => 1, False => 0 }
}
def same_pattern: () -> I32 = () => {
    let syntax = syntax_from_string "x"
    match (same_syntax (Splice.splice (pattern_from_syntax syntax)) syntax) { True => 1, False => 0 }
}
def same_item: () -> I32 = () => {
    let syntax = syntax_from_string "type Foo = I32"
    match (same_syntax (Splice.splice (item_from_syntax syntax)) syntax) { True => 1, False => 0 }
}
def same_modified_item: () -> I32 = () => {
    let syntax = syntax_from_string "@mark type Foo = I32"
    match (same_syntax (Splice.splice (item_from_syntax syntax)) syntax) { True => 1, False => 0 }
}
def same_modifier: () -> I32 = () => {
    let syntax = syntax_from_string "@mark"
    match (same_syntax (Splice.splice (modifier_from_syntax syntax)) syntax) { True => 1, False => 0 }
}
def same_type_body: () -> I32 = () => {
    let syntax = syntax_from_string "= I32"
    match (same_syntax (Splice.splice (type_body_from_syntax syntax)) syntax) { True => 1, False => 0 }
}
def same_type_parameters: () -> I32 = () => {
    let syntax = syntax_from_string "<T>"
    match (same_syntax (Splice.splice (type_parameters_from_syntax syntax)) syntax) { True => 1, False => 0 }
}
def same_type_parameter: () -> I32 = () => {
    let syntax = syntax_from_string "T"
    match (same_syntax (Splice.splice (type_parameter_from_syntax syntax)) syntax) { True => 1, False => 0 }
}
def same_product: () -> I32 = () => {
    let syntax = syntax_from_string "(x: I32, y: I32)"
    match (same_syntax (Splice.splice (type_from_syntax syntax)) syntax) { True => 1, False => 0 }
}
def same_delimiter: () -> I32 = () => {
    let origin = syntax_from_string "(x)"
    let contents = syntax_from_string "x"
    let value = parenthesized_with_origin ...(Parenthesized contents; origin)
    match (same_syntax (Splice.splice value) origin) { True => 1, False => 0 }
}
def same_syntax_node: () -> I32 = () => {
    let syntax = syntax_from_string "f x"
    let value: SyntaxNode = expr_from_syntax syntax
    match (same_syntax (Splice.splice value) syntax) { True => 1, False => 0 }
}
def same_sequence: () -> I32 = () => {
    // Constructed identifiers carry the call's hygiene, so the elements come
    // from source to match the origin's tokens.
    let a: Ident<String> = ident_from_syntax (syntax_from_string "a")
    let b: Ident<String> = ident_from_syntax (syntax_from_string "b")
    let tail: Sequence<Ident<String>> = Sequence ()
    let middle: Sequence<Ident<String>> = Sequence (first: b, rest: tail)
    let sequence: Sequence<Ident<String>> = Sequence (first: a, rest: middle)
    let origin = syntax_from_string "a b"
    let value = sequence_with_origin ...(sequence; origin)
    match (same_syntax (Splice.splice value) origin) { True => 1, False => 0 }
}
def separated_elements_only: () -> I32 = () => {
    let a: Ident<String> = Ident "a"
    let b: Ident<String> = Ident "b"
    let tail: Sequence<Ident<String>> = Sequence ()
    let middle: Sequence<Ident<String>> = Sequence (first: b, rest: tail)
    let elements: Sequence<Ident<String>> = Sequence (first: a, rest: middle)
    let joined = separated_elements_syntax ...(elements; Comma; False)
    text_is joined "a,b"
}
def separated_text: () -> I32 = () => {
    let a: Ident<String> = Ident "a"
    let b: Ident<String> = Ident "b"
    let tail: Sequence<Ident<String>> = Sequence ()
    let middle: Sequence<Ident<String>> = Sequence (first: b, rest: tail)
    let elements: Sequence<Ident<String>> = Sequence (first: a, rest: middle)
    let value: Separated<Ident<String>, Comma> = Separated (separator: Comma, elements: elements, trailing: False)
    text_is (Splice.splice value) "a,b"
}
def same_separated: () -> I32 = () => {
    let a: Ident<String> = ident_from_syntax (syntax_from_string "a")
    let b: Ident<String> = ident_from_syntax (syntax_from_string "b")
    let tail: Sequence<Ident<String>> = Sequence ()
    let middle: Sequence<Ident<String>> = Sequence (first: b, rest: tail)
    let elements: Sequence<Ident<String>> = Sequence (first: a, rest: middle)
    let value: Separated<Ident<String>, Comma> = Separated (separator: Comma, elements: elements, trailing: False)
    let origin = syntax_from_string "a,b"
    let value = separated_with_origin ...(value; origin)
    match (same_syntax (Splice.splice value) origin) { True => 1, False => 0 }
}
def constructed_separated: () -> I32 = () => {
    let a: Ident<String> = Ident "a"
    let b: Ident<String> = Ident "b"
    let tail: Sequence<Ident<String>> = Sequence ()
    let middle: Sequence<Ident<String>> = Sequence (first: b, rest: tail)
    let elements: Sequence<Ident<String>> = Sequence (first: a, rest: middle)
    let value: Separated<Ident<String>, Comma> = Separated (separator: Comma, elements: elements, trailing: False)
    text_is (Splice.splice value) "a,b"
}
def punctuation: () -> I32 = () => {
    let comma = Splice.splice Comma
    let equals = Splice.splice Equals
    let arrow = Splice.splice FatArrow
    let public: Visibility = Public
    let visibility = Splice.splice public
    text_is comma ","
}
"#,
            &[
                ("expr_round_trip", 1),
                ("constructed_call", 1),
                ("changed_call", 1),
                ("type_round_trip", 1),
                ("constructed_product", 1),
                ("pattern_round_trip", 1),
                ("constructed_pattern", 1),
                ("item_round_trip", 1),
                ("modifier_round_trip", 1),
                ("type_parameters_round_trip", 1),
                ("constructed_field_splice", 1),
                ("constructed_fields_one", 1),
                ("splice_product_sum", 1),
                ("constructed_product_fields", 1),
                ("product_round_trip", 1),
                ("delimiter_round_trip", 1),
                ("syntax_node_sum", 1),
                ("type_body_round_trip", 1),
                ("modified_item_round_trip", 1),
                ("constructed_modifier", 1),
                ("constructed_item", 1),
                ("constructed_type_parameters", 1),
                ("from_iterator_one", 1),
                ("constructed_sequence", 1),
                ("same_expr", 1),
                ("same_type", 1),
                ("same_pattern", 1),
                ("same_item", 1),
                ("same_modified_item", 1),
                ("same_modifier", 1),
                ("same_type_body", 1),
                ("same_type_parameters", 1),
                ("same_type_parameter", 1),
                ("same_product", 1),
                ("same_delimiter", 1),
                ("same_syntax_node", 1),
                ("same_sequence", 1),
                ("separated_elements_only", 1),
                ("separated_text", 1),
                ("same_separated", 1),
                ("constructed_separated", 1),
                ("punctuation", 1),
            ],
        );
    }

    /// Parsed items and modifiers carry more than their Staple values model.
    /// An unchanged one comes back as its own handle, and a changed one keeps
    /// what it doesn't model.
    #[test]
    fn rebuilt_items_keep_what_their_values_do_not_model() {
        // The shared parser recurses on a long application, so a debug-build
        // test thread overflows somewhere below 300 arguments before any view
        // code runs.
        let chain = format!("f{}", " a".repeat(150));
        run_probes(
            &format!(
                r#"
def text_is: (Syntax; String) -> I32 = (syntax; expected) => match (string_from_syntax syntax == expected) {{
    True => 1,
    False => 0,
}}
def same_item_text: String -> I32 = text => {{
    let syntax = syntax_from_string text
    match (same_syntax (Splice.splice (item_from_syntax syntax)) syntax) {{ True => 1, False => 0 }}
}}
def declaration_of: String -> TypeDeclarationItem = text => match (item_from_syntax (syntax_from_string text)) {{
    node: TypeDeclarationItem => node,
    _ => panic "not a type declaration",
}}
def generic_declaration: () -> I32 = () => same_item_text "type Pair<A, B> = (A, B)"
def public_declaration: () -> I32 = () => same_item_text "pub type Foo = I32"
def resource_declaration: () -> I32 = () => same_item_text "type A with {{B, C}}"
def bounded_declaration: () -> I32 = () => same_item_text "type Box<T where Copy T> = T"
def namespaced_modifier: () -> I32 = () => {{
    let syntax = syntax_from_string "@std.annotation.sized_opaque"
    match (same_syntax (Splice.splice (modifier_from_syntax syntax)) syntax) {{ True => 1, False => 0 }}
}}
def renamed_declaration: () -> I32 = () => {{
    let mut declaration = declaration_of "pub type Box<T where Copy T> = T"
    declaration.name = Ident "Bin"
    text_is (Splice.splice declaration) "pub type Bin<T where Copy T> = T"
}}
def renamed_parameters: () -> I32 = () => {{
    let mut declaration = declaration_of "type Pair<A, B> = (A, B)"
    let tail: Sequence<Ident<String>> = Sequence ()
    let second: Sequence<Ident<String>> = Sequence (first: Ident "D", rest: tail)
    declaration.type_parameters = Sequence (first: Ident "C", rest: second)
    text_is (Splice.splice declaration) "type Pair<C, D> = (A, B)"
}}
def dropped_resources: () -> I32 = () => {{
    let mut declaration = declaration_of "pub type A with {{B, C}}"
    declaration.resource_dependencies = Sequence ()
    text_is (Splice.splice declaration) "pub type A"
}}
def constructed_generic_declaration: () -> I32 = () => {{
    let tail: Sequence<Ident<String>> = Sequence ()
    let second: Sequence<Ident<String>> = Sequence (first: Ident "B", rest: tail)
    let parameters: Sequence<Ident<String>> = Sequence (first: Ident "A", rest: second)
    let resources: Sequence<ResourceDependency> = Sequence ()
    let value = TypeDeclarationItem (name: Ident "Pair", declared_type: type_from_syntax (syntax_from_string "Pair<A, B>"), type_parameters: parameters, body: None, resource_dependencies: resources)
    text_is (Splice.splice value) "type Pair<A, B>"
}}
def long_call_chain: () -> I32 = () => {{
    let syntax = syntax_from_string "{chain}"
    match (same_syntax (Splice.splice (expr_from_syntax syntax)) syntax) {{ True => 1, False => 0 }}
}}
"#
            ),
            &[
                ("generic_declaration", 1),
                ("public_declaration", 1),
                ("resource_declaration", 1),
                ("bounded_declaration", 1),
                ("namespaced_modifier", 1),
                ("renamed_declaration", 1),
                ("renamed_parameters", 1),
                ("dropped_resources", 1),
                ("constructed_generic_declaration", 1),
                ("long_call_chain", 1),
            ],
        );
    }

    #[test]
    fn refinement_patterns_compare_the_spelling() {
        run_probes(
            r#"
def spelling: (Expr) -> I32 = (value) => match value {
    word: Ident<"else"> => 1,
    _: Ident<"then"> => 2,
    both: Ident<"one" | "two"> => 5,
    other: Ident<String> => 3,
    _ => 4,
}
def matches_refined: () -> I32 = () => spelling (Ident "else")
def matches_wildcard: () -> I32 = () => spelling (Ident "then")
def falls_through: () -> I32 = () => spelling (Ident "other")
def first_of_set: () -> I32 = () => spelling (Ident "one")
def second_of_set: () -> I32 = () => spelling (Ident "two")
def needs_equal_length: () -> I32 = () => spelling (Ident "els")
def nested: (CallExpr) -> I32 = (call) => match call {
    CallExpr (word: Ident<"size">, _) => 1,
    _ => 2,
}
def nested_match: () -> I32 = () => nested (CallExpr (callee: Ident "size", argument: Ident "x"))
def nested_miss: () -> I32 = () => nested (CallExpr (callee: Ident "grow", argument: Ident "x"))
def other_alternative: () -> I32 = () => spelling (CallExpr (callee: Ident "else", argument: Ident "x"))
"#,
            &[
                ("matches_refined", 1),
                ("matches_wildcard", 2),
                ("falls_through", 3),
                ("first_of_set", 5),
                ("second_of_set", 5),
                ("needs_equal_length", 3),
                ("other_alternative", 4),
                ("nested_match", 1),
                ("nested_miss", 2),
            ],
        );
    }

    #[test]
    fn plain_functions_run_after_initialization() {
        run_probes(
            r#"
def add2: (I32, I32) -> I32 = (a, b) => a + b
def count: (I32, I32) -> I32 = (n, total) => match (n == 0) {
    True => total,
    False => count (n - 1, total + 1),
}
let answer: I32 = add2 (40, 2)
def calls_plain: () -> I32 = () => add2 (1, 2)
def recurses: () -> I32 = () => count (3, 0)
def reads_global: () -> I32 = () => answer
"#,
            &[("calls_plain", 3), ("recurses", 3), ("reads_global", 42)],
        );
    }

    #[test]
    fn nodes_are_built_matched_and_survive_collection() {
        run_probes(
            r#"
def grow: (I32, move Sequence<Ident<String>>) -> Sequence<Ident<String>> = (count, move list) => match (count == 0) {
    True => list,
    False => grow (count - 1, Sequence (first: Ident "a", rest: list)),
}
def size: (move Sequence<Ident<String>>, I32) -> I32 = (move list, total) => match list {
    Sequence () => total,
    Sequence (_, rest) => size (rest, total + 1),
}
def sequence_alternatives: () -> I32 = () => {
    let empty: Sequence<Ident<String>> = Sequence ()
    let from_empty = match empty { Sequence () => 0, Sequence (_, _) => 10 }
    let tail: Sequence<Ident<String>> = Sequence ()
    let one: Sequence<Ident<String>> = Sequence (first: Ident "a", rest: tail)
    let from_one = match one {
        Sequence () => 20,
        Sequence (first, rest) => match rest {
            Sequence () => match first { Ident name => 1 },
            _ => 40,
        },
    }
    from_empty + from_one
}
def call_fields: () -> I32 = () => {
    let call: CallExpr = CallExpr (callee: Ident "f", argument: Ident "a")
    let callee = match call { CallExpr (callee, _) => callee }
    let changed: CallExpr = CallExpr (callee: callee, argument: Ident "b")
    match changed { CallExpr (_, argument) => match argument { Ident _ => 1, _ => 60 } }
}
def long_list: () -> I32 = () => {
    let empty: Sequence<Ident<String>> = Sequence ()
    size (grow (2000, empty), 0)
}
"#,
            &[
                ("sequence_alternatives", 1),
                ("call_fields", 1),
                ("long_list", 2000),
            ],
        );
    }

    #[test]
    fn field_assignment_writes_into_the_box() {
        run_probes(
            r#"
def is_named: (Expr) -> I32 = (value) => match value {
    word: Ident<"new"> => 1,
    word: Ident<"old"> => 2,
    _ => 3,
}
def assign_field: () -> I32 = () => {
    let mut call: CallExpr = CallExpr (callee: Ident "old", argument: Ident "a")
    call.callee = Ident "new"
    is_named (call.callee)
}
def later_read_sees_the_write: () -> I32 = () => {
    let mut call: CallExpr = CallExpr (callee: Ident "old", argument: Ident "a")
    let before = is_named (call.callee)
    call.callee = Ident "new"
    before * 10 + is_named (call.callee)
}
def other_field_kept: () -> I32 = () => {
    let mut call: CallExpr = CallExpr (callee: Ident "new", argument: Ident "old")
    call.callee = Ident "old"
    is_named (call.argument) * 10 + is_named (call.callee)
}
def representation_read: () -> I32 = () => {
    let name: Ident<String> = Ident "old"
    is_named (Ident (name.*))
}
def nested_field: () -> I32 = () => {
    let inner: NominalPattern = NominalPattern (name: Ident "old", argument: BindingPattern (Ident "a"))
    let mut body: WrapperBody<I32, NominalPattern> = WrapperBody (3, inner)
    body.1.name = Ident "new"
    is_named (body.1.name) * 10 + body.0
}
def node_read_from_mutable_binding: () -> I32 = () => {
    let mut pattern: NominalPattern = NominalPattern (name: Ident "old", argument: BindingPattern (Ident "a"))
    is_named (pattern.name)
}
def pair_or_text: ((I32, I32) | String) -> I32 = (value) => match value {
    pair: (I32, I32) => pair.0 + pair.1,
    _ => 0,
}
def product_read_from_mutable_binding: () -> I32 = () => {
    let mut outer = (inner: (3, 4), other: 5)
    outer.other = 6
    pair_or_text (outer.inner)
}
def write_through: mut CallExpr -> () = mut call => {
    call.callee = Ident "new"
}
def through_mut_parameter: () -> I32 = () => {
    let mut call: CallExpr = CallExpr (callee: Ident "old", argument: Ident "a")
    write_through call
    is_named (call.callee)
}
"#,
            &[
                ("assign_field", 1),
                ("later_read_sees_the_write", 21),
                ("other_field_kept", 22),
                ("representation_read", 2),
                ("nested_field", 13),
                ("node_read_from_mutable_binding", 2),
                ("product_read_from_mutable_binding", 7),
                ("through_mut_parameter", 1),
            ],
        );
    }

    #[test]
    fn generic_constructors_build_tagged_nodes() {
        run_probes(
            r#"
def wrap_one: <T> move T -> Sequence<T> = <T> move item => {
    let empty: Sequence<T> = Sequence ()
    Sequence (first: item, rest: empty)
}
def length: <T> (move Sequence<T>, I32) -> I32 = <T> (move list, total) => match list {
    Sequence () => total,
    Sequence (_, rest) => length (rest, total + 1),
}
def one_element: () -> I32 = () => length (wrap_one (Ident "a"), 0)
"#,
            &[("one_element", 1)],
        );
    }

    /// Reads the hidden origin and sets it, which macro code cannot do itself.
    /// Tests add them to a copy of `std.syntax`.
    const ORIGIN_ACCESS: &str = r#"
pub def call_origin: CallExpr -> Syntax = value => __origin value
pub def with_call_origin: (CallExpr, Syntax) -> CallExpr = (value, origin) => __with_origin (value, origin)
pub def sequence_origin: Sequence<CallExpr> -> Syntax = value => __origin value
pub def with_sequence_origin: (Sequence<CallExpr>, Syntax) -> Sequence<CallExpr> = (value, origin) => __with_origin (value, origin)
pub def body_origin: WrapperBody<I32, CallExpr> -> Syntax = value => __origin value
pub def with_body_origin: (WrapperBody<I32, CallExpr>, Syntax) -> WrapperBody<I32, CallExpr> = (value, origin) => __with_origin (value, origin)
"#;

    /// A copy of the standard library with [`ORIGIN_ACCESS`] in `std.syntax`.
    fn library_with_origin_access() -> std::path::PathBuf {
        fn copy(from: &std::path::Path, to: &std::path::Path) {
            std::fs::create_dir_all(to).unwrap();
            for entry in std::fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                let target = to.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() {
                    copy(&entry.path(), &target);
                } else {
                    std::fs::copy(entry.path(), target).unwrap();
                }
            }
        }
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let target = std::env::temp_dir().join(format!(
            "staple-harness-library-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        ));
        let _ = std::fs::remove_dir_all(&target);
        copy(&standard_library_root(), &target);
        let syntax = target.join("std/syntax.sta");
        let mut text = std::fs::read_to_string(&syntax).unwrap();
        text.push_str(ORIGIN_ACCESS);
        std::fs::write(&syntax, text).unwrap();
        target
    }

    const NODE_PROBES: &str = r#"
def is_named: (Expr) -> I32 = (value) => match value {
    word: Ident<"new"> => 1,
    word: Ident<"old"> => 2,
    _ => 3,
}
def make_call: () -> CallExpr = () => CallExpr (callee: Ident "old", argument: Ident "old")
def clone_call: CallExpr -> CallExpr = value => Clone.clone value
def callee_is: CallExpr -> I32 = value => is_named (value.callee)
def set_callee: mut CallExpr -> () = mut value => {
    value.callee = Ident "new"
}
def make_body: () -> WrapperBody<I32, CallExpr> = () => WrapperBody (3, make_call ())
def clone_body: WrapperBody<I32, CallExpr> -> WrapperBody<I32, CallExpr> = value => Clone.clone value
def body_call: WrapperBody<I32, CallExpr> -> CallExpr = value => Clone.clone (value.1)
def body_callee_is: WrapperBody<I32, CallExpr> -> I32 = value => is_named (value.1.callee)
def set_body_callee: mut WrapperBody<I32, CallExpr> -> () = mut value => {
    value.1.callee = Ident "new"
}
def make_sequence: () -> Sequence<CallExpr> = () => {
    let empty: Sequence<CallExpr> = Sequence ()
    Sequence (first: make_call (), rest: Sequence (first: make_call (), rest: empty))
}
def clone_sequence: Sequence<CallExpr> -> Sequence<CallExpr> = value => Clone.clone value
def sequence_rest: Sequence<CallExpr> -> Sequence<CallExpr> = value => match value {
    Sequence (_, rest) => Clone.clone rest,
    _ => Clone.clone value,
}
def sequence_callees: (Sequence<CallExpr>, I32) -> I32 = (value, total) => match value {
    Sequence (first, rest) => sequence_callees (rest, total * 10 + is_named (first.callee)),
    _ => total,
}
def sequence_callees_of: Sequence<CallExpr> -> I32 = value => sequence_callees (value, 0)
def set_first_callee: move Sequence<CallExpr> -> Sequence<CallExpr> = move value => match value {
    Sequence (first, rest) => {
        let mut changed = first
        changed.callee = Ident "new"
        Sequence (first: changed, rest: rest)
    },
    Sequence () => Sequence (),
}
def make_long: I32 -> Sequence<Ident<String>> = count => {
    let mut list: Sequence<Ident<String>> = Sequence ()
    let mut remaining = count
    loop {
        if (remaining == 0) { break }
        list = Sequence (first: Ident "a", rest: list)
        remaining = remaining - 1
    }
    list
}
def long_size: (Sequence<Ident<String>>) -> I32 = (value) => {
    let mut cursor = Clone.clone value
    let mut total = 0
    loop {
        match cursor {
            Sequence () => { break },
            Sequence (_, rest) => {
                total = total + 1
                cursor = rest
            },
        }
    }
    total
}
def long_clone: I32 -> I32 = count => {
    let list = make_long count
    long_size (Clone.clone list)
}
def clone_through_collections: () -> I32 = () => {
    let original = make_call ()
    let mut copy = Clone.clone original
    copy.callee = Ident "new"
    let mut round = 0
    let mut allocated = 0
    loop {
        if (round == 60) { break }
        allocated = allocated + long_clone 2000
        round = round + 1
    }
    is_named (original.callee) * 10 + is_named (copy.callee)
}
def nested_sequence_clone: () -> I32 = () => {
    let mut original = make_sequence ()
    let copy = Clone.clone original
    original = set_first_callee original
    sequence_callees (original, 0) * 100 + sequence_callees (copy, 0)
}
"#;

    type Node = *const u8;
    type Handle = u64;

    /// Runs `body` against the node probes, with a way to look probes up.
    fn with_node_probes(body: impl FnOnce(&Probes<'_, '_>)) {
        with_node_probes_threshold(None, body)
    }

    /// The node probes' program. Every test of them shares it.
    fn node_probes() -> &'static LoweredModule {
        static LOWERED: std::sync::OnceLock<LoweredModule> = std::sync::OnceLock::new();
        LOWERED.get_or_init(|| {
            let library = library_with_origin_access();
            let source = format!(
                "use std.syntax.*\nuse std.clone.Clone\n{NODE_PROBES}\nmacro touch = () => {{\n    let _ = \
                 (make_call (), clone_call (make_call ()), callee_is (make_call ()), \
                 set_callee, make_body (), clone_body (make_body ()), body_call (make_body ()), \
                 body_callee_is (make_body ()), set_body_callee, make_sequence (), \
                 clone_sequence (make_sequence ()), sequence_rest (make_sequence ()), \
                 sequence_callees_of (make_sequence ()), long_clone 1, nested_sequence_clone (), clone_through_collections (), \
                 call_origin (make_call ()), sequence_origin (make_sequence ()), \
                 body_origin (make_body ()), with_call_origin, with_sequence_origin, with_body_origin)\n    \
                 syntax_from_string \"()\"\n}}\n"
            );
            let run = check_run_with_library(&source, &library);
            let lowered = lower_run(&run).expect("the node probes should lower");
            let _ = std::fs::remove_dir_all(library);
            lowered
        })
    }

    fn with_node_probes_threshold(threshold: Option<u64>, body: impl FnOnce(&Probes<'_, '_>)) {
        let lowered = node_probes();
        with_jit_threshold(lowered, threshold, |engine| {
            body(&Probes { lowered, engine })
        });
    }

    struct Probes<'a, 'context> {
        lowered: &'a LoweredModule,
        engine: &'a inkwell::execution_engine::ExecutionEngine<'context>,
    }

    impl Probes<'_, '_> {
        fn address(&self, name: &str) -> usize {
            let symbol = instance_symbol(self.lowered, name)
                .unwrap_or_else(|| panic!("`{name}` is instantiated"));
            self.engine.get_function_address(&symbol).unwrap()
        }

        fn make(&self, name: &str) -> Node {
            let code: extern "C" fn(*const usize) -> Node =
                unsafe { std::mem::transmute(self.address(name)) };
            code(std::ptr::null())
        }

        /// Calls a one-argument probe. A node is pointer-sized, so a borrowed
        /// one is passed as its box pointer.
        fn call<R>(&self, name: &str, argument: &Node) -> R {
            let code: extern "C" fn(*const usize, Node) -> R =
                unsafe { std::mem::transmute_copy(&self.address(name)) };
            code(std::ptr::null(), *argument)
        }

        fn origin(&self, name: &str, node: &Node) -> Handle {
            self.call(name, node)
        }

        /// A copy of `node` carrying `origin`.
        fn with_origin(&self, name: &str, node: &Node, origin: Handle) -> Node {
            let code: extern "C" fn(*const usize, Node, Handle) -> Node =
                unsafe { std::mem::transmute_copy(&self.address(name)) };
            code(std::ptr::null(), *node, origin)
        }
    }

    #[test]
    fn clones_have_their_own_boxes_and_the_same_origins() {
        with_node_probes(|probes| {
            // A node inside a node: the nested box must be new too.
            let original = probes.make("make_body");
            let original = probes.with_origin("with_body_origin", &original, 7);
            let copy: Node = probes.call("clone_body", &original);
            assert_ne!(original, copy, "the clone has a box of its own");
            assert_eq!(probes.origin("body_origin", &copy), 7);
            assert_eq!(probes.call::<i32>("body_callee_is", &copy), 2);

            let call = probes.make("make_call");
            let call = probes.with_origin("with_call_origin", &call, 9);
            let call_copy: Node = probes.call("clone_call", &call);
            assert_ne!(call, call_copy);
            assert_eq!(probes.origin("call_origin", &call_copy), 9);

            // Each cell of a sequence keeps its own origin.
            let sequence = probes.make("make_sequence");
            let tail: Node = probes.call("sequence_rest", &sequence);
            assert_ne!(sequence, tail);
            let sequence = probes.with_origin("with_sequence_origin", &sequence, 11);
            let copy: Node = probes.call("clone_sequence", &sequence);
            assert_ne!(sequence, copy);
            assert_eq!(probes.origin("sequence_origin", &copy), 11);
            let copy_tail: Node = probes.call("sequence_rest", &copy);
            assert_ne!(copy, copy_tail);
            assert_eq!(probes.call::<i32>("sequence_callees_of", &copy), 22);
        });
    }

    #[test]
    fn assignment_keeps_the_box_and_the_origin() {
        with_node_probes(|probes| {
            let node = probes.make("make_call");
            let mut node = probes.with_origin("with_call_origin", &node, 5);
            let before = node;
            let set: extern "C" fn(*const usize, *mut Node) =
                unsafe { std::mem::transmute(probes.address("set_callee")) };
            set(std::ptr::null(), &mut node);
            assert_eq!(node, before, "assignment writes into the same box");
            assert_eq!(probes.origin("call_origin", &node), 5);
            assert_eq!(probes.call::<i32>("callee_is", &node), 1);
        });
    }

    #[test]
    fn assignment_leaves_the_other_copy_alone() {
        with_node_probes(|probes| {
            let set_call: extern "C" fn(*const usize, *mut Node) =
                unsafe { std::mem::transmute(probes.address("set_callee")) };
            let set_body: extern "C" fn(*const usize, *mut Node) =
                unsafe { std::mem::transmute(probes.address("set_body_callee")) };

            // Assigning to the clone.
            let original = probes.make("make_call");
            let mut copy: Node = probes.call("clone_call", &original);
            set_call(std::ptr::null(), &mut copy);
            assert_eq!(probes.call::<i32>("callee_is", &original), 2);
            assert_eq!(probes.call::<i32>("callee_is", &copy), 1);

            // Assigning to the original, including a field of a nested node.
            let mut original = probes.make("make_body");
            let copy: Node = probes.call("clone_body", &original);
            set_body(std::ptr::null(), &mut original);
            assert_eq!(probes.call::<i32>("body_callee_is", &original), 1);
            assert_eq!(probes.call::<i32>("body_callee_is", &copy), 2);
        });
    }

    #[test]
    fn a_sequence_clone_is_separate() {
        with_node_probes(|probes| {
            let nested: extern "C" fn(*const usize) -> i32 =
                unsafe { std::mem::transmute(probes.address("nested_sequence_clone")) };
            assert_eq!(nested(std::ptr::null()), 12 * 100 + 22);
        });
    }

    /// The clone keeps both lists live across collections, so this also covers
    /// marking a long list.
    #[test]
    fn a_long_sequence_clones_without_deep_stack() {
        with_node_probes(|probes| {
            let long: extern "C" fn(*const usize, i32) -> i32 =
                unsafe { std::mem::transmute(probes.address("long_clone")) };
            assert_eq!(long(std::ptr::null(), 500_000), 500_000);
        });
    }

    #[test]
    fn nodes_and_clones_survive_collections() {
        with_node_probes_threshold(Some(4096), |probes| {
            let churn: extern "C" fn(*const usize) -> i32 =
                unsafe { std::mem::transmute(probes.address("clone_through_collections")) };
            assert_eq!(churn(std::ptr::null()), 21);
        });
    }

    #[test]
    fn handle_copies_reject_structured_nodes() {
        let library = library_with_origin_access();
        let syntax = library.join("std/syntax.sta");
        let mut text = std::fs::read_to_string(&syntax).unwrap();
        text.push_str(
            "pub def clone_call_box: CallExpr -> CallExpr = value => __clone_syntax value\n",
        );
        std::fs::write(&syntax, text).unwrap();
        let run = check_run_with_library(
            "use std.syntax.*\nmacro touch = () => {\n    let _ = clone_call_box\n    syntax_from_string \"()\"\n}\n",
            &library,
        );
        let diagnostics = lower_run(&run).expect_err("aliasing a box should not lower");
        let _ = std::fs::remove_dir_all(library);
        assert!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic.message.contains("only copies handle types")),
            "{diagnostics:?}"
        );
    }

    #[test]
    fn quotations_fill_every_result_category() {
        run_probes(
            r#"
def text_is: (Syntax; String) -> I32 = (syntax; expected) => match (string_from_syntax syntax == expected) {
    True => 1,
    False => 0,
}
def expr_of = text: String => Expr :: expr_from_syntax (syntax_from_string text)
def raw_result: () -> I32 = () => {
    let value = expr_of "a + 1"
    text_is (quote { f ($value) }) " f (a + 1)"
}
def expr_result: () -> I32 = () => {
    let value = expr_of "a"
    let result: Expr = parse_quote { f $value }
    text_is (Splice.splice result) " f a"
}
def type_result: () -> I32 = () => {
    let element = type_from_syntax (syntax_from_string "I32")
    let result: Type = parse_quote { Option<$element> }
    text_is (Splice.splice result) " Option<I32>"
}
def pattern_result: () -> I32 = () => {
    let binding = pattern_from_syntax (syntax_from_string "x")
    let result: Pattern = parse_quote { Some $binding }
    text_is (Splice.splice result) " Some x"
}
def item_result: () -> I32 = () => {
    let value = expr_of "a"
    let result: Item = parse_quote { let answer = $value }
    text_is (Splice.splice result) " let answer = a"
}
def items_result: () -> I32 = () => {
    let element = type_from_syntax (syntax_from_string "I32")
    let result: Sequence<Item> = parse_quote {
        type A = I32
        type B = $element
    }
    text_is (Splice.splice result) "type A = I32\n        type B = I32"
}
def unchanged_declaration: () -> I32 = () => {
    let result: Item = parse_quote { type A = I32 }
    text_is (Splice.splice result) " type A = I32"
}
def modifier_result: () -> I32 = () => {
    let value = expr_of "a"
    let result: Modifier = parse_quote { @mark($value) }
    text_is (Splice.splice result) " @mark(a)"
}
"#,
            &[
                ("unchanged_declaration", 1),
                ("raw_result", 1),
                ("expr_result", 1),
                ("type_result", 1),
                ("pattern_result", 1),
                ("item_result", 1),
                ("items_result", 1),
                ("modifier_result", 1),
            ],
        );
    }

    #[test]
    fn quotations_fill_every_splice_shape() {
        run_probes(
            r#"
def text_is: (Syntax; String) -> I32 = (syntax; expected) => match (string_from_syntax syntax == expected) {
    True => 1,
    False => 0,
}
def expr_of = text: String => Expr :: expr_from_syntax (syntax_from_string text)
def spaced_splice: () -> I32 = () => {
    let value = expr_of "a"
    text_is (quote { f $ value }) " f a"
}
def repeated_expr: () -> I32 = () => {
    let value = expr_of "g 1"
    let result: Expr = parse_quote { $value + $value }
    text_is (Splice.splice result) " g 1 + g 1"
}
def repeated_ident: () -> I32 = () => {
    let name: Ident<String> = Ident "x"
    let result: Item = parse_quote { let $name = $name }
    text_is (Splice.splice result) " let x = x"
}
def item_sequence: () -> I32 = () => match (Parse.parse_all.<Sequence<Item>> (syntax_from_string "type A = I32\ntype B = I32")) {
    Ok items => {
        let result: Item = parse_quote { mod generated { $items } }
        text_is (Splice.splice result) " mod generated { type A = I32\ntype B = I32 }"
    },
    ParseError _ => 0,
}
def comma_list: () -> I32 = () => match (Parse.parse_all.<Parenthesized<Separated<Expr, Comma>>> (syntax_from_string "(1, 2)")) {
    Ok list => {
        let result: Expr = parse_quote { f $list }
        text_is (Splice.splice result) " f (1, 2)"
    },
    ParseError _ => 0,
}
def bare_sequence: () -> I32 = () => match (Parse.parse_all.<Sequence<Expr>> (syntax_from_string "a b")) {
    Ok arguments => {
        let result: Expr = parse_quote { f $arguments }
        text_is (Splice.splice result) " f a b"
    },
    ParseError _ => 0,
}
"#,
            &[
                ("spaced_splice", 1),
                ("repeated_expr", 1),
                ("repeated_ident", 1),
                ("item_sequence", 1),
                ("comma_list", 1),
                ("bare_sequence", 1),
            ],
        );
    }

    /// Quoted tokens resolve where the quotation was written, even in a helper
    /// module another module's code calls, and spliced tokens keep the
    /// caller's hygiene. Each quotation takes the call's next mark.
    #[test]
    fn quotations_stamp_hygiene_from_the_call() {
        let source = r#"use std.syntax.*
mod helper {
    use std.syntax.*
    pub def make = value: Syntax => Syntax :: quote { local $value }
}
def from_helper: () -> Syntax = () => helper.make (syntax_from_string "caller")
def from_entry: () -> Syntax = () => {
    let value = syntax_from_string "caller"
    quote { local $value }
}
macro touch = () => {
    let a = from_helper ()
    let b = from_entry ()
    syntax_from_string "()"
}
"#;
        let run = check_run_for(source);
        let entry = run.program.entry();
        let helper = run
            .program
            .modules()
            .iter()
            .map(|module| module.id)
            .find(|&id| {
                id != entry
                    && run
                        .program
                        .module_dotted_name(id)
                        .is_some_and(|name| name.ends_with("helper"))
            })
            .expect("the helper module exists");
        let lowered = lower_run(&run).expect("the probes should lower");
        install_templates(&run);
        crate::macro_runtime::quote::begin_call(crate::macro_runtime::quote::CallContext {
            next_mark: 100,
            ..Default::default()
        });
        let (from_helper, from_entry) = with_jit(&lowered, |engine| {
            type Probe = unsafe extern "C" fn(*const usize) -> u64;
            let call = |name: &str| {
                let symbol = instance_symbol(&lowered, name)
                    .unwrap_or_else(|| panic!("`{name}` is instantiated"));
                let probe = unsafe { engine.get_function::<Probe>(&symbol).unwrap() };
                let handle = unsafe { probe.call(std::ptr::null()) };
                crate::macro_runtime::arena::with_arena(|arena| {
                    arena.syntax(handle.into()).cloned()
                })
                .expect("a quotation gives syntax")
            };
            (call("from_helper"), call("from_entry"))
        });
        assert_eq!(crate::macro_runtime::quote::next_mark(), 102);
        for (syntax, module, mark) in [(&from_helper, helper, 100), (&from_entry, entry, 101)] {
            assert_eq!(syntax.text(), " local caller");
            assert_eq!(syntax.definition_module(), Some(module.0));
            assert_eq!(syntax.expansion_mark, Some(mark));
            let token = |text: &str| {
                syntax
                    .tokens()
                    .iter()
                    .find(|token| token.text == text)
                    .unwrap_or_else(|| panic!("`{text}` is in the result"))
                    .clone()
            };
            let local = token("local");
            assert_eq!(local.hygiene, Some((module.0, mark)), "a quoted name");
            assert!(
                matches!(
                    &local.origin,
                    Some(staple_syntax::Span::User {
                        location: Some(_),
                        ..
                    })
                ),
                "a quoted token points back into the macro source: {:?}",
                local.origin
            );
            assert_eq!(
                token("caller").hygiene,
                None,
                "a spliced name keeps the caller's"
            );
        }
    }

    /// Builds the check programs of the standard library's macros and records
    /// where the first lowering step rejects them. The result is written to
    /// the plan; the test is kept as the inventory's reproduction.
    #[test]
    #[ignore = "inventory; run while working on the runtime"]
    fn standard_library_lowering_inventory() {
        let runs = check_runs("def main = () => 0\n", CheckMode::All);
        let mut lines = Vec::new();
        for run in &runs {
            let label = format!("{:?}", run.package);
            match check(run) {
                Ok(module) => match lower(&module) {
                    Ok(_) => lines.push(format!("{label}: lowered")),
                    Err(diagnostics) => {
                        for diagnostic in diagnostics {
                            let message = diagnostic.to_string();
                            // A check program has no entry point of its own, so
                            // items nothing calls are expected to be unreachable.
                            if message.contains("is not reachable from any runtime root")
                                || message.contains("has no lowered body block")
                            {
                                continue;
                            }
                            lines.push(format!("{label}: {message}"));
                        }
                    }
                },
                Err(diagnostics) => {
                    for diagnostic in diagnostics {
                        lines.push(format!("{label}: check: {diagnostic}"));
                    }
                }
            }
        }
        panic!("{}", lines.join("\n"));
    }
    fn outcome<'a>(outcomes: &'a [CallOutcome], name: &str) -> &'a CallOutcome {
        outcomes
            .iter()
            .find(|outcome| outcome.name() == name)
            .unwrap_or_else(|| panic!("`{name}` was called"))
    }

    #[test]
    fn entry_functions_decode_every_argument_shape() {
        let outcomes = compiled_calls(concat!(
            "use std.syntax.*\n",
            "use std.clone.Clone\n",
            "macro ident: Ident -> Expr = name => parse_quote { $name }\n",
            "macro keyword: Ident<\"else\"> -> Expr = word => parse_quote { $word }\n",
            "macro grouped_expr: Expr -> Expr = value => parse_quote { ($value) }\n",
            "macro text: StringExpr -> Expr = value => parse_quote { $value }\n",
            "macro optional: (Ident; Option<Expr>) -> Expr = (name; value) => match value {\n",
            "    Some found => parse_quote { $name $found },\n",
            "    None => parse_quote { $name },\n",
            "}\n",
            "macro many: (Expr; Sequence<Expr>) -> Expr = (callee; arguments) => match (Clone.clone arguments) {\n",
            "    Sequence (first, rest) => match rest {\n",
            "        Sequence (first, rest) => parse_quote { $callee $first },\n",
            "        Sequence () => parse_quote { $callee },\n",
            "    },\n",
            "    Sequence () => parse_quote { $callee () },\n",
            "}\n",
            "macro pair: (Ident, Expr) -> Expr = (name, value) => parse_quote { $name $value }\n",
            "macro group: move Parenthesized<(Ident; Expr)> -> Expr = move value => match value {\n",
            "    Parenthesized (name; inner) => parse_quote { f $inner $name },\n",
            "}\n",
            "macro whole_group: Parenthesized<Expr> -> Expr = value => parse_quote { f $value }\n",
            "macro nodes: move Braced<Sequence<SyntaxNode>> -> Expr = move value => match value {\n",
            "    Braced (Sequence (first, rest)) => parse_quote { f $first },\n",
            "    Braced (Sequence ()) => parse_quote { f },\n",
            "}\n",
            "macro listed: move Parenthesized<Separated<Expr, Comma>> -> Expr = move list => match list {\n",
            "    Parenthesized (Separated (separator, elements, trailing)) => {\n",
            "        let rebuilt = Parenthesized (Separated (separator: separator, elements: elements, trailing: trailing))\n",
            "        parse_quote { f $rebuilt }\n",
            "    },\n",
            "}\n",
            "macro whole_list: Bracketed<Separated<Expr, Comma>> -> Expr = list => parse_quote { f $list }\n",
            "macro raw: Braced<Syntax> -> Syntax = value => quote { g $value }\n",
            "macro declare: (Visibility; Ident) -> Item = (visibility; name) => parse_quote { $visibility type $name = I32 }\n",
            "macro inspect modifiers (@traced): (MacroCallMetadata; Expr) -> Item = ((modifiers, visibility); value) => match modifiers {\n",
            "    Sequence () => parse_quote { $visibility let plain = $value },\n",
            "    _ => parse_quote { $visibility let traced = $value },\n",
            "}\n",
            "macro @mark: move Item -> Sequence<Item> = move item => Sequence (first: item, rest: Sequence ())\n",
            "macro @tagged: (Parenthesized<Expr>; Item) -> Sequence<Item> = (argument; item) => {\n",
            "    let Parenthesized (tag) = Clone.clone argument\n",
            "    let extra: Item = parse_quote { let tag = $tag }\n",
            "    Sequence (first: Clone.clone item, rest: Sequence (first: extra, rest: Sequence ()))\n",
            "}\n",
            "let a = ident x\n",
            "let b = keyword else\n",
            "let c = grouped_expr (1 + 2)\n",
            "let e = text \"hi\"\n",
            "let f1 = optional x 1\n",
            "let f2 = optional x\n",
            "let g1 = many f 1 2 3\n",
            "let g2 = many f 1\n",
            "let g3 = many f\n",
            "let h = pair (x, 1)\n",
            "let i = group (x 1)\n",
            "let i2 = whole_group ( 1 +  2 )\n",
            "let n1 = nodes { a b c }\n",
            "let n2 = nodes {}\n",
            "let j1 = listed (1, 2, 3,)\n",
            "let j2 = listed (1, 2)\n",
            "let k = whole_list [1,  2]\n",
            "let l = raw { 1 + 2 }\n",
            "declare pub A1\n",
            "declare B1\n",
            "@traced pub inspect 1\n",
            "pub inspect 2\n",
            "@mark\ntype M = I32\n",
            "@tagged(N)\ntype O = I32\n",
        ));
        let texts = |name: &str| {
            outcomes
                .iter()
                .filter(|outcome| outcome.name() == name)
                .map(CallOutcome::compiled_text)
                .collect::<Vec<_>>()
        };
        let expected: &[(&str, &[&str])] = &[
            ("ident", &["x"]),
            ("keyword", &["else"]),
            ("grouped_expr", &["((1 + 2))"]),
            ("text", &["\"hi\""]),
            ("optional", &["x 1", "x"]),
            ("many", &["f 2", "f", "f ()"]),
            ("pair", &["x 1"]),
            // Parts of a group decode from its contents.
            ("group", &["f 1 x"]),
            // An unchanged group splices as it was written.
            ("whole_group", &["f ( 1 +  2 )"]),
            ("nodes", &["f a", "f"]),
            // A rebuilt list keeps its trailing separator. A separator has no
            // source, so it is written without spaces.
            ("listed", &["f (1,2,3,)", "f (1,2)"]),
            ("whole_list", &["f [1,  2]"]),
            ("raw", &["g { 1 + 2 }"]),
            ("declare", &["pub type A1 = I32", "type B1 = I32"]),
            ("inspect", &["pub let traced = 1", "pub let plain = 2"]),
            ("mark", &["type M = I32"]),
            ("tagged", &["type O = I32\nlet tag = N"]),
        ];
        for (name, texts_expected) in expected {
            assert_eq!(&texts(name), texts_expected, "`{name}`");
        }
        let category = |name: &str| {
            outcome(&outcomes, name)
                .compiled
                .as_ref()
                .unwrap()
                .category()
        };
        assert_eq!(category("raw"), "syntax fragment");
        assert_eq!(category("mark"), "item sequence");
        assert_eq!(category("declare"), "item");
        assert_eq!(category("ident"), "expression");
    }
    /// The parent owns hygiene: quoted tokens take the call's marks, a
    /// constructed identifier takes the macro's module and one mark for the
    /// whole call, and a result gets fresh syntax ids.
    #[test]
    fn compiled_calls_take_hygiene_from_the_call() {
        let source = concat!(
            "use std.syntax.*\n",
            "macro fresh: Expr -> Item = value => {\n",
            "    let name = Ident \"tmp\"\n",
            "    let first: Expr = parse_quote { $name }\n",
            "    parse_quote { let x = $name + $name + $value + $first }\n",
            "}\n",
            "fresh 1\n",
        );
        let outcomes = compiled_calls(source);
        let [outcome] = outcomes.as_slice() else {
            panic!("one call was recorded, not {}", outcomes.len());
        };
        // `$first` keeps its quotation's leading space.
        assert_eq!(outcome.compiled_text(), "let x = tmp + tmp + 1 +  tmp");
        let (first, next) = outcome.marks;
        assert_eq!(first, FIRST_COMPILED_MARK);
        // Two quotations and the constructed identifier.
        assert_eq!(next, first + 3);
        let module = outcome.call.definition_module.0;
        let tokens = outcome.compiled.as_ref().unwrap().tokens();
        let hygiene = |text: &str| {
            tokens
                .iter()
                .filter(|token| token.text == text)
                .map(|token| token.hygiene)
                .collect::<Vec<_>>()
        };
        let names = hygiene("tmp");
        assert_eq!(names.len(), 3);
        let Some((name_module, name_mark)) = names[0] else {
            panic!("a constructed identifier has hygiene");
        };
        assert_eq!(name_module, module);
        assert!(
            names.iter().all(|hygiene| *hygiene == names[0]),
            "{names:?}"
        );
        let quoted = hygiene("let")
            .into_iter()
            .chain(hygiene("x"))
            .collect::<Vec<_>>();
        assert_eq!(quoted.len(), 2);
        assert!(
            quoted
                .iter()
                .all(|hygiene| matches!(hygiene, Some((quoted_module, mark))
            if *quoted_module == module && *mark != name_mark && (first..next).contains(mark)))
        );
        // The argument was written at the call site.
        assert_eq!(hygiene("1"), [None]);
        let id = outcome
            .compiled
            .as_ref()
            .unwrap()
            .id()
            .expect("an item has an id");
        assert!(
            id.0 >= check_run_for(source).program.next_syntax_id(),
            "{id:?} is renumbered"
        );
    }
}

#[cfg(unix)]
mod library_tests {
    use std::ffi::{CStr, CString, c_char, c_int, c_void};
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use super::*;
    use crate::codegen::{CodeGenerator, EmissionUnit, LibrarySpec};
    use crate::macro_expand::check_program::entry_function_name;
    use crate::macro_expand::compiled_call::{compiled_result, record_calls};
    use crate::macro_runtime::intrinsics::{
        INTRINSICS, clear_compile_error, resolve_intrinsic, take_compile_error,
    };
    use crate::macro_runtime::quote::{CallContext, begin_call};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "staple-lib-test-{label}-{}-{id}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("tempdir should be created");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    unsafe extern "C" {
        fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn dlclose(handle: *mut c_void) -> c_int;
        fn dlerror() -> *const c_char;
    }

    const RTLD_NOW: c_int = 2;
    #[cfg(target_os = "macos")]
    const RTLD_LOCAL: c_int = 4;
    #[cfg(not(target_os = "macos"))]
    const RTLD_LOCAL: c_int = 0;

    /// Gives the address of a host intrinsic, or null for a name the host
    /// doesn't have, which the library's bind reports back.
    extern "C" fn resolve_host_symbol(name: *const c_char) -> *const c_void {
        let name = unsafe { CStr::from_ptr(name) };
        name.to_str()
            .ok()
            .and_then(resolve_intrinsic)
            .unwrap_or(std::ptr::null())
    }

    /// A resolver missing one symbol, to check that bind names it.
    extern "C" fn resolve_without_quote_begin(name: *const c_char) -> *const c_void {
        let spelled = unsafe { CStr::from_ptr(name) };
        if spelled.to_bytes() == b"__staple_syntax_quote_begin" {
            return std::ptr::null();
        }
        resolve_host_symbol(name)
    }

    type Resolver = extern "C" fn(*const c_char) -> *const c_void;

    struct LoadedLibrary {
        handle: *mut c_void,
    }

    impl LoadedLibrary {
        fn open(path: &Path) -> Self {
            let spelled =
                CString::new(path.as_os_str().as_encoded_bytes()).expect("path has no NUL");
            let handle = unsafe { dlopen(spelled.as_ptr(), RTLD_NOW | RTLD_LOCAL) };
            assert!(
                !handle.is_null(),
                "could not load `{}`: {}",
                path.display(),
                last_dlerror()
            );
            Self { handle }
        }

        fn symbol(&self, name: &str) -> Option<*mut c_void> {
            let spelled = CString::new(name).ok()?;
            let symbol = unsafe { dlsym(self.handle, spelled.as_ptr()) };
            (!symbol.is_null()).then_some(symbol)
        }

        /// Binds the host symbols, returning the first name `resolve` had no
        /// address for.
        fn bind(&self, resolve: Resolver) -> Option<String> {
            let bind = self
                .symbol("__staple_library_bind")
                .expect("library exports `__staple_library_bind`");
            let bind: unsafe extern "C" fn(Resolver) -> *const c_char =
                unsafe { std::mem::transmute(bind) };
            let missing = unsafe { bind(resolve) };
            (!missing.is_null()).then(|| {
                unsafe { CStr::from_ptr(missing) }
                    .to_string_lossy()
                    .into_owned()
            })
        }

        fn bind_and_init(&self) {
            assert_eq!(
                self.bind(resolve_host_symbol),
                None,
                "every host symbol binds"
            );

            let init = self
                .symbol("__staple_library_init")
                .expect("library exports `__staple_library_init`");
            let init: unsafe extern "C" fn() -> i32 = unsafe { std::mem::transmute(init) };
            assert_eq!(
                unsafe { init() },
                0,
                "initialization finishes without `exit`"
            );
        }

        fn entry(&self, index: usize) -> unsafe extern "C" fn(u64) -> u64 {
            let symbol = self
                .symbol(&format!("__staple_entry.{index}"))
                .unwrap_or_else(|| panic!("library exports `__staple_entry.{index}`"));
            unsafe { std::mem::transmute(symbol) }
        }

        fn exit_code(&self) -> i32 {
            let symbol = self
                .symbol("__staple_library_exit_code")
                .expect("library exports `__staple_library_exit_code`");
            unsafe { *(symbol as *const i32) }
        }
    }

    impl Drop for LoadedLibrary {
        fn drop(&mut self) {
            unsafe {
                dlclose(self.handle);
            }
        }
    }

    fn last_dlerror() -> String {
        let message = unsafe { dlerror() };
        if message.is_null() {
            "unknown dlerror".to_owned()
        } else {
            unsafe { CStr::from_ptr(message) }
                .to_string_lossy()
                .into_owned()
        }
    }

    fn link_shared_library(object: &Path, output: &Path) {
        let linker = std::env::var_os("CC").unwrap_or_else(|| "cc".into());
        let mut command = Command::new(&linker);
        command.arg(object).arg("-o").arg(output);
        if cfg!(target_os = "macos") {
            command.args(["-dynamiclib", "-undefined", "dynamic_lookup"]);
        } else {
            command.args(["-shared", "-lm"]);
        }
        let result = command.output().expect("linker should run");
        assert!(
            result.status.success(),
            "linker failed:\n{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }

    fn build_library(run: &CheckRun, entries: Vec<String>, dir: &Path) -> PathBuf {
        let lowered = lower_run(run).expect("check program should lower");
        let object_path = dir.join("macro_lib.o");
        let ext = if cfg!(target_os = "macos") {
            "dylib"
        } else {
            "so"
        };
        let lib_path = dir.join(format!("libmacro.{ext}"));
        let spec = LibrarySpec {
            entries,
            host_symbols: INTRINSICS
                .iter()
                .map(|intrinsic| intrinsic.symbol.to_owned())
                .collect(),
            trap_exit: true,
            checked_entries: Vec::new(),
        };
        let context = inkwell::context::Context::create();
        CodeGenerator::new(&context)
            .emit_unit_object(
                &lowered,
                &EmissionUnit::whole_program().with_library(spec),
                &object_path,
                None,
            )
            .expect("library object should emit");
        link_shared_library(&object_path, &lib_path);
        lib_path
    }

    #[test]
    #[ignore = "builds and links a shared library; run scripts/test-macro-libraries.sh"]
    fn library_call_nm_panic_and_compile_error() {
        let source = concat!(
            "use std.process.panic\n",
            "use std.syntax.*\n",
            "macro twice: Expr -> Expr = value => parse_quote { $value + $value }\n",
            "macro boom: Expr -> Expr = _value => panic \"macro exploded\"\n",
            "macro bad: Expr -> Expr = _value => compile_error \"bad macro input\"\n",
            "let a = twice (1 + 2)\n",
        );
        let (run, calls) = record_calls(|| check_run_for(source));
        let entry = run.program.entry();
        let calls = calls
            .into_iter()
            .filter(|call| call.definition_module == entry)
            .collect::<Vec<_>>();
        assert_eq!(calls.len(), 1);
        let call = &calls[0];

        let lowered = lower_run(&run).expect("check program should lower");
        let module = run.program.module(entry);
        let mut entries = Vec::new();
        for macro_name in ["twice", "boom", "bad"] {
            let decl = module
                .syntax
                .items
                .iter()
                .find_map(|item| match item {
                    staple_syntax::Item::MacroDeclaration(decl) if decl.name == macro_name => {
                        Some(decl)
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("macro `{macro_name}` exists"));
            let name = entry_function_name(decl);
            let symbol = instance_symbol(&lowered, &crate::resolve::mangle_function_name(&name))
                .unwrap_or_else(|| panic!("`{name}` is instantiated"));
            entries.push(symbol);
        }

        let temp = TempDir::new("call");
        let lib_path = build_library(&run, entries, &temp.0);

        let nm = Command::new("nm")
            .arg("-u")
            .arg(&lib_path)
            .output()
            .expect("nm should run");
        assert!(nm.status.success(), "nm -u failed");
        let undefined = String::from_utf8_lossy(&nm.stdout);
        for line in undefined.lines() {
            let trimmed = line.trim();
            assert!(
                !trimmed.contains("__staple_syntax_"),
                "library has undefined host intrinsic `{trimmed}`"
            );
            assert!(
                trimmed != "exit"
                    && trimmed != "_exit"
                    && !trimmed.ends_with(" exit")
                    && !trimmed.ends_with(" _exit"),
                "library has undefined exit `{trimmed}`"
            );
        }

        install_templates(&run);
        let library = LoadedLibrary::open(&lib_path);
        // A resolver without an address reports the symbol instead of leaving
        // a null slot to crash on. Binding again fills every slot.
        assert_eq!(
            library.bind(resolve_without_quote_begin).as_deref(),
            Some("__staple_syntax_quote_begin")
        );
        library.bind_and_init();

        // 1. Normal call matches the JIT harness.
        begin_call(CallContext {
            definition_module: call.definition_module,
            next_mark: FIRST_COMPILED_MARK,
            call_site: call.call_site.clone(),
            identifier_mark: None,
        });
        let handle = crate::macro_runtime::args::insert_arguments(&call.arguments);
        let result_handle = unsafe { library.entry(0)(handle) };
        assert_ne!(result_handle, u64::MAX, "call should not trap exit");
        let syntax = crate::macro_runtime::arena::with_arena(|arena| {
            arena.syntax(result_handle.into()).cloned()
        })
        .expect("an entry function returns syntax");
        crate::macro_runtime::arena::reset();
        let mut next_syntax_id = run.program.next_syntax_id();
        let result = compiled_result(&call.result, syntax, &mut next_syntax_id)
            .expect("result should decode")
            .text();
        let harness_outcomes = compiled_calls(source);
        assert_eq!(result, harness_outcomes[0].compiled_text());

        // 2. `panic` traps `exit 1` and returns `u64::MAX`.
        clear_compile_error();
        begin_call(CallContext {
            definition_module: call.definition_module,
            next_mark: FIRST_COMPILED_MARK,
            call_site: call.call_site.clone(),
            identifier_mark: None,
        });
        let handle = crate::macro_runtime::args::insert_arguments(&call.arguments);
        let panic_result = unsafe { library.entry(1)(handle) };
        crate::macro_runtime::arena::reset();
        assert_eq!(panic_result, u64::MAX);
        assert_eq!(library.exit_code(), 1);
        assert_eq!(take_compile_error(), None);

        // 3. `compile_error` records its message, traps `exit 1`, and returns `u64::MAX`.
        clear_compile_error();
        begin_call(CallContext {
            definition_module: call.definition_module,
            next_mark: FIRST_COMPILED_MARK,
            call_site: call.call_site.clone(),
            identifier_mark: None,
        });
        let handle = crate::macro_runtime::args::insert_arguments(&call.arguments);
        let error_result = unsafe { library.entry(2)(handle) };
        crate::macro_runtime::arena::reset();
        assert_eq!(error_result, u64::MAX);
        assert_eq!(library.exit_code(), 1);
        assert_eq!(take_compile_error().as_deref(), Some("bad macro input"));
    }

    #[test]
    #[ignore = "builds and links a shared library; run scripts/test-macro-libraries.sh"]
    fn manifest_maps_modules_and_hygiene_across_compilations() {
        use crate::macro_runtime::manifest::{LibraryManifest, build_manifest};

        let source1 = concat!(
            "mod macros {\n",
            "    use std.syntax.*\n",
            "    pub macro twice: Expr -> Expr = value => {\n",
            "        let tmp = Ident \"local\"\n",
            "        parse_quote { { let $tmp = $value; $tmp + $value } }\n",
            "    }\n",
            "}\n",
            "let a = macros.twice (1 + 2)\n",
        );
        let (run1, calls1) = record_calls(|| check_run_for(source1));
        let module1 = run1
            .program
            .modules()
            .iter()
            .find(|module| module.name.as_deref() == Some("macros"))
            .expect("macros module in compilation 1")
            .id;
        let call1 = calls1
            .into_iter()
            .find(|call| call.definition_module == module1)
            .expect("call in compilation 1");
        let lowered1 = lower_run(&run1).expect("compilation 1 lowers");
        let name1 = entry_function_name(&call1.declaration);
        let symbol1 = instance_symbol(&lowered1, &crate::resolve::mangle_function_name(&name1))
            .unwrap_or_else(|| panic!("`{name1}` is instantiated"));

        let temp = TempDir::new("manifest");
        let lib_path = build_library(&run1, vec![symbol1], &temp.0);
        let manifest = build_manifest(
            &run1.expanded,
            &[(
                module1,
                call1.declaration.syntax.id,
                "__staple_entry.0".to_owned(),
            )],
            &run1.templates,
        )
        .expect("manifest builds");
        manifest.write_beside(&lib_path).expect("manifest writes");

        // Second compilation with shifted ModuleIds and SyntaxIds.
        let source2 = concat!(
            "mod extra {\n",
            "    pub let pad1 = 10\n",
            "    pub let pad2 = 20\n",
            "}\n",
            "mod macros {\n",
            "    use std.syntax.*\n",
            "    pub macro twice: Expr -> Expr = value => {\n",
            "        let tmp = Ident \"local\"\n",
            "        parse_quote { { let $tmp = $value; $tmp + $value } }\n",
            "    }\n",
            "}\n",
            "let a = macros.twice (1 + 2)\n",
        );
        let (program2, calls2) = record_calls(|| {
            let loaded = ProgramLoader::new()
                .with_standard_library_root(standard_library_root())
                .load_source(source2, &workspace_root())
                .expect("source2 loads");
            let (expanded, _, _) =
                crate::macro_expand::expand_program_checked(loaded, true, None, false)
                    .expect("source2 expands");
            expanded
        });
        let module2 = program2
            .modules()
            .iter()
            .find(|module| module.name.as_deref() == Some("macros"))
            .expect("macros module in compilation 2")
            .id;
        assert_ne!(module1, module2, "ModuleId must differ across compilations");
        let call2 = calls2
            .into_iter()
            .find(|call| call.definition_module == module2)
            .expect("call in compilation 2");
        assert_ne!(
            call1.declaration.syntax.id, call2.declaration.syntax.id,
            "SyntaxId must differ across compilations"
        );

        let decoded_manifest = LibraryManifest::read_beside(&lib_path).expect("manifest reads");
        let loaded = decoded_manifest
            .resolve(&program2, &lib_path)
            .expect("manifest resolves against compilation 2");
        assert_eq!(
            loaded
                .entries
                .get(&crate::EntryId::Overload(call2.overload.clone()))
                .map(String::as_str),
            Some("__staple_entry.0")
        );

        crate::macro_runtime::quote::install_templates(std::sync::Arc::new(loaded.templates));
        let library = LoadedLibrary::open(&lib_path);
        library.bind_and_init();
        let shim = library.entry(0);

        begin_call(CallContext {
            definition_module: call2.definition_module,
            next_mark: FIRST_COMPILED_MARK,
            call_site: call2.call_site.clone(),
            identifier_mark: None,
        });
        let handle = crate::macro_runtime::args::insert_arguments(&call2.arguments);
        let result_handle = unsafe { shim(handle) };
        assert_ne!(result_handle, u64::MAX, "call should not trap exit");
        let syntax = crate::macro_runtime::arena::with_arena(|arena| {
            arena.syntax(result_handle.into()).cloned()
        })
        .expect("an entry function returns syntax");
        crate::macro_runtime::arena::reset();
        let mut next_syntax_id = program2.next_syntax_id();
        let expanded = compiled_result(&call2.result, syntax, &mut next_syntax_id)
            .expect("result should decode");
        assert_eq!(expanded.text(), "{ let local = (1 + 2); local + (1 + 2) }");
        let local_hygiene = expanded
            .tokens()
            .iter()
            .filter(|token| token.text == "local")
            .map(|token| token.hygiene)
            .collect::<Vec<_>>();
        assert_eq!(local_hygiene.len(), 2);
        assert!(
            local_hygiene
                .iter()
                .all(|hygiene| matches!(hygiene, Some((module, _)) if *module == module2.0)),
            "expected compilation 2 module {}, got {local_hygiene:?}",
            module2.0
        );
        let let_hygiene = expanded
            .tokens()
            .iter()
            .find(|token| token.text == "let")
            .and_then(|token| token.hygiene);
        assert!(
            matches!(let_hygiene, Some((module, _)) if module == module2.0),
            "expected quotation hygiene from compilation 2 module {}, got {let_hygiene:?}",
            module2.0
        );
    }
}
