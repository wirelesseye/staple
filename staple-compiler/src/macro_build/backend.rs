use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::macro_expand::check_program::{BindingType, compile_time_binding_types};
use crate::macro_runtime::canonical::canonical_items;
use crate::macro_runtime::client::{LibraryHandle, MacroClient};
use crate::macro_runtime::instance_symbol;
use crate::macro_runtime::intrinsics;
use crate::macro_runtime::manifest::{LibraryManifest, build_manifest, stable_entry_key};
use crate::macro_runtime::quote::CallContext;
use crate::{
    ClosureLibraryRequest, CodeCheck, CodeCheckRequest, CodeGenerator, CompiledCall, ConstantCall,
    EmissionUnit, EntryId, IrOptimization, LibrarySpec, Lowerer, MacroBackend, MacroEffectEntry,
    NameResolver, OverloadId, PackageLibraryBuild, Program, TypeChecker, prepare_package_library,
};
use staple_project::{ActiveFeatures, FeatureSelection, PackageGraph, PackageId};
use staple_syntax::{Diagnostic, Span, Syntax, SyntaxId};

use super::MacroBuildConfig;
use super::cache::{self, Destination, Placement};

/// The IR pipeline for package libraries and their macro-mode objects, which
/// are built once per fingerprint. `O1` makes the standard library's library
/// about a quarter smaller and its macro-mode object a third smaller, at no
/// cost in build time; calls are no faster, since a call's time goes to the
/// wire and the host's syntax intrinsics. An earlier build saw a sequence
/// argument lose its elements at `O1`. It no longer reproduces, even with
/// frequent collections, and the collector already resolves interior
/// pointers.
const PACKAGE_OPTIMIZATION: IrOptimization = IrOptimization::O1;
/// The IR pipeline for closure libraries, which are rebuilt after an edit to
/// a macro's closure. `O1` made their codegen 25–35% slower and calls no
/// faster.
const CLOSURE_OPTIMIZATION: IrOptimization = IrOptimization::O0;

/// What every backend of one compiler invocation built, shared with the
/// backends that expand a dependency package.
#[derive(Default)]
struct MacroStats {
    closure_libraries: Vec<Vec<String>>,
    /// How long each step of each closure library build took, in the order
    /// of `closure_libraries`.
    closure_steps: Vec<Vec<(&'static str, Duration)>>,
    package_libraries: Vec<String>,
    closure_time: Duration,
    package_time: Duration,
    /// Checks of compile-time code no library checked, and their total time.
    code_checks: usize,
    code_check_time: Duration,
    /// Calls per macro: how many, and their total time, including the wire
    /// encoding both ways.
    calls: BTreeMap<String, (u32, Duration)>,
}

/// The macro-mode objects and fingerprints of the packages prepared so far,
/// by package name, so a library can link its dependencies' objects.
#[derive(Default)]
struct PreparedPackages {
    objects: HashMap<String, PathBuf>,
    libraries: HashMap<String, PathBuf>,
    fingerprints: HashMap<String, cache::Fingerprint>,
}

type SharedStats = Arc<Mutex<MacroStats>>;
type SharedPackages = Arc<Mutex<PreparedPackages>>;

/// What a language server's analyses and its background builds share: the
/// newest library built or found for each cache name, and the builds that
/// failed. An analysis never builds; it uses these instead.
#[derive(Clone, Default)]
pub struct LibraryRecord(Arc<Mutex<RecordedLibraries>>);

#[derive(Default)]
struct RecordedLibraries {
    /// The newest library for each cache name (a package's name, or a
    /// closure library's name, which stands for one macro overload).
    newest: HashMap<String, PathBuf>,
    failures: HashMap<(String, cache::Fingerprint), RecordedFailure>,
    /// The libraries the newest analysis lacked, by cache name and
    /// fingerprint, and how many analyses have published theirs.
    wanted: HashSet<(String, cache::Fingerprint)>,
    version: u64,
    /// The library a closure library's name had when the closure's source
    /// hashed to the given value, while that library was current.
    unchanged: HashMap<(String, u64), PathBuf>,
}

struct RecordedFailure {
    diagnostics: Vec<Diagnostic>,
    /// A hash of the files the diagnostics point into, as they were when the
    /// build failed. When they have changed since, the positions may have
    /// moved, so the build runs again to report them where they are now.
    sources: cache::Fingerprint,
}

/// The diagnostic an analysis reports at a call of a macro that has no
/// library yet. Its invocations stay unexpanded until a build finishes.
/// Says `name`'s library is still being built. `name` is a macro, or a
/// constant when `constant` holds.
fn pending_diagnostic(name: &str, constant: bool) -> Diagnostic {
    let kind = if constant { "constant" } else { "macro" };
    Diagnostic::information(Span::Compiler, format!("{kind} `{name}` is being compiled"))
}

/// The diagnostic at a call of a macro, or at a `const`, when no library can
/// be built for it. `reason` says why.
fn unavailable_diagnostic(name: &str, constant: bool, reason: &str) -> Diagnostic {
    let message = match constant {
        true => format!("constant `{name}` is not computed: {reason}"),
        false => format!("macro `{name}` is not expanded: {reason}"),
    };
    Diagnostic::information(Span::Compiler, message)
}

/// Whether `diagnostic` says a macro's or a constant's library is still being
/// built, or can't be built here, which is information rather than an error.
pub fn is_pending_library(diagnostic: &Diagnostic) -> bool {
    pending_library_reason(diagnostic).is_some()
}

/// For a diagnostic that says a library is still being built, `Some(None)`;
/// for one that says it can't be built here, `Some` of the reason.
pub fn pending_library_reason(diagnostic: &Diagnostic) -> Option<Option<&str>> {
    let message = &diagnostic.message;
    let rest = message
        .strip_prefix("macro `")
        .map(|rest| (rest, "` is not expanded: "))
        .or_else(|| {
            message
                .strip_prefix("constant `")
                .map(|rest| (rest, "` is not computed: "))
        });
    let (rest, unavailable) = rest?;
    if rest.ends_with("` is being compiled") {
        return Some(None);
    }
    rest.split_once(unavailable).map(|(_, reason)| Some(reason))
}

/// The backend of an analysis that can't build macro libraries, such as a
/// language server with no macro server. A call that needs a library stays
/// unexpanded, a `const` that needs one stays as written, and each says why.
/// Built-in macros and templates still expand.
#[derive(Clone)]
pub struct UnavailableMacroBackend {
    reason: String,
}

impl UnavailableMacroBackend {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl MacroBackend for UnavailableMacroBackend {
    fn prepare(
        &mut self,
        request: ClosureLibraryRequest<'_>,
    ) -> Result<Vec<SyntaxId>, Vec<Diagnostic>> {
        let entries = entry_meta(request.program, &request.entries);
        Err(entries
            .first()
            .map(|(_, _, entry_name, name, _)| {
                unavailable_diagnostic(name, entry_name.starts_with("const#"), &self.reason)
            })
            .into_iter()
            .collect())
    }

    fn call(&mut self, _call: &CompiledCall<'_>) -> Option<Result<(Syntax, u64), String>> {
        Some(Err(self.reason.clone()))
    }

    fn call_constant(&mut self, _call: &ConstantCall<'_>) -> Option<Result<(Syntax, u64), String>> {
        Some(Err(self.reason.clone()))
    }

    fn retry(&self) -> Option<Box<dyn MacroBackend>> {
        Some(Box::new(self.clone()))
    }
}

/// How a backend gets a library its caches don't have.
#[derive(Clone)]
enum BuildMode {
    /// Builds it, as a command does.
    Build,
    /// Never builds: uses the newest library recorded for the same macro or
    /// package, or leaves the macro unexpanded, and notes that a build is
    /// needed.
    Analysis(LibraryRecord),
    /// Builds it and records the result, for the analysis that published
    /// `version`, unless a newer analysis no longer wants it.
    Background { record: LibraryRecord, version: u64 },
}

/// Builds macro libraries and runs macro calls in a macro server.
///
/// Macro libraries run in the compiler's own process tree, so they are always
/// built for the host, with the host's C compiler, whatever `--target`,
/// `--linker`, `-L` and `-l` say about the program being built.
pub struct CompiledMacroBackend {
    config: MacroBuildConfig,
    client: MacroClient,
    entries: HashMap<EntryId, (LibraryHandle, String)>,
    temp_dir: PathBuf,
    next_library_id: usize,
    stats: SharedStats,
    report_stats: bool,
    packages: SharedPackages,
    /// Package names whose package libraries this backend loaded or built.
    prepared_packages: HashSet<String>,
    /// Package names whose package libraries failed to build. Each macro
    /// that needs one fails without reporting its errors again.
    failed_packages: HashSet<String>,
    /// Whether the pre-expansion phase ran, so closure libraries can rely on
    /// their dependencies' macro-mode objects.
    packages_prepared: bool,
    /// Whether this backend expands a dependency for its package library,
    /// which keeps its closure libraries out of the dependency's directory.
    dependency_build: bool,
    mode: BuildMode,
    /// Whether an analysis had no current library for some macro or package.
    missing: bool,
    /// The libraries this analysis lacked, by cache name and fingerprint.
    wanted: HashSet<(String, cache::Fingerprint)>,
    /// Whether a background build built a library or recorded a failure.
    changed: bool,
    /// Whether a background build skipped a library a newer analysis no
    /// longer wants.
    skipped: bool,
    /// The cache name and fingerprint of the closure library being built.
    building: Option<(String, cache::Fingerprint)>,
    /// The binding types of each library loaded and each code check, by
    /// cache name, so a newer library of the same name replaces them.
    binding_types: HashMap<String, Arc<Vec<BindingType>>>,
}

impl CompiledMacroBackend {
    pub fn new(config: MacroBuildConfig) -> Result<Self, String> {
        Self::with_shared(config, Arc::default(), Arc::default(), true)
    }

    fn with_shared(
        config: MacroBuildConfig,
        stats: SharedStats,
        packages: SharedPackages,
        report_stats: bool,
    ) -> Result<Self, String> {
        let client = MacroClient::with_binary(config.server.clone());
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        // Backends made in the same clock tick still get their own directory.
        static BACKENDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let backend = BACKENDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let temp_dir = std::env::temp_dir().join(format!(
            "staple-macro-libs-{}-{nonce}-{backend}",
            std::process::id()
        ));
        std::fs::create_dir_all(&temp_dir).map_err(|error| {
            format!(
                "could not create temporary macro library directory `{}`: {error}",
                temp_dir.display()
            )
        })?;
        Ok(Self {
            config,
            client,
            entries: HashMap::new(),
            temp_dir,
            next_library_id: 0,
            stats,
            report_stats,
            packages,
            prepared_packages: HashSet::new(),
            failed_packages: HashSet::new(),
            packages_prepared: false,
            dependency_build: !report_stats,
            mode: BuildMode::Build,
            missing: false,
            wanted: HashSet::new(),
            changed: false,
            skipped: false,
            building: None,
            binding_types: HashMap::new(),
        })
    }

    /// A backend for a language server's analyses, which never builds a
    /// library. It is kept from one analysis to the next, with its server.
    pub fn for_analysis(config: MacroBuildConfig, record: LibraryRecord) -> Result<Self, String> {
        let mut backend = Self::new(config)?;
        backend.mode = BuildMode::Analysis(record);
        Ok(backend)
    }

    /// A backend that builds, in the background, what the analysis that
    /// published `version` was missing, and records the results for later
    /// analyses. It skips a library that a newer analysis no longer wants.
    pub fn for_background(
        config: MacroBuildConfig,
        record: LibraryRecord,
        version: u64,
    ) -> Result<Self, String> {
        let mut backend = Self::new(config)?;
        backend.mode = BuildMode::Background { record, version };
        Ok(backend)
    }

    /// Ends an analysis: publishes the libraries it lacked, which makes
    /// background builds of any others stale. Returns the analysis's version
    /// for a background build if it lacked any.
    pub fn finish_analysis(&mut self) -> Option<u64> {
        let BuildMode::Analysis(record) = &self.mode else {
            return None;
        };
        let mut recorded = record
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        recorded.version += 1;
        recorded.wanted = std::mem::take(&mut self.wanted);
        let version = recorded.version;
        drop(recorded);
        std::mem::take(&mut self.missing).then_some(version)
    }

    /// Whether a background build built a library or recorded a failure, so
    /// an analysis would now see something new.
    pub fn changed(&self) -> bool {
        self.changed
    }

    /// Whether a background build skipped a library a newer analysis no
    /// longer wants.
    pub fn skipped(&self) -> bool {
        self.skipped
    }

    /// Restarts the macro server before a load once it has loaded `limit`
    /// libraries.
    pub fn set_load_limit(&mut self, limit: Option<usize>) {
        self.client.set_load_limit(limit);
    }

    /// How many times the macro server has been started.
    pub fn server_starts(&self) -> usize {
        self.client.timings().starts.len()
    }

    fn record(&self) -> Option<&LibraryRecord> {
        match &self.mode {
            BuildMode::Build => None,
            BuildMode::Analysis(record) | BuildMode::Background { record, .. } => Some(record),
        }
    }

    /// Whether a background build of `name` at `fingerprint` is stale: an
    /// analysis newer than the build's own has published what it lacks, and
    /// this isn't among it.
    fn stale(&self, name: &str, fingerprint: cache::Fingerprint) -> bool {
        let BuildMode::Background { record, version } = &self.mode else {
            return false;
        };
        let recorded = record
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        recorded.version != *version && !recorded.wanted.contains(&(name.to_owned(), fingerprint))
    }

    /// Notes, in an analysis, that `name` at `fingerprint` has no library.
    fn want(&mut self, name: &str, fingerprint: cache::Fingerprint) {
        self.missing = true;
        self.wanted.insert((name.to_owned(), fingerprint));
    }

    /// Notes `path` as the newest library for `name`.
    fn note_library(&self, name: &str, path: &Path) {
        if let Some(record) = self.record() {
            let mut recorded = record
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            recorded.newest.insert(name.to_owned(), path.to_path_buf());
        }
    }

    /// Notes `path` as current for closure library `name` while its closure's
    /// source hashes to `inputs`.
    fn note_unchanged(&self, name: &str, inputs: u64, path: &Path) {
        if let Some(record) = self.record() {
            let mut recorded = record
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            recorded
                .unchanged
                .insert((name.to_owned(), inputs), path.to_path_buf());
        }
    }

    fn newest_library(&self, name: &str) -> Option<PathBuf> {
        let record = self.record()?;
        let recorded = record
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        recorded
            .newest
            .get(name)
            .filter(|path| path.is_file())
            .cloned()
    }

    /// Records that building `name` at `fingerprint` failed, in a background
    /// build.
    fn record_failure(
        &mut self,
        program: &Program,
        name: String,
        fingerprint: cache::Fingerprint,
        diagnostics: &[Diagnostic],
    ) {
        // A stale build may fail for want of what was skipped as stale.
        if self.stale(&name, fingerprint) {
            return;
        }
        let BuildMode::Background { record, .. } = &self.mode else {
            return;
        };
        let failure = RecordedFailure {
            sources: diagnostic_sources(program, diagnostics),
            diagnostics: diagnostics.to_vec(),
        };
        record
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .failures
            .insert((name, fingerprint), failure);
        self.changed = true;
    }

    /// The diagnostics of a failed build of `name` at `fingerprint`, in an
    /// analysis. If the files they point into have changed since, the build
    /// is needed again to place them.
    fn recorded_failure(
        &mut self,
        program: &Program,
        name: &str,
        fingerprint: cache::Fingerprint,
    ) -> Option<Vec<Diagnostic>> {
        let BuildMode::Analysis(record) = &self.mode else {
            return None;
        };
        let recorded = record
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let failure = recorded.failures.get(&(name.to_owned(), fingerprint))?;
        let diagnostics = failure.diagnostics.clone();
        let moved = failure.sources != diagnostic_sources(program, &diagnostics);
        drop(recorded);
        if moved {
            self.want(name, fingerprint);
        }
        Some(diagnostics)
    }

    /// An analysis's package library when no cache has the current one: the
    /// newest recorded for the package, if any. Without one, the package's
    /// macros wait for their own libraries.
    fn analysis_package(
        &mut self,
        program: &Program,
        name: String,
        fingerprint: cache::Fingerprint,
    ) -> Result<(), Vec<Diagnostic>> {
        if let Some(diagnostics) = self.recorded_failure(program, &name, fingerprint) {
            self.failed_packages.insert(name);
            return Err(diagnostics);
        }
        self.want(&name, fingerprint);
        if let Some(library_path) = self.newest_library(&name) {
            let loaded = LibraryManifest::read_beside(&library_path).is_ok_and(|manifest| {
                self.load_manifest(program, &library_path, &manifest)
                    .is_ok()
            });
            if loaded {
                self.prepared_packages.insert(name);
            }
        }
        Ok(())
    }

    /// An analysis's closure library when no cache has the current one: the
    /// newest recorded for the same macro overload, if it still resolves.
    fn analysis_closure(
        &mut self,
        request: &ClosureLibraryRequest<'_>,
        name: &str,
        fingerprint: cache::Fingerprint,
        macro_name: &str,
        constant: bool,
    ) -> Result<Vec<SyntaxId>, Vec<Diagnostic>> {
        if let Some(diagnostics) = self.recorded_failure(request.program, name, fingerprint) {
            return Err(diagnostics);
        }
        self.want(name, fingerprint);
        if let Some(library_path) = self.newest_library(name) {
            let loaded = LibraryManifest::read_beside(&library_path).is_ok_and(|manifest| {
                self.load_manifest(request.program, &library_path, &manifest)
                    .is_ok()
            });
            if loaded {
                return Ok(request.entries.iter().map(|(_, id, _)| *id).collect());
            }
        }
        Err(vec![pending_diagnostic(macro_name, constant)])
    }

    /// A backend for expanding one dependency package, sharing the invocation's
    /// stats and prepared objects with the backend that started it.
    fn for_dependency(&self) -> Result<Self, String> {
        Self::with_shared(
            self.config.clone(),
            self.stats.clone(),
            self.packages.clone(),
            false,
        )
    }

    /// Loads the package library at `library_path` against `program` and
    /// registers its macros.
    fn load_manifest(
        &mut self,
        program: &Program,
        library_path: &Path,
        manifest: &LibraryManifest,
    ) -> Result<(), Vec<Diagnostic>> {
        let loaded = manifest
            .resolve(program, library_path)
            .map_err(|message| vec![Diagnostic::new(Span::Compiler, message)])?;
        let handle = self.client.load(library_path, loaded.client_templates());
        for (declaration, shim) in loaded.entries {
            self.entries.insert(declaration, (handle, shim));
        }
        self.load_binding_types(library_path);
        Ok(())
    }

    /// Notes the binding types written beside `library_path`, if any.
    fn load_binding_types(&mut self, library_path: &Path) {
        let types = std::fs::read_to_string(binding_types_path(library_path))
            .map(|text| BindingType::read(&text))
            .unwrap_or_default();
        self.binding_types
            .insert(cache_name_of(library_path), Arc::new(types));
    }

    /// Writes `types` beside `library_path` and notes them.
    fn store_binding_types(&mut self, library_path: &Path, types: Vec<BindingType>) {
        // Without the file, a later load shows no inferred types in hovers.
        let _ = cache::replace_file(
            &binding_types_path(library_path),
            BindingType::write(&types).as_bytes(),
        );
        self.binding_types
            .insert(cache_name_of(library_path), Arc::new(types));
    }

    /// The macro-mode object and package library of `package`, building and
    /// caching them if no read directory has both.
    fn prepare_package(
        &mut self,
        program: &Program,
        package: PackageId,
        write_own_directory: bool,
    ) -> Result<(), Vec<Diagnostic>> {
        let Some(graph) = program.package_graph() else {
            return Ok(());
        };
        let info = graph.package(package);
        let name = info.name.clone();
        if self.prepared_packages.contains(&name) {
            return Ok(());
        }
        if self.failed_packages.contains(&name) {
            return Err(Vec::new());
        }
        let fingerprint = self.package_fingerprint(program, package)?;
        let triple = cache::target_triple(None);
        let placement = macro_placement(
            program,
            package,
            &triple,
            write_own_directory,
            self.config.cache.as_deref(),
        );
        let extension = super::shared_library_extension();
        // Another thread building the same library finishes first; this one
        // then finds it in the cache. An analysis builds nothing, so it
        // doesn't wait.
        let lock = super::build_lock(&format!("{name}-{fingerprint}"));
        let _building = (!matches!(self.mode, BuildMode::Analysis(_)))
            .then(|| lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
        let mut cached =
            self.load_cached_package(program, &name, fingerprint, &placement, extension);
        if cached == CachedLibrary::Loaded {
            return Ok(());
        }

        if matches!(self.mode, BuildMode::Analysis(_)) {
            return self.analysis_package(program, name, fingerprint);
        }
        if self.stale(&name, fingerprint) {
            self.skipped = true;
            return Err(Vec::new());
        }
        let standard_library = program
            .standard_library_syntax()
            .and_then(|module| program.package_of(module));
        // Nor does another process build it at the same time.
        let _lock_file = cache::lock_build(&placement, &name, fingerprint);
        if cached == CachedLibrary::Missing {
            cached = self.load_cached_package(program, &name, fingerprint, &placement, extension);
            if cached == CachedLibrary::Loaded {
                return Ok(());
            }
        }
        if self.config.announce_standard_library && standard_library == Some(package) {
            eprintln!("staple: building the standard library's macros; later builds reuse them");
        }
        let started = Instant::now();
        let build = match self.build_package(program, graph, package) {
            Ok(build) => build,
            Err(diagnostics) => {
                // Every macro whose code reaches a broken item reports it, so
                // the same diagnostic can come back once per macro.
                let mut unique = Vec::<Diagnostic>::new();
                for mut diagnostic in diagnostics {
                    diagnostic.message =
                        format!("while preparing package `{}`: {}", name, diagnostic.message);
                    if !unique.contains(&diagnostic) {
                        unique.push(diagnostic);
                    }
                }
                self.record_failure(program, name.clone(), fingerprint, &unique);
                self.failed_packages.insert(name);
                return Err(unique);
            }
        };
        let build_placement = if cached == CachedLibrary::Bad {
            Placement {
                read: Vec::new(),
                write: placement.write,
            }
        } else {
            placement
        };
        self.emit_package_library(
            program,
            package,
            &build,
            &build_placement,
            fingerprint,
            extension,
        )?;
        {
            let mut stats = self.stats.lock().expect("macro stats");
            stats.package_libraries.push(name.clone());
            stats.package_time += started.elapsed();
        }
        let built = self
            .packages
            .lock()
            .expect("macro package registry")
            .libraries
            .get(&name)
            .cloned();
        if let Some(library_path) = built {
            self.note_library(&name, &library_path);
        }
        self.changed = true;
        self.prepared_packages.insert(name);
        Ok(())
    }

    /// Loads the package library `name` from the cache, if it is there. One
    /// whose manifest doesn't read or resolve isn't trusted and is removed;
    /// the caller then builds a replacement.
    fn load_cached_package(
        &mut self,
        program: &Program,
        name: &str,
        fingerprint: cache::Fingerprint,
        placement: &Placement,
        extension: &str,
    ) -> CachedLibrary {
        let Some((library_path, object_path)) =
            find_cached_library(&placement.read, name, fingerprint, extension)
        else {
            return CachedLibrary::Missing;
        };
        // `load_manifest` fails before it loads anything, so a manifest
        // that doesn't read or doesn't resolve leaves nothing behind.
        let loaded = LibraryManifest::read_beside(&library_path).is_ok_and(|manifest| {
            self.load_manifest(program, &library_path, &manifest)
                .is_ok()
        });
        if !loaded {
            let _ = std::fs::remove_file(&library_path);
            let _ = std::fs::remove_file(library_path.with_extension("manifest"));
            let _ = std::fs::remove_file(&object_path);
            return CachedLibrary::Bad;
        }
        self.note_library(name, &library_path);
        let mut registry = self.packages.lock().expect("macro package registry");
        registry.objects.insert(name.to_owned(), object_path);
        registry.libraries.insert(name.to_owned(), library_path);
        drop(registry);
        self.prepared_packages.insert(name.to_owned());
        CachedLibrary::Loaded
    }

    /// Loads the closure library `name` from the cache, as
    /// [`Self::load_cached_package`] does a package library.
    fn load_cached_closure(
        &mut self,
        program: &Program,
        name: &str,
        fingerprint: cache::Fingerprint,
        placement: &Placement,
        extension: &str,
        inputs: Option<u64>,
    ) -> CachedLibrary {
        let Some(path) = find_cached_closure_library(&placement.read, name, fingerprint, extension)
        else {
            return CachedLibrary::Missing;
        };
        let loaded = LibraryManifest::read_beside(&path)
            .is_ok_and(|manifest| self.load_manifest(program, &path, &manifest).is_ok());
        if !loaded {
            let _ = std::fs::remove_file(&path);
            let _ = std::fs::remove_file(path.with_extension("manifest"));
            return CachedLibrary::Bad;
        }
        self.note_library(name, &path);
        if let Some(inputs) = inputs {
            self.note_unchanged(name, inputs, &path);
        }
        CachedLibrary::Loaded
    }

    fn build_package(
        &mut self,
        program: &Program,
        graph: &PackageGraph,
        package: PackageId,
    ) -> Result<PackageLibraryBuild, Vec<Diagnostic>> {
        let info = graph.package(package);
        let features = program
            .active_features()
            .get(&package)
            .map(|features| features.iter().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        let mut loader = crate::ProgramLoader::new()
            .with_package_graph(
                staple_project::load_package_graph(&info.manifest)
                    .map_err(|message| vec![Diagnostic::new(Span::Compiler, message)])?,
            )
            .with_feature_selection(FeatureSelection {
                features,
                all_features: false,
                no_default_features: true,
            });
        if let Some(root) = standard_library_root(program) {
            loader = loader.with_standard_library_root(root);
        }
        let dependency_program = loader
            .load_package_graph()
            .map_err(|message| vec![Diagnostic::new(Span::Compiler, message)])?;
        let dependency_package = dependency_program
            .package_of(dependency_program.entry())
            .ok_or_else(|| {
                vec![Diagnostic::new(
                    Span::Compiler,
                    format!("internal error: package `{}` has no root module", info.name),
                )]
            })?;
        let nested = self
            .for_dependency()
            .map_err(|message| vec![Diagnostic::new(Span::Compiler, message)])?;
        crate::with_macro_backend(Box::new(nested), || {
            prepare_package_library(dependency_program, dependency_package)
        })
    }

    fn emit_package_library(
        &mut self,
        program: &Program,
        package: PackageId,
        build: &PackageLibraryBuild,
        placement: &Placement,
        fingerprint: cache::Fingerprint,
        extension: &str,
    ) -> Result<(), Vec<Diagnostic>> {
        let info = program
            .package_graph()
            .map(|graph| graph.package(package))
            .ok_or_else(|| {
                vec![Diagnostic::new(
                    Span::Compiler,
                    "internal error: a package library needs a package graph",
                )]
            })?;
        let name = info.name.clone();
        // The build lowered its own package graph, whose ids need not match
        // the outer program's.
        let built_package = build
            .expanded
            .package_of(build.expanded.entry())
            .unwrap_or(package);

        let effects: Vec<MacroEffectEntry<'_>> = build
            .macros
            .iter()
            .map(|macros| MacroEffectEntry {
                macro_name: &macros.name,
                entry_symbol: &macros.entry_symbol,
                span: macros.span.clone(),
                constant: false,
            })
            .collect();
        let effect_diagnostics = build.lowered.check_macro_effects(&effects);
        if !effect_diagnostics.is_empty() {
            return Err(effect_diagnostics);
        }

        let context = inkwell::context::Context::create();
        let generator = CodeGenerator::new(&context);
        let object_name = format!("{name}-macro");
        let object_path = cache::ensure_object(placement, &object_name, fingerprint, &mut |path| {
            generator
                .emit_unit_object(
                    &build.lowered,
                    &EmissionUnit::packages([built_package])
                        .with_optimization(PACKAGE_OPTIMIZATION)
                        .with_constant_switch(true),
                    path,
                    None,
                )
                .map_err(super::format_diagnostics)
        })
        .map_err(|message| vec![Diagnostic::new(Span::Compiler, message)])?;
        self.packages
            .lock()
            .expect("macro package registry")
            .objects
            .insert(name.clone(), object_path.clone());

        let dependency_objects = self.dependency_objects(program, package)?;
        let runtime = self.runtime_object(&generator, placement)?;
        let manifest_entries = build
            .macros
            .iter()
            .enumerate()
            .map(|(index, macros)| {
                (
                    macros.module,
                    macros.declaration,
                    format!("__staple_entry.{index}"),
                )
            })
            .collect::<Vec<_>>();
        let manifest = build_manifest(&build.expanded, &manifest_entries, &build.templates)
            .map_err(|message| vec![Diagnostic::new(Span::Compiler, message)])?;
        let spec = LibrarySpec {
            entries: build
                .macros
                .iter()
                .map(|macros| macros.entry_symbol.clone())
                .collect(),
            host_symbols: intrinsics::host_symbols(),
            trap_exit: true,
            checked_entries: Vec::new(),
        };
        let shim_path = self
            .temp_dir
            .join(format!("package-{}-{}.o", self.next_library_id, name));
        self.next_library_id += 1;
        generator.emit_unit_object(
            &build.lowered,
            &EmissionUnit::packages([]).with_library(spec),
            &shim_path,
            None,
        )?;

        let mut objects = vec![object_path];
        objects.extend(dependency_objects);
        objects.push(shim_path);
        objects.push(runtime);
        let library_path =
            cache::ensure_library(placement, &name, fingerprint, extension, &mut |path| {
                super::link_host_shared_library(&objects, path)?;
                manifest.write_beside(path)
            })
            .map_err(|message| vec![Diagnostic::new(Span::Compiler, message)])?;
        // Written before the library is loaded, which reads them.
        let _ = cache::replace_file(
            &binding_types_path(&library_path),
            BindingType::write(&build.binding_types).as_bytes(),
        );
        let manifest = LibraryManifest::read_beside(&library_path)
            .map_err(|message| vec![Diagnostic::new(Span::Compiler, message)])?;
        self.packages
            .lock()
            .expect("macro package registry")
            .libraries
            .insert(name.clone(), library_path.clone());
        self.load_manifest(program, &library_path, &manifest)?;
        Ok(())
    }

    /// The macro-mode objects of every package `package` depends on.
    fn dependency_objects(
        &self,
        program: &Program,
        package: PackageId,
    ) -> Result<Vec<PathBuf>, Vec<Diagnostic>> {
        self.package_objects(program, Some(package))
    }

    /// The macro-mode objects of `package`'s dependencies, or of every
    /// package for a program outside any package.
    fn package_objects(
        &self,
        program: &Program,
        package: Option<PackageId>,
    ) -> Result<Vec<PathBuf>, Vec<Diagnostic>> {
        let Some(graph) = program.package_graph() else {
            return Ok(Vec::new());
        };
        let registry = self.packages.lock().expect("macro package registry");
        let mut objects = Vec::new();
        for dependency in dependency_order(graph, package) {
            if Some(dependency) == package {
                continue;
            }
            let name = &graph.package(dependency).name;
            let object = registry.objects.get(name).cloned().ok_or_else(|| {
                let user = package.map_or_else(
                    || "the program".to_owned(),
                    |package| format!("package `{}`", graph.package(package).name),
                );
                vec![Diagnostic::new(
                    Span::Compiler,
                    format!(
                        "internal error: {user} needs `{name}`'s macro-mode object, which was not built"
                    ),
                )]
            })?;
            objects.push(object);
        }
        Ok(objects)
    }

    fn package_fingerprint(
        &self,
        program: &Program,
        package: PackageId,
    ) -> Result<cache::Fingerprint, Vec<Diagnostic>> {
        let Some(graph) = program.package_graph() else {
            return Err(vec![Diagnostic::new(
                Span::Compiler,
                "internal error: a macro-mode object needs a package graph",
            )]);
        };
        let name = graph.package(package).name.clone();
        if let Some(fingerprint) = self
            .packages
            .lock()
            .expect("macro package registry")
            .fingerprints
            .get(&name)
            .copied()
        {
            return Ok(fingerprint);
        }
        let fingerprints = package_macro_fingerprints(
            graph,
            program.active_features(),
            self.config.identity,
            program.edited_sources(),
        )
        .map_err(|message| vec![Diagnostic::new(Span::Compiler, message)])?;
        let mut registry = self.packages.lock().expect("macro package registry");
        for (id, fingerprint) in &fingerprints {
            registry
                .fingerprints
                .insert(graph.package(*id).name.clone(), *fingerprint);
        }
        registry.fingerprints.get(&name).copied().ok_or_else(|| {
            vec![Diagnostic::new(
                Span::Compiler,
                format!("internal error: package `{name}` has no macro-mode fingerprint"),
            )]
        })
    }

    fn runtime_object(
        &self,
        generator: &CodeGenerator<'_>,
        placement: &Placement,
    ) -> Result<PathBuf, Vec<Diagnostic>> {
        let triple = cache::target_triple(None);
        let fingerprint = cache::runtime_fingerprint(self.config.identity, &triple);
        cache::ensure_object(placement, "runtime", fingerprint, &mut |path| {
            generator
                .emit_runtime_object(path, None)
                .map_err(super::format_diagnostics)
        })
        .map_err(|message| vec![Diagnostic::new(Span::Compiler, message)])
    }

    /// Copies the package's macro-mode object and library into its own macro
    /// directory, where a later build looks for a prebuilt library. A build
    /// that came from the user cache still installs its result.
    fn install_package_library(
        &mut self,
        program: &Program,
        package: PackageId,
    ) -> Result<(), Vec<Diagnostic>> {
        let Some(graph) = program.package_graph() else {
            return Ok(());
        };
        let name = graph.package(package).name.clone();
        let fingerprint = self.package_fingerprint(program, package)?;
        let triple = cache::target_triple(None);
        let own = package_macro_directory(program, graph, package, &triple);
        let extension = super::shared_library_extension();
        let (library, object) = {
            let registry = self.packages.lock().expect("macro package registry");
            let library = registry.libraries.get(&name).cloned();
            let object = registry.objects.get(&name).cloned();
            (library, object)
        };
        let Some(library) = library else {
            return Err(vec![Diagnostic::new(
                Span::Compiler,
                format!("internal error: package `{name}` has no macro library to install"),
            )]);
        };
        let Some(object) = object else {
            return Err(vec![Diagnostic::new(
                Span::Compiler,
                format!("internal error: package `{name}` has no macro-mode object to install"),
            )]);
        };
        if library.parent() == Some(own.as_path()) && object.parent() == Some(own.as_path()) {
            return Ok(());
        }
        let placement = Placement {
            read: vec![own.clone()],
            write: vec![Destination {
                directory: own.clone(),
                prune: true,
            }],
        };
        let object_name = format!("{name}-macro");
        let installed_object =
            cache::ensure_object(&placement, &object_name, fingerprint, &mut |path| {
                std::fs::copy(&object, path)
                    .map(|_| ())
                    .map_err(|error| format!("could not copy `{}`: {error}", object.display()))
            })
            .map_err(|message| vec![Diagnostic::new(Span::Compiler, message)])?;
        let installed_library =
            cache::ensure_library(&placement, &name, fingerprint, extension, &mut |path| {
                std::fs::copy(&library, path)
                    .map_err(|error| format!("could not copy `{}`: {error}", library.display()))?;
                std::fs::copy(
                    library.with_extension("manifest"),
                    path.with_extension("manifest"),
                )
                .map(|_| ())
                .map_err(|error| {
                    format!(
                        "could not copy `{}`: {error}",
                        library.with_extension("manifest").display()
                    )
                })
            })
            .map_err(|message| vec![Diagnostic::new(Span::Compiler, message)])?;
        let mut registry = self.packages.lock().expect("macro package registry");
        registry.objects.insert(name.clone(), installed_object);
        registry.libraries.insert(name, installed_library);
        Ok(())
    }

    fn prepare_dependencies(&mut self, program: &Program) -> Result<(), Vec<Diagnostic>> {
        let Some(graph) = program.package_graph() else {
            return Ok(());
        };
        let root = program.package_of(program.entry());
        for package in dependency_order(graph, root) {
            if Some(package) == root {
                continue;
            }
            self.prepare_package(program, package, false)?;
        }
        self.packages_prepared = true;
        Ok(())
    }
}

impl Drop for CompiledMacroBackend {
    fn drop(&mut self) {
        self.client.shutdown();
        let _ = std::fs::remove_dir_all(&self.temp_dir);
        if self.report_stats && std::env::var_os("STAPLE_MACRO_STATS").is_some() {
            let stats = self.stats.lock().expect("macro stats");
            eprintln!(
                "staple macro stats: {} closure libraries built in {:.3}s, {} package libraries in {:.3}s",
                stats.closure_libraries.len(),
                stats.closure_time.as_secs_f64(),
                stats.package_libraries.len(),
                stats.package_time.as_secs_f64()
            );
            for (index, names) in stats.closure_libraries.iter().enumerate() {
                eprintln!("  lib #{index}: {}", names.join(", "));
                if let Some(steps) = stats.closure_steps.get(index) {
                    let steps = steps
                        .iter()
                        .map(|(step, time)| format!("{step} {:.3}s", time.as_secs_f64()))
                        .collect::<Vec<_>>();
                    eprintln!("    steps: {}", steps.join(", "));
                }
            }
            for (index, name) in stats.package_libraries.iter().enumerate() {
                eprintln!("  package #{index}: {name}");
            }
            if stats.code_checks > 0 {
                eprintln!(
                    "  code checks: {} in {:.3}s",
                    stats.code_checks,
                    stats.code_check_time.as_secs_f64()
                );
            }
            let timings = self.client.timings();
            let mean = |times: &[Duration]| {
                times.iter().sum::<Duration>().as_secs_f64() * 1e3 / times.len().max(1) as f64
            };
            eprintln!(
                "  server: {} starts, {:.1}ms each; {} library loads, {:.1}ms each; {} reused",
                timings.starts.len(),
                mean(&timings.starts),
                timings.loads.len(),
                mean(&timings.loads),
                timings.reuses
            );
            for (name, (count, time)) in &stats.calls {
                eprintln!(
                    "  calls: {name} {count} in {:.3}ms, {:.1}us each",
                    time.as_secs_f64() * 1e3,
                    time.as_secs_f64() * 1e6 / f64::from(*count)
                );
            }
        }
    }
}

impl MacroBackend for CompiledMacroBackend {
    fn begin(&mut self, program: &Program) -> Result<(), Vec<Diagnostic>> {
        if matches!(self.mode, BuildMode::Analysis(_)) {
            // Each analysis numbers its modules and syntax anew, and the
            // sources may have changed, so nothing found for the last one
            // carries over. The server keeps what it has loaded.
            self.entries.clear();
            self.client.clear_libraries();
            self.prepared_packages.clear();
            self.failed_packages.clear();
            self.packages = Arc::default();
            self.missing = false;
            self.wanted.clear();
        }
        self.prepare_dependencies(program)
    }

    fn available(&self, overload: &OverloadId) -> bool {
        self.entries
            .contains_key(&EntryId::Overload(overload.clone()))
    }

    fn prebuild(&mut self, program: &Program) -> Result<(), Vec<Diagnostic>> {
        let Some(graph) = program.package_graph() else {
            return Ok(());
        };
        let package = graph.root;
        self.prepare_dependencies(program)?;
        self.prepare_package(program, package, true)?;
        self.install_package_library(program, package)
    }

    fn call_constant(&mut self, call: &ConstantCall<'_>) -> Option<Result<(Syntax, u64), String>> {
        let (handle, shim) = self.entries.get(&EntryId::Constant(call.binding))?.clone();
        let context = CallContext {
            definition_module: call.module,
            next_mark: call.next_mark,
            call_site: call.call_site.clone(),
            identifier_mark: None,
        };
        let started = Instant::now();
        let subject = format!("constant `{}`", call.name);
        let result = self
            .client
            .call(handle, &shim, &subject, context, Vec::new());
        let mut stats = self.stats.lock().expect("macro stats");
        let entry = stats
            .calls
            .entry(format!("const {}", call.name))
            .or_default();
        entry.0 += 1;
        entry.1 += started.elapsed();
        Some(result)
    }

    fn call(&mut self, call: &CompiledCall<'_>) -> Option<Result<(Syntax, u64), String>> {
        let (handle, shim) = self
            .entries
            .get(&EntryId::Overload(call.overload.clone()))?
            .clone();
        let context = CallContext {
            definition_module: call.definition_module,
            next_mark: call.next_mark,
            call_site: call.call_site.clone(),
            identifier_mark: None,
        };
        let started = Instant::now();
        let subject = format!("macro `{}`", call.declaration.name);
        let result = self
            .client
            .call(handle, &shim, &subject, context, call.arguments.clone());
        let mut stats = self.stats.lock().expect("macro stats");
        let entry = stats
            .calls
            .entry(call.declaration.name.clone())
            .or_default();
        entry.0 += 1;
        entry.1 += started.elapsed();
        Some(result)
    }

    fn prepare_unchanged(
        &mut self,
        program: &Program,
        entry: &(crate::ModuleId, SyntaxId, String),
        inputs: &mut dyn FnMut() -> u64,
    ) -> Option<Vec<SyntaxId>> {
        // A build needs the exact library; an analysis may use one built
        // from the same source.
        let BuildMode::Analysis(record) = &self.mode else {
            return None;
        };
        let entries = std::slice::from_ref(entry);
        let name = closure_artifact_name(program, &entry_meta(program, entries));
        let inputs = inputs();
        let library_path = record
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .unchanged
            .get(&(name.clone(), inputs))
            .filter(|path| path.is_file())
            .cloned()?;
        let manifest = LibraryManifest::read_beside(&library_path).ok()?;
        self.load_manifest(program, &library_path, &manifest).ok()?;
        self.note_library(&name, &library_path);
        Some(vec![entry.1])
    }

    fn check(
        &mut self,
        request: CodeCheckRequest<'_>,
    ) -> Option<Result<CodeCheck, Vec<Diagnostic>>> {
        Some(self.check_code(request))
    }

    fn binding_types(&self) -> Vec<BindingType> {
        self.binding_types
            .values()
            .flat_map(|types| types.iter().cloned())
            .collect()
    }

    fn prepare(
        &mut self,
        request: ClosureLibraryRequest<'_>,
    ) -> Result<Vec<SyntaxId>, Vec<Diagnostic>> {
        let program = request.program;
        let result = self.prepare_closure(request);
        if let Some((name, fingerprint)) = self.building.take() {
            match &result {
                Ok(_) => self.changed = true,
                Err(diagnostics) => self.record_failure(program, name, fingerprint, diagnostics),
            }
        }
        result
    }
}

impl CompiledMacroBackend {
    /// The packages whose fingerprints stand in for their items in a closure
    /// library of `package`: its dependencies, and the standard library for
    /// itself and for a program outside any package. Returns each one's name
    /// and fingerprint, and the source roots they cover.
    #[allow(clippy::type_complexity)]
    fn covering_packages(
        &mut self,
        program: &Program,
        package: Option<PackageId>,
    ) -> Result<(Vec<(String, cache::Fingerprint)>, Vec<PathBuf>), Vec<Diagnostic>> {
        let mut covered_roots = Vec::new();
        let mut dep_fingerprints = Vec::new();
        if let Some(graph) = program.package_graph() {
            let standard_library = program
                .standard_library_syntax()
                .and_then(|module| program.package_of(module));
            let covering = match package {
                Some(pkg) => dependency_order(graph, Some(pkg))
                    .into_iter()
                    .filter(|dep| *dep != pkg || Some(pkg) == standard_library)
                    .collect(),
                None => standard_library.into_iter().collect::<Vec<_>>(),
            };
            for dep in covering {
                dep_fingerprints.push((
                    graph.package(dep).name.clone(),
                    self.package_fingerprint(program, dep)?,
                ));
                covered_roots.push(graph.package(dep).source_root().to_path_buf());
            }
        }
        Ok((dep_fingerprints, covered_roots))
    }

    /// Checks the code in `request`, or finds the mark an earlier passing
    /// check of the same code left in the cache. A pass leaves that mark; a
    /// failure is recorded as a failed library build is.
    fn check_code(&mut self, request: CodeCheckRequest<'_>) -> Result<CodeCheck, Vec<Diagnostic>> {
        let program = request.program;
        let package = program.package_of(request.module);
        let triple = cache::target_triple(None);
        let (dep_fingerprints, covered_roots) = self.covering_packages(program, package)?;
        let entry_meta = vec![(
            request.module,
            SyntaxId(0),
            CODE_CHECK_ENTRY.to_owned(),
            CODE_CHECK_ENTRY.to_owned(),
            Span::Compiler,
        )];
        let fingerprint = closure_library_fingerprint(
            program,
            &request.check_program,
            &entry_meta,
            &dep_fingerprints,
            &covered_roots,
            &triple,
            CODE_CHECK_ENTRY,
            self.config.identity,
        );
        let name = code_check_name(program, package);
        let placement = closure_placement(
            program,
            package,
            &triple,
            self.dependency_build,
            self.config.cache.as_deref(),
        );
        let lock = super::build_lock(&format!("{name}-{fingerprint}"));
        let _checking = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mark = format!("{name}-{fingerprint}.{CODE_CHECK_EXTENSION}");
        if let Some(found) = placement
            .read
            .iter()
            .map(|directory| directory.join(&mark))
            .find(|path| path.is_file())
        {
            cache::mark_used(&found);
            let types = std::fs::read_to_string(&found)
                .map(|text| BindingType::read(&text))
                .unwrap_or_default();
            self.binding_types.insert(name, Arc::new(types));
            return Ok(CodeCheck::Cached);
        }
        if matches!(self.mode, BuildMode::Analysis(_)) {
            if let Some(diagnostics) = self.recorded_failure(program, &name, fingerprint) {
                return Err(diagnostics);
            }
            self.want(&name, fingerprint);
            return Ok(CodeCheck::Pending);
        }
        if self.stale(&name, fingerprint) {
            self.skipped = true;
            return Ok(CodeCheck::Pending);
        }
        let started = Instant::now();
        let checked = NameResolver::pre_expanded(request.next_syntax_id)
            .resolve_program(request.check_program)
            .and_then(|resolved| TypeChecker::new().check(resolved));
        let typed = match checked {
            Ok(typed) => typed,
            Err(diagnostics) => {
                self.record_failure(program, name, fingerprint, &diagnostics);
                return Err(diagnostics);
            }
        };
        let types = compile_time_binding_types(&typed);
        let contents = BindingType::write(&types);
        if matches!(self.mode, BuildMode::Background { .. }) {
            self.changed = true;
        }
        // A pass that can't be recorded is checked again next time.
        let _ = cache::ensure_artifact(
            &placement,
            &name,
            fingerprint,
            CODE_CHECK_EXTENSION,
            &mut |temporary| {
                std::fs::write(temporary, contents.as_bytes())
                    .map_err(|error| format!("could not write `{}`: {error}", temporary.display()))
            },
        );
        self.binding_types.insert(name, Arc::new(types));
        let mut stats = self.stats.lock().expect("macro stats");
        stats.code_checks += 1;
        stats.code_check_time += started.elapsed();
        Ok(CodeCheck::Checked)
    }
}

/// What the cache held of a library.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CachedLibrary {
    Loaded,
    /// One that couldn't be trusted. It may be in a directory this process
    /// can't write, so its replacement isn't looked for there.
    Bad,
    Missing,
}

/// The file beside `library_path` that holds its binding types.
fn binding_types_path(library_path: &Path) -> PathBuf {
    library_path.with_extension(cache::BINDING_TYPES_EXTENSION)
}

/// The cache name of the library at `path`: its file name without the
/// fingerprint and extension.
fn cache_name_of(path: &Path) -> String {
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    match stem.rsplit_once('-') {
        Some((name, _fingerprint)) => name.to_owned(),
        None => stem,
    }
}

/// The entry name and optimization label a code check is fingerprinted with.
const CODE_CHECK_ENTRY: &str = "code-check";

/// The extension of the mark a passing code check leaves.
const CODE_CHECK_EXTENSION: &str = "checked";

/// The cache name of the code check of `package`'s compile-time code.
fn code_check_name(program: &Program, package: Option<PackageId>) -> String {
    let package_name = package.zip(program.package_graph()).map_or_else(
        || "program".to_owned(),
        |(package, graph)| graph.package(package).name.clone(),
    );
    format!("check-{}", sanitize_artifact_component(&package_name))
}

impl CompiledMacroBackend {
    /// Makes the closure library for `request` available, building it when
    /// the mode allows. A build sets `building` first, so its result can be
    /// recorded.
    fn prepare_closure(
        &mut self,
        request: ClosureLibraryRequest<'_>,
    ) -> Result<Vec<SyntaxId>, Vec<Diagnostic>> {
        let started = Instant::now();
        let entry_meta = entry_meta(request.program, &request.entries);
        let macro_names: Vec<String> = entry_meta
            .iter()
            .map(|(_, _, _, name, _)| name.clone())
            .collect();

        // Errors that aren't about the source are reported at the call.
        let internal = |message: String| vec![Diagnostic::new(Span::Compiler, message)];

        let package = request
            .program
            .package_of(manifest_entries_module(&entry_meta));
        let triple = cache::target_triple(None);
        let extension = super::shared_library_extension();
        let lib_name = closure_artifact_name(request.program, &entry_meta);
        let (dep_fingerprints, covered_roots) = self.covering_packages(request.program, package)?;
        let fingerprint = closure_library_fingerprint(
            request.program,
            &request.check_program,
            &entry_meta,
            &dep_fingerprints,
            &covered_roots,
            &triple,
            CLOSURE_OPTIMIZATION.name(),
            self.config.identity,
        );
        let placement = closure_placement(
            request.program,
            package,
            &triple,
            self.dependency_build,
            self.config.cache.as_deref(),
        );

        let lock = super::build_lock(&format!("{lib_name}-{fingerprint}"));
        let _building = (!matches!(self.mode, BuildMode::Analysis(_)))
            .then(|| lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
        let mut cached = self.load_cached_closure(
            request.program,
            &lib_name,
            fingerprint,
            &placement,
            extension,
            request.inputs,
        );
        if cached == CachedLibrary::Loaded {
            return Ok(request.entries.iter().map(|(_, id, _)| *id).collect());
        }

        if matches!(self.mode, BuildMode::Analysis(_)) {
            let constant = entry_meta
                .first()
                .is_some_and(|(_, _, entry_name, _, _)| entry_name.starts_with("const#"));
            return self.analysis_closure(
                &request,
                &lib_name,
                fingerprint,
                &macro_names[0],
                constant,
            );
        }
        if self.stale(&lib_name, fingerprint) {
            self.skipped = true;
            return Err(Vec::new());
        }
        let _lock_file = cache::lock_build(&placement, &lib_name, fingerprint);
        if cached == CachedLibrary::Missing {
            cached = self.load_cached_closure(
                request.program,
                &lib_name,
                fingerprint,
                &placement,
                extension,
                request.inputs,
            );
            if cached == CachedLibrary::Loaded {
                return Ok(request.entries.iter().map(|(_, id, _)| *id).collect());
            }
        }
        self.building = Some((lib_name.clone(), fingerprint));
        let mut steps = vec![("program", request.program_time)];
        let mut step_started = started;
        let mut step = |name: &'static str| {
            steps.push((name, step_started.elapsed()));
            step_started = Instant::now();
        };
        step("fingerprint");
        let resolved = NameResolver::pre_expanded(request.next_syntax_id)
            .resolve_program(request.check_program)?;
        step("resolve");
        let typed = TypeChecker::new().check(resolved)?;
        let binding_types = compile_time_binding_types(&typed);
        step("typecheck");
        // Once the packages' objects are built, the library owns only its own
        // package, or the modules outside every package, and links the rest.
        let linked_graph = request
            .program
            .package_graph()
            .filter(|_| self.packages_prepared);
        let mut lowerer = Lowerer::new().with_entry_roots(
            entry_meta
                .iter()
                .map(|(_, _, entry_name, _, _)| entry_name.as_str()),
        );
        let check_graph = typed.resolved().program().package_graph();
        if let (Some(graph), Some(check_graph)) = (linked_graph, check_graph) {
            let linked = dependency_order(graph, package)
                .into_iter()
                .filter(|dependency| Some(*dependency) != package)
                .map(|dependency| graph.package(dependency).name.as_str())
                .collect::<HashSet<_>>();
            lowerer = lowerer.with_linked_packages(
                (0..check_graph.packages.len())
                    .map(PackageId)
                    .filter(|id| linked.contains(check_graph.package(*id).name.as_str())),
            );
        }
        let lowered = lowerer.lower_owned(typed)?;
        step("lower");

        let mut entry_symbols = Vec::with_capacity(entry_meta.len());
        let mut manifest_entries = Vec::with_capacity(entry_meta.len());
        for (index, (module, decl_id, entry_name, macro_name, _)) in entry_meta.iter().enumerate() {
            let symbol = instance_symbol(&lowered, entry_name).ok_or_else(|| {
                internal(format!(
                    "internal error: missing lowered entry `{entry_name}` for macro `{macro_name}`"
                ))
            })?;
            entry_symbols.push(symbol);
            manifest_entries.push((*module, *decl_id, format!("__staple_entry.{index}")));
        }

        let effect_entries: Vec<MacroEffectEntry<'_>> = entry_meta
            .iter()
            .zip(&entry_symbols)
            .map(
                |((_, _, entry_name, macro_name, span), symbol)| MacroEffectEntry {
                    macro_name,
                    entry_symbol: symbol,
                    span: span.clone(),
                    constant: entry_name.starts_with("const#"),
                },
            )
            .collect();
        let effect_diagnostics = lowered.check_macro_effects(&effect_entries);
        if !effect_diagnostics.is_empty() {
            return Err(effect_diagnostics);
        }
        step("effects");

        let lib_id = self.next_library_id;
        self.next_library_id += 1;
        let obj_path = self.temp_dir.join(format!("closure-{lib_id}.o"));

        let spec = LibrarySpec {
            entries: entry_symbols,
            host_symbols: intrinsics::host_symbols(),
            trap_exit: true,
            // A constant's entry checks integer operators for overflow.
            checked_entries: entry_meta
                .iter()
                .enumerate()
                .filter(|(_, (_, _, entry_name, _, _))| entry_name.starts_with("const#"))
                .map(|(index, _)| index)
                .collect(),
        };
        let context = inkwell::context::Context::create();
        let generator = CodeGenerator::new(&context);
        let unit = match (linked_graph, package) {
            (Some(_), Some(pkg)) => EmissionUnit::packages([pkg]),
            (Some(_), None) => EmissionUnit::packages([]).with_unpackaged(true),
            (None, _) => EmissionUnit::whole_program(),
        }
        .with_library(spec)
        .with_optimization(CLOSURE_OPTIMIZATION);
        generator.emit_unit_object(&lowered, &unit, &obj_path, None)?;
        step("codegen");

        let mut objects = vec![obj_path];
        if let Some(graph) = linked_graph {
            let runtime_package = match package {
                Some(pkg) => {
                    objects.extend(self.dependency_objects(request.program, pkg)?);
                    pkg
                }
                None => {
                    objects.extend(self.package_objects(request.program, None)?);
                    graph.root
                }
            };
            let rt_placement = macro_placement(
                request.program,
                runtime_package,
                &triple,
                false,
                self.config.cache.as_deref(),
            );
            objects.push(self.runtime_object(&generator, &rt_placement)?);
        }
        step("runtime");
        let manifest = build_manifest(request.program, &manifest_entries, &request.templates)
            .map_err(internal)?;
        let write_placement = if cached == CachedLibrary::Bad {
            Placement {
                read: Vec::new(),
                write: placement.write,
            }
        } else {
            placement
        };
        let dylib_path = cache::ensure_library(
            &write_placement,
            &lib_name,
            fingerprint,
            extension,
            &mut |temporary_dylib| {
                super::link_host_shared_library(&objects, temporary_dylib)?;
                manifest.write_beside(temporary_dylib)
            },
        )
        .map_err(internal)?;
        step("link");
        let loaded = manifest
            .resolve(request.program, &dylib_path)
            .map_err(internal)?;

        let handle = self.client.load(&dylib_path, loaded.client_templates());
        for (decl_id, shim) in loaded.entries {
            self.entries.insert(decl_id, (handle, shim));
        }
        self.store_binding_types(&dylib_path, binding_types);
        self.note_library(&lib_name, &dylib_path);
        if let Some(inputs) = request.inputs {
            self.note_unchanged(&lib_name, inputs, &dylib_path);
        }

        {
            let mut stats = self.stats.lock().expect("macro stats");
            stats.closure_libraries.push(macro_names);
            stats.closure_steps.push(steps);
            stats.closure_time += started.elapsed();
        }

        Ok(request.entries.iter().map(|(_, id, _)| *id).collect())
    }
}

/// A hash of the current text of every file `diagnostics` point into: the
/// editor's text for an edited file, else the file on disk.
fn diagnostic_sources(program: &Program, diagnostics: &[Diagnostic]) -> cache::Fingerprint {
    let mut sources = diagnostics
        .iter()
        .filter_map(|diagnostic| match &diagnostic.span {
            Span::User {
                source: Some(source),
                ..
            } => Some(source.to_string()),
            _ => None,
        })
        .collect::<Vec<_>>();
    sources.sort();
    sources.dedup();
    let mut hasher = cache::Hasher::new();
    for source in sources {
        hasher.write_str(&source);
        let edited = program
            .edited_sources()
            .iter()
            .find(|(path, _)| path == Path::new(&source))
            .map(|(_, text)| text.clone());
        match edited.or_else(|| std::fs::read_to_string(&source).ok()) {
            Some(text) => hasher.write_str(&text),
            None => hasher.write_str(""),
        }
    }
    hasher.finish()
}

/// `packages` and every package it depends on, dependencies first.
fn dependency_order(graph: &PackageGraph, root: Option<PackageId>) -> Vec<PackageId> {
    fn visit(
        graph: &PackageGraph,
        package: PackageId,
        seen: &mut HashSet<PackageId>,
        out: &mut Vec<PackageId>,
    ) {
        if !seen.insert(package) {
            return;
        }
        for dependency in &graph.package(package).dependencies {
            visit(graph, dependency.package, seen, out);
        }
        out.push(package);
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    match root {
        Some(root) => visit(graph, root, &mut seen, &mut out),
        None => {
            for package in 0..graph.packages.len() {
                visit(graph, PackageId(package), &mut seen, &mut out);
            }
        }
    }
    out
}

/// The macro-mode fingerprint of every package: the normal package fingerprint
/// inputs plus a macro-mode tag, the optimization level, and each dependency's
/// own macro-mode fingerprint.
fn package_macro_fingerprints(
    graph: &PackageGraph,
    active: &ActiveFeatures,
    identity: cache::Fingerprint,
    edited: &[(PathBuf, String)],
) -> Result<HashMap<PackageId, cache::Fingerprint>, String> {
    let order = dependency_order(graph, None);
    let packages = order
        .iter()
        .map(|id| crate::LoweredPackage {
            id: *id,
            name: graph.package(*id).name.clone(),
            is_root: *id == graph.root,
            dependencies: graph
                .package(*id)
                .dependencies
                .iter()
                .map(|dependency| dependency.package)
                .filter(|dependency| dependency != id)
                .collect(),
        })
        .collect::<Vec<_>>();
    let triple = cache::target_triple(None);
    cache::package_macro_fingerprints_with_sources(
        graph,
        active,
        &packages,
        identity,
        &triple,
        PACKAGE_OPTIMIZATION.name(),
        edited,
    )
}

/// Whether `package` is the standard library, whose prebuilt macros live in
/// its install directory.
fn is_standard_library(program: &Program, package: PackageId) -> bool {
    program
        .standard_library_syntax()
        .and_then(|module| program.package_of(module))
        == Some(package)
}

fn standard_library_root(program: &Program) -> Option<PathBuf> {
    let syntax = program.standard_library_syntax()?;
    program
        .module(syntax)
        .path
        .parent()?
        .parent()
        .map(Path::to_path_buf)
}

/// `<stdlib>/target/<triple>/macros` for the standard library, and
/// `<package>/target/staple/<triple>/macros` for other packages.
fn package_macro_directory(
    program: &Program,
    graph: &PackageGraph,
    package: PackageId,
    triple: &str,
) -> PathBuf {
    let info = graph.package(package);
    if is_standard_library(program, package) {
        info.source_root()
            .parent()
            .map_or_else(|| info.directory.clone(), Path::to_path_buf)
            .join("target")
            .join(triple)
            .join("macros")
    } else {
        info.directory
            .join("target/staple")
            .join(triple)
            .join("macros")
    }
}

/// Where to read and write a package's macro-mode object and library.
fn macro_placement(
    program: &Program,
    package: PackageId,
    triple: &str,
    write_own_directory: bool,
    cache: Option<&Path>,
) -> Placement {
    let Some(graph) = program.package_graph() else {
        return Placement::default();
    };
    let own = package_macro_directory(program, graph, package, triple);
    let user = cache.map(Path::to_path_buf);
    let mut placement = Placement::default();
    placement.read.push(own.clone());
    if let Some(user) = &user {
        placement.read.push(user.clone());
    }
    if write_own_directory {
        placement.write.push(Destination {
            directory: own,
            prune: true,
        });
    }
    if let Some(user) = user {
        placement.write.push(Destination {
            directory: user,
            prune: false,
        });
    }
    placement
}

/// A cached package library and its macro-mode object, when both are present.
/// Finding them marks both as used, so another build's pruning keeps them.
fn find_cached_library(
    read: &[PathBuf],
    name: &str,
    fingerprint: cache::Fingerprint,
    extension: &str,
) -> Option<(PathBuf, PathBuf)> {
    let library = format!("{name}-{fingerprint}.{extension}");
    let object = format!("{name}-macro-{fingerprint}.o");
    for directory in read {
        let library_path = directory.join(&library);
        let object_path = directory.join(&object);
        if library_path.is_file()
            && library_path.with_extension("manifest").is_file()
            && object_path.is_file()
        {
            cache::mark_used(&library_path);
            cache::mark_used(&object_path);
            return Some((library_path, object_path));
        }
    }
    None
}

fn manifest_entries_module(
    entry_meta: &[(crate::ModuleId, SyntaxId, String, String, Span)],
) -> crate::ModuleId {
    entry_meta[0].0
}

fn sanitize_artifact_component(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Each entry of a closure request with its macro's name and span.
fn entry_meta(
    program: &Program,
    entries: &[(crate::ModuleId, SyntaxId, String)],
) -> Vec<(crate::ModuleId, SyntaxId, String, String, Span)> {
    entries
        .iter()
        .map(|(module, decl_id, entry_name)| {
            let (name, span) = program
                .module(*module)
                .syntax
                .items
                .iter()
                .find_map(|item| match item {
                    staple_syntax::Item::MacroDeclaration(decl) if decl.syntax.id == *decl_id => {
                        Some((decl.name.clone(), decl.syntax.span.clone()))
                    }
                    _ => None,
                })
                .or_else(|| {
                    crate::macro_runtime::manifest::module_constants(program, *module)
                        .find(|binding| binding.syntax.id == *decl_id)
                        .map(|binding| (binding.name.clone(), binding.syntax.span.clone()))
                })
                .or_else(|| {
                    crate::macro_runtime::manifest::block_constants(program, *module)
                        .into_iter()
                        .find(|(_, _, binding)| binding.syntax.id == *decl_id)
                        .map(|(name, _, binding)| (name, binding.syntax.span.clone()))
                })
                .unwrap_or_else(|| (entry_name.clone(), Span::Compiler));
            (*module, *decl_id, entry_name.clone(), name, span)
        })
        .collect()
}

/// The cache name of a closure library: the macro's name for reading, then a
/// hash of its stable key (package, module path, macro name and overload
/// index). Every overload has its own name, so pruning one overload's stale
/// libraries never removes another's, and names that clean to the same text
/// stay distinct.
fn closure_artifact_name(
    program: &Program,
    entry_meta: &[(crate::ModuleId, SyntaxId, String, String, Span)],
) -> String {
    let (module, declaration, entry_name, macro_name, _) = &entry_meta[0];
    let key = stable_entry_key(program, *module, *declaration).unwrap_or_else(|| {
        let module_name = program
            .module_dotted_name(*module)
            .unwrap_or_else(|| "root".to_owned());
        format!("{module_name}#{entry_name}")
    });
    let mut hasher = cache::Hasher::new();
    hasher.write_str(&key);
    let hash = hasher.finish().to_string();
    format!(
        "closure-{}-{}",
        sanitize_artifact_component(macro_name),
        &hash[..16]
    )
}

/// Where a closure library of `package` is read and written. Only the
/// package a build was asked for writes its own macro directory; a dependency
/// expanded for its package library writes the user cache, as its package
/// library does.
fn closure_placement(
    program: &Program,
    package: Option<PackageId>,
    triple: &str,
    dependency_build: bool,
    cache: Option<&Path>,
) -> Placement {
    let is_root = package.is_some() && program.package_of(program.entry()) == package;
    if let Some(package) = package {
        return macro_placement(
            program,
            package,
            triple,
            is_root && !dependency_build,
            cache,
        );
    }
    let mut placement = Placement::default();
    if let Some(user) = cache.map(Path::to_path_buf) {
        placement.read.push(user.clone());
        placement.write.push(Destination {
            directory: user,
            prune: false,
        });
    }
    placement
}

/// A cached closure library, when it and its manifest are present. Finding it
/// marks it as used, so another build's pruning keeps it.
fn find_cached_closure_library(
    read: &[PathBuf],
    name: &str,
    fingerprint: cache::Fingerprint,
    extension: &str,
) -> Option<PathBuf> {
    let library = format!("{name}-{fingerprint}.{extension}");
    for directory in read {
        let library_path = directory.join(&library);
        if library_path.is_file() && library_path.with_extension("manifest").is_file() {
            cache::mark_used(&library_path);
            return Some(library_path);
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn closure_library_fingerprint(
    program: &Program,
    check_program: &Program,
    entry_meta: &[(crate::ModuleId, SyntaxId, String, String, Span)],
    dependency_fingerprints: &[(String, cache::Fingerprint)],
    covered_roots: &[PathBuf],
    triple: &str,
    opt_level: &str,
    identity: cache::Fingerprint,
) -> cache::Fingerprint {
    let mut hasher = cache::Hasher::new();
    hasher.write_str("closure-library");
    hasher.write_str(opt_level);
    hasher.write_fingerprint(identity);
    hasher.write_str(triple);

    let package = program.package_of(manifest_entries_module(entry_meta));
    let mut features = package
        .and_then(|pkg| program.active_features().get(&pkg))
        .map(|features| features.iter().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    features.sort();
    hasher.write(&(features.len() as u64).to_le_bytes());
    for feature in &features {
        hasher.write_str(feature);
    }

    hasher.write(&(dependency_fingerprints.len() as u64).to_le_bytes());
    for (dep_name, dep_fp) in dependency_fingerprints {
        hasher.write_str(dep_name);
        hasher.write_fingerprint(*dep_fp);
    }

    hasher.write(&(entry_meta.len() as u64).to_le_bytes());
    for (module, _, entry_name, macro_name, _) in entry_meta {
        let mod_name = program
            .module_dotted_name(*module)
            .unwrap_or_else(|| "root".to_owned());
        hasher.write_str(&mod_name);
        hasher.write_str(entry_name);
        hasher.write_str(macro_name);
    }

    // Items under a package in `covered_roots` are covered by its fingerprint,
    // which hashes its sources: which of them the closure holds follows from
    // those sources and the items hashed here.
    for module in check_program.modules() {
        if module.syntax.items.is_empty()
            || covered_roots
                .iter()
                .any(|root| module.path.starts_with(root))
        {
            continue;
        }
        let mod_name = check_program
            .module_dotted_name(module.id)
            .unwrap_or_else(|| "root".to_owned());
        hasher.write_str(&mod_name);
        hasher.write_str(&canonical_items(check_program, &module.syntax.items));
    }

    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_diagnostics_say_whether_a_library_can_be_built() {
        assert_eq!(
            pending_library_reason(&pending_diagnostic("m", false)),
            Some(None)
        );
        assert_eq!(
            pending_library_reason(&pending_diagnostic("C", true)),
            Some(None)
        );
        let reason = "could not find the macro server `a`: b";
        assert_eq!(
            pending_library_reason(&unavailable_diagnostic("m", false, reason)),
            Some(Some(reason))
        );
        assert_eq!(
            pending_library_reason(&unavailable_diagnostic("C", true, reason)),
            Some(Some(reason))
        );
        let other = Diagnostic::new(Span::Compiler, "macro `m` is not a function");
        assert_eq!(pending_library_reason(&other), None);
    }

    #[test]
    fn each_overload_has_its_own_closure_library_name() {
        let program = crate::ProgramLoader::new()
            .load_source(
                "macro m: Expr -> Expr = x => x\nmacro m: Type -> Type = x => x\n",
                Path::new("."),
            )
            .expect("program loads");
        let module = program.entry();
        let names = program
            .module(module)
            .syntax
            .items
            .iter()
            .filter_map(|item| match item {
                staple_syntax::Item::MacroDeclaration(declaration) => Some(closure_artifact_name(
                    &program,
                    &[(
                        module,
                        declaration.syntax.id,
                        "entry#m".to_owned(),
                        declaration.name.clone(),
                        Span::Compiler,
                    )],
                )),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(names.len(), 2);
        assert_ne!(names[0], names[1]);
        assert!(
            names.iter().all(|name| name.starts_with("closure-m-")),
            "{names:?}"
        );
    }
}
