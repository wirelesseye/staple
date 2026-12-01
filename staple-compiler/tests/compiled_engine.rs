//! The compiled macro engine, reached through `NameResolver` from the
//! compiler's own tests: the backend, its cache and the server live in the
//! compiler, and the server is the `staple-macro-server` binary.

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use staple_compiler::macro_build::MacroBuildConfig;
use staple_compiler::{MacroEngine, NameResolver, ProgramLoader, TypeChecker};
use staple_syntax::Diagnostic;
use std::path::{Path, PathBuf};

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
