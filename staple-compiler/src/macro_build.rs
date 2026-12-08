//! Building macro libraries and running compiled macro calls.
//!
//! [`CompiledMacroBackend`] builds a package library for each dependency and
//! a closure library for each macro of the program being expanded, caches
//! them ([`cache`]), links them with the host's C compiler and runs calls in a
//! `__macro-server` child process. A [`NameResolver`](crate::NameResolver)
//! whose engine is [`MacroEngine::Compiled`] installs one for its own
//! expansion; a caller that runs several phases under one backend, as the
//! command-line compiler does, installs it with
//! [`with_macro_backend`](crate::with_macro_backend).

mod backend;
pub mod cache;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};

pub use backend::{
    CompiledMacroBackend, LibraryRecord, UnavailableMacroBackend, is_pending_library,
    pending_library_reason,
};

/// Which engine runs macro calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MacroEngine {
    Interp,
    #[default]
    Compiled,
}

impl MacroEngine {
    /// `STAPLE_MACRO_ENGINE` (`interp` or `compiled`), else compiled code.
    /// An unknown value is ignored.
    pub fn from_environment() -> Self {
        std::env::var("STAPLE_MACRO_ENGINE")
            .ok()
            .and_then(|value| parse_macro_engine(&value).ok())
            .unwrap_or_default()
    }
}

pub fn parse_macro_engine(value: &str) -> Result<MacroEngine, String> {
    match value {
        "interp" => Ok(MacroEngine::Interp),
        "compiled" => Ok(MacroEngine::Compiled),
        _ => Err(format!(
            "unknown macro engine `{value}`; expected `interp` or `compiled`"
        )),
    }
}

/// Where the compiled engine finds its server and keeps its libraries.
#[derive(Debug, Clone)]
pub struct MacroBuildConfig {
    /// The executable started as `<server> __macro-server`.
    pub server: PathBuf,
    /// The compiler's identity, part of every library's fingerprint.
    pub identity: cache::Fingerprint,
    /// The shared cache for macro libraries, if any. A package's own libraries
    /// also go to its `target` directory.
    pub cache: Option<PathBuf>,
    /// Whether to print a line when the standard library's macros are built
    /// because no cache had them.
    pub announce_standard_library: bool,
}

impl MacroBuildConfig {
    /// The configuration of the running `staple` executable: it is its own
    /// server, its identity is a hash of its bytes, and its cache is
    /// `STAPLE_MACRO_CACHE`, else the user cache.
    pub fn for_current_executable() -> Result<Self, String> {
        let server = std::env::current_exe().map_err(|error| {
            format!("internal error: could not locate `staple` binary: {error}")
        })?;
        Ok(Self {
            server,
            identity: cache::compiler_identity()?,
            cache: std::env::var_os("STAPLE_MACRO_CACHE")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
                .or_else(|| cache::user_cache_root().map(|root| root.join("macros"))),
            announce_standard_library: true,
        })
    }

    /// The configuration of a program that embeds the compiler, such as the
    /// compiler's tests or the language server.
    ///
    /// - The server is `STAPLE_MACRO_SERVER`, else a `staple-macro-server`
    ///   executable beside the running one or in its parent directory (where
    ///   Cargo puts a package's binaries, next to the `deps` directory that
    ///   holds its test executables).
    /// - The identity is [`cache::source_identity`], so every executable built
    ///   from the same sources shares libraries.
    /// - The cache is `STAPLE_MACRO_CACHE`, else `staple-macro-cache` beside a
    ///   server found in a Cargo target directory, else the user cache.
    pub fn for_embedding() -> Result<Self, String> {
        let identity = cache::source_identity();
        let explicit_cache = std::env::var_os("STAPLE_MACRO_CACHE")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        if let Some(server) =
            std::env::var_os("STAPLE_MACRO_SERVER").filter(|path| !path.is_empty())
        {
            return Ok(Self {
                server: PathBuf::from(server),
                identity,
                cache: explicit_cache
                    .or_else(|| cache::user_cache_root().map(|root| root.join("macros"))),
                announce_standard_library: false,
            });
        }
        let current = std::env::current_exe().map_err(|error| {
            format!("internal error: could not locate the running executable: {error}")
        })?;
        let name = format!("staple-macro-server{}", std::env::consts::EXE_SUFFIX);
        let server = current
            .ancestors()
            .skip(1)
            .take(2)
            .map(|directory| directory.join(&name))
            .find(|candidate| candidate.is_file())
            .ok_or_else(|| {
                format!(
                    "could not find a macro server: set `STAPLE_MACRO_SERVER`, or build `{name}` beside `{}`",
                    current.display()
                )
            })?;
        let cache = explicit_cache.or_else(|| {
            server
                .parent()
                .map(|directory| directory.join("staple-macro-cache"))
        });
        Ok(Self {
            server,
            identity,
            cache,
            announce_standard_library: false,
        })
    }
}

/// A lock for one artifact name, so threads of one process build each
/// library once and the others wait for it.
fn build_lock(key: &str) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
    LOCKS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .entry(key.to_owned())
        .or_default()
        .clone()
}

pub fn shared_library_extension() -> &'static str {
    if cfg!(target_os = "macos") {
        "dylib"
    } else if cfg!(windows) {
        "dll"
    } else {
        "so"
    }
}

/// Links objects into a shared library for the host, with the host's C
/// compiler (`CC`, or `cc`). Macro libraries are loaded by the compiler, so
/// they never follow the program's target or linker options.
pub fn link_host_shared_library(objects: &[PathBuf], output: &Path) -> Result<(), String> {
    let linker = std::env::var_os("CC").unwrap_or_else(|| "cc".into());
    let mut command = Command::new(&linker);
    command.args(objects).arg("-o").arg(output);
    let host = cache::target_triple(None);
    if host.split('-').any(|component| component == "linux") {
        command.arg("-lm");
    }
    if host.contains("apple") {
        command.args(["-dynamiclib", "-undefined", "dynamic_lookup"]);
    } else {
        command.arg("-shared");
    }
    run_linker(&mut command)
}

/// Runs a linker command, reporting its standard error if it fails.
pub fn run_linker(command: &mut Command) -> Result<(), String> {
    let linker = command.get_program().to_owned();
    let result = command.output().map_err(|error| {
        format!(
            "could not run linker `{}`: {error}",
            linker.to_string_lossy()
        )
    })?;
    if result.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&result.stderr);
    Err(format!(
        "linker `{}` failed{}{}",
        linker.to_string_lossy(),
        if stderr.is_empty() { "" } else { ":\n" },
        stderr.trim_end()
    ))
}

fn format_diagnostics(diagnostics: Vec<staple_syntax::Diagnostic>) -> String {
    diagnostics
        .into_iter()
        .map(|diagnostic| diagnostic.to_string())
        .collect::<Vec<_>>()
        .join("\n")
}
