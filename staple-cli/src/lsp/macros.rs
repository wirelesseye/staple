//! Compiled macros in the language server.
//!
//! An analysis never builds a macro library. It uses the library the caches
//! have for the current code, else the newest one built for the same macro,
//! else leaves the macro's invocations unexpanded and says the macro is being
//! compiled. A background worker then builds what the analysis was missing,
//! one library at a time, skipping any that a newer analysis no longer
//! wants, and the server analyzes its open documents again once a build has
//! changed something.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};
use staple_compiler::macro_build::{CompiledMacroBackend, LibraryRecord, MacroBuildConfig};
use staple_compiler::{
    BindingType, ClosureLibraryRequest, CodeCheck, CodeCheckRequest, CompiledCall, ConstantCall, MacroBackend,
    MacroEngine, ModuleId, NameResolver,
    OverloadId, Program, ResolvedModule,
};
use staple_syntax::{Diagnostic, Syntax, SyntaxId};

/// How long after the last edit a background build starts.
const BUILD_DELAY: Duration = Duration::from_millis(500);

/// How many libraries the analyses' macro server loads before it is
/// restarted. A server never unloads a library, and each analysis loads the
/// libraries it calls again, under its own module numbers.
const LOAD_LIMIT: usize = 64;

/// What an analysis loaded its program from, so a background build can load
/// the same program.
#[derive(Clone)]
pub(super) struct ProgramSource {
    pub(super) stdlib: Option<PathBuf>,
    pub(super) path: PathBuf,
    pub(super) text: String,
}

/// The compiled-macro state the server keeps between analyses.
pub(super) struct MacroBuilds {
    backend: SharedBackend,
    /// What the worker builds with, for running a build on the test's thread.
    #[cfg(test)]
    config: MacroBuildConfig,
    #[cfg(test)]
    record: LibraryRecord,
    jobs: Sender<BuildJob>,
    /// Receives a message each time a background build changed something.
    pub(super) finished: Receiver<()>,
    /// The build the last analysis asked for, and when it may start.
    queued: Option<(BuildJob, Instant)>,
    last_edit: Instant,
}

/// A background build of what one analysis lacked.
pub(super) struct BuildJob {
    pub(super) source: ProgramSource,
    /// The version the analysis published what it lacked under.
    pub(super) version: u64,
}

/// What a background build did.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum BuildOutcome {
    /// It skipped a library a newer analysis no longer wants, and built
    /// nothing else.
    Dropped,
    /// It built nothing and recorded no failure.
    Unchanged,
    /// It built a library or recorded a failure.
    Changed,
}

impl MacroBuilds {
    pub(super) fn new(config: MacroBuildConfig) -> Result<Self, String> {
        Self::with_load_limit(config, LOAD_LIMIT)
    }

    pub(super) fn with_load_limit(config: MacroBuildConfig, limit: usize) -> Result<Self, String> {
        // The server starts at the first build, but without it there would
        // be nothing to build with.
        if !config.server.is_file() {
            return Err(format!(
                "could not find the macro server `{}`",
                config.server.display()
            ));
        }
        let record = LibraryRecord::default();
        let mut backend = CompiledMacroBackend::for_analysis(config.clone(), record.clone())?;
        backend.set_load_limit(Some(limit));
        let (jobs, job_receiver) = crossbeam_channel::unbounded::<BuildJob>();
        let (finished_sender, finished) = crossbeam_channel::unbounded();
        let worker_config = config.clone();
        let worker_record = record.clone();
        std::thread::Builder::new()
            .name("staple-macro-builds".to_owned())
            .spawn(move || {
                while let Ok(mut job) = job_receiver.recv() {
                    // Only the newest job is worth running.
                    while let Ok(newer) = job_receiver.try_recv() {
                        job = newer;
                    }
                    let outcome = run_build(&worker_config, &worker_record, &job);
                    if outcome == BuildOutcome::Changed && finished_sender.send(()).is_err() {
                        return;
                    }
                }
            })
            .map_err(|error| format!("could not start the macro build thread: {error}"))?;
        Ok(Self {
            backend: SharedBackend(Arc::new(Mutex::new(backend))),
            #[cfg(test)]
            config,
            #[cfg(test)]
            record,
            jobs,
            finished,
            queued: None,
            last_edit: Instant::now(),
        })
    }

    /// Resolves `program` without building any library. If a library was
    /// missing or out of date, a background build of `source` is queued.
    pub(super) fn resolve(
        &mut self,
        program: Program,
        source: &ProgramSource,
    ) -> (Option<ResolvedModule>, Vec<Diagnostic>) {
        let backend = Box::new(self.backend.clone());
        let resolved = staple_compiler::with_macro_backend(backend, true, || {
            NameResolver::new()
                .with_macro_engine(MacroEngine::Compiled)
                .resolve_program_recovering(program)
        });
        if let Some(version) = self.backend.lock().finish_analysis() {
            let start = (self.last_edit + BUILD_DELAY).max(Instant::now());
            let job = BuildJob {
                source: source.clone(),
                version,
            };
            self.queued = Some((job, start));
        }
        resolved
    }

    /// Notes an edit, which postpones a queued build.
    pub(super) fn edited(&mut self) {
        self.last_edit = Instant::now();
        if let Some((_, start)) = &mut self.queued {
            *start = self.last_edit + BUILD_DELAY;
        }
    }

    /// When the queued build may start, if one is queued.
    pub(super) fn next_start(&self) -> Option<Instant> {
        self.queued.as_ref().map(|(_, start)| *start)
    }

    /// Sends the queued build to the worker if its time has come. The worker
    /// runs it after the build in progress, if any.
    pub(super) fn start_due(&mut self) {
        if self
            .queued
            .as_ref()
            .is_some_and(|(_, start)| *start <= Instant::now())
            && let Some((job, _)) = self.queued.take()
        {
            let _ = self.jobs.send(job);
        }
    }

    #[cfg(test)]
    pub(super) fn server_starts(&self) -> usize {
        self.backend.lock().server_starts()
    }

    #[cfg(test)]
    pub(super) fn take_queued(&mut self) -> Option<BuildJob> {
        self.queued.take().map(|(job, _)| job)
    }

    /// Runs `job` on this thread, as the worker would.
    #[cfg(test)]
    pub(super) fn run_now(&self, job: &BuildJob) -> BuildOutcome {
        run_build(&self.config, &self.record, job)
    }
}

/// Builds what the analysis behind `job` lacked, except what a newer
/// analysis no longer wants.
pub(super) fn run_build(
    config: &MacroBuildConfig,
    record: &LibraryRecord,
    job: &BuildJob,
) -> BuildOutcome {
    let source = &job.source;
    let Ok(program) = super::load_program(source.stdlib.as_deref(), &source.path, &source.text)
    else {
        return BuildOutcome::Unchanged;
    };
    let backend =
        match CompiledMacroBackend::for_background(config.clone(), record.clone(), job.version) {
            Ok(backend) => SharedBackend(Arc::new(Mutex::new(backend))),
            Err(message) => {
                eprintln!("staple: could not build macros: {message}");
                return BuildOutcome::Unchanged;
            }
        };
    staple_compiler::with_macro_backend(Box::new(backend.clone()), true, || {
        NameResolver::new()
            .with_macro_engine(MacroEngine::Compiled)
            .with_macro_build(config.clone())
            .resolve_program_recovering(program)
    });
    let backend = backend.lock();
    if backend.changed() {
        BuildOutcome::Changed
    } else if backend.skipped() {
        BuildOutcome::Dropped
    } else {
        BuildOutcome::Unchanged
    }
}

/// A backend kept beyond the resolution it is installed for.
#[derive(Clone)]
struct SharedBackend(Arc<Mutex<CompiledMacroBackend>>);

impl SharedBackend {
    fn lock(&self) -> MutexGuard<'_, CompiledMacroBackend> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl MacroBackend for SharedBackend {
    fn begin(&mut self, program: &Program) -> Result<(), Vec<Diagnostic>> {
        self.lock().begin(program)
    }

    fn available(&self, overload: &OverloadId) -> bool {
        self.lock().available(overload)
    }

    fn prebuild(&mut self, program: &Program) -> Result<(), Vec<Diagnostic>> {
        self.lock().prebuild(program)
    }

    fn prepare(
        &mut self,
        request: ClosureLibraryRequest<'_>,
    ) -> Result<Vec<SyntaxId>, Vec<Diagnostic>> {
        self.lock().prepare(request)
    }

    fn prepare_unchanged(
        &mut self,
        program: &Program,
        entry: &(ModuleId, SyntaxId, String),
        inputs: &mut dyn FnMut() -> u64,
    ) -> Option<Vec<SyntaxId>> {
        self.lock().prepare_unchanged(program, entry, inputs)
    }

    fn check(&mut self, request: CodeCheckRequest<'_>) -> Option<Result<CodeCheck, Vec<Diagnostic>>> {
        self.lock().check(request)
    }

    fn binding_types(&self) -> Vec<BindingType> {
        self.lock().binding_types()
    }

    fn call(&mut self, call: &CompiledCall<'_>) -> Option<Result<(Syntax, u64), String>> {
        self.lock().call(call)
    }

    fn call_constant(&mut self, call: &ConstantCall<'_>) -> Option<Result<(Syntax, u64), String>> {
        self.lock().call_constant(call)
    }

    fn retry(&self) -> Option<Box<dyn MacroBackend>> {
        Some(Box::new(self.clone()))
    }
}
