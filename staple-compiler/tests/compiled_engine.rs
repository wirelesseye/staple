//! The compiled macro engine, reached through `NameResolver` from the
//! compiler's own tests: the backend, its cache and the server live in the
//! compiler, and the server is the `staple-macro-server` binary.

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use staple_compiler::macro_build::{CompiledMacroBackend, MacroBuildConfig};
use staple_compiler::{
    ClosureLibraryRequest, CodeCheck, CodeCheckRequest, CompiledCall, ConstantCall, MacroBackend,
    MacroEngine, NameResolver, OverloadId, Program, ProgramLoader, TypeChecker, with_macro_backend,
};
use staple_syntax::{Diagnostic, Syntax, SyntaxId};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

fn resolve(
    source: &str,
    engine: MacroEngine,
) -> Result<staple_compiler::TypedModule, Vec<Diagnostic>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let program = ProgramLoader::new()
        .with_standard_library_root(root.join("stdlib"))
        .load_source(source, root)
        .unwrap_or_else(|error| panic!("load: {error}"));
    let resolved = NameResolver::new()
        .with_macro_engine(engine)
        .resolve_program(program)?;
    TypeChecker::new().check(resolved)
}

/// The libraries named `closure-<name>-…` in any directory the build writes.
fn closure_libraries(name: &str) -> Vec<PathBuf> {
    let config = MacroBuildConfig::for_embedding().expect("the macro server is found");
    let prefix = format!("closure-{name}-");
    let mut found = Vec::new();
    for directory in config.cache.iter() {
        let Ok(entries) = std::fs::read_dir(directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let file = entry.file_name().to_string_lossy().into_owned();
            if file.starts_with(&prefix) && !file.ends_with(".manifest") {
                found.push(entry.path());
            }
        }
    }
    found
}

#[test]
fn the_embedded_configuration_finds_the_server_binary() {
    let config = MacroBuildConfig::for_embedding().expect("the macro server is found");
    assert!(config.server.is_file(), "{}", config.server.display());
    assert_eq!(
        config.server.file_stem().and_then(|stem| stem.to_str()),
        Some("staple-macro-server")
    );
    let cache = config.cache.expect("a cache directory");
    assert!(
        cache.ends_with("staple-macro-cache"),
        "the tests' cache is under the target directory: {}",
        cache.display()
    );
}

#[test]
fn a_macro_runs_as_compiled_code_through_the_name_resolver() {
    let source = "\
use std.syntax.*
use std.clone.Clone

macro compiled_engine_probe: Expr -> Expr = value => {
    let cloned = Clone.clone value
    parse_quote { ($cloned) + 1 }
}

pub def main = () => compiled_engine_probe 41
";
    resolve(source, MacroEngine::Compiled).unwrap_or_else(|errors| panic!("{errors:?}"));
    assert!(
        !closure_libraries("compiled_engine_probe").is_empty(),
        "the compiled engine built a closure library for the macro"
    );
}

#[test]
fn a_panicking_macro_reports_its_message_from_compiled_code() {
    let source = "\
use std.syntax.*

macro compiled_engine_panics: Expr -> Expr = value => {
    panic \"compiled engine probe\"
    value
}

pub def main = () => compiled_engine_panics 1
";
    let compiled = resolve(source, MacroEngine::Compiled).expect_err("the macro panics");
    let messages = compiled
        .iter()
        .map(|diagnostic| diagnostic.message.clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(messages.contains("compiled engine probe"), "{messages}");
    assert!(
        !messages.contains("could not be run as compiled code"),
        "{messages}"
    );
}

/// The messages of the diagnostics `source` gets with the compiled engine.
fn compiled_messages(source: &str) -> Vec<String> {
    match resolve(source, MacroEngine::Compiled) {
        Ok(_) => Vec::new(),
        Err(diagnostics) => diagnostics
            .into_iter()
            .map(|diagnostic| diagnostic.message)
            .collect(),
    }
}

#[test]
fn compile_time_code_nothing_uses_is_type_checked() {
    for (what, source) in [
        (
            "an unused macro",
            "use std.syntax.(Expr)\n\
             macro unused: Expr -> Expr = value => { let count: I32 = value; value }\n\
             let a = 0\n",
        ),
        (
            "an unused helper",
            "use std.syntax.(Expr)\n\
             def unused_helper: Expr -> I32 = value => value\n\
             let a = 0\n",
        ),
        (
            "an unused `Parse` implementation",
            "use std.syntax.(Ident, Parse, ParseError)\n\
             pub type Name wrap pub Ident<String>\n\
             impl Parse Name { parse = mut input => Ok (Name 1) }\n\
             let a = 0\n",
        ),
    ] {
        let messages = compiled_messages(source);
        assert!(
            messages
                .iter()
                .any(|message| message.starts_with("expected `") && message.contains("found `")),
            "{what}: {messages:?}"
        );
    }
}

/// A backend that counts how the checks of unused compile-time code ended.
struct CountingChecks {
    inner: CompiledMacroBackend,
    checks: Arc<Mutex<Vec<CodeCheck>>>,
}

impl MacroBackend for CountingChecks {
    fn begin(&mut self, program: &Program) -> Result<(), Vec<Diagnostic>> {
        self.inner.begin(program)
    }

    fn available(&self, overload: &OverloadId) -> bool {
        self.inner.available(overload)
    }

    fn prepare(&mut self, request: ClosureLibraryRequest<'_>) -> Result<Vec<SyntaxId>, Vec<Diagnostic>> {
        self.inner.prepare(request)
    }

    fn check(&mut self, request: CodeCheckRequest<'_>) -> Option<Result<CodeCheck, Vec<Diagnostic>>> {
        let result = self.inner.check(request);
        if let Some(Ok(outcome)) = &result {
            self.checks.lock().unwrap().push(*outcome);
        }
        result
    }

    fn call(&mut self, call: &CompiledCall<'_>) -> Option<Result<(Syntax, u64), String>> {
        self.inner.call(call)
    }

    fn call_constant(&mut self, call: &ConstantCall<'_>) -> Option<Result<(Syntax, u64), String>> {
        self.inner.call_constant(call)
    }
}

#[test]
fn a_warm_build_does_not_check_unused_code_again() {
    let source = "\
use std.syntax.(Expr, parse_quote)

macro warm_check_unused: Expr -> Expr = value => parse_quote { ($value) + 1 }

pub def main = () => 0
";
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let checks = Arc::new(Mutex::new(Vec::new()));
    for _ in 0..2 {
        let program = ProgramLoader::new()
            .with_standard_library_root(root.join("stdlib"))
            .load_source(source, root)
            .unwrap_or_else(|error| panic!("load: {error}"));
        let config = MacroBuildConfig::for_embedding().expect("the macro server is found");
        let backend = CountingChecks {
            inner: CompiledMacroBackend::new(config).expect("a backend starts"),
            checks: checks.clone(),
        };
        with_macro_backend(Box::new(backend), true, || NameResolver::new().resolve_program(program))
            .unwrap_or_else(|errors| panic!("{errors:?}"));
    }
    let checks = checks.lock().unwrap();
    assert_eq!(checks.len(), 2, "both builds ask for the check: {checks:?}");
    assert_ne!(checks[0], CodeCheck::Pending, "{checks:?}");
    assert_eq!(checks[1], CodeCheck::Cached, "{checks:?}");
}
