//! Fingerprints and the on-disk object cache behind incremental compilation.
//!
//! Every non-root package is emitted as its own object, named by a
//! fingerprint of everything that affects how that package lowers: the
//! compiler, the target, the package's sources and resolved features, and the
//! fingerprints of its dependencies. A cached object is therefore valid exactly
//! when its file name matches.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::LoweredPackage;
use staple_project::{ActiveFeatures, PackageGraph, PackageId};

const FNV_OFFSET: u128 = 0x6c62272e07bb014262b821756295c58d;
const FNV_PRIME: u128 = 0x0000000001000000000000000000013B;

/// A 128-bit FNV-1a hash. Stable across platforms and releases, unlike
/// `std::hash`, so fingerprints can name files that outlive the process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint(u128);

impl fmt::Display for Fingerprint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:032x}", self.0)
    }
}

pub struct Hasher(u128);

impl Default for Hasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Hasher {
    pub fn new() -> Self {
        Self(FNV_OFFSET)
    }

    pub fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u128::from(byte)).wrapping_mul(FNV_PRIME);
        }
    }

    /// A length-prefixed string, so adjacent fields cannot run together.
    pub fn write_str(&mut self, text: &str) {
        self.write_framed(text.as_bytes());
    }

    pub fn write_framed(&mut self, bytes: &[u8]) {
        self.write(&(bytes.len() as u64).to_le_bytes());
        self.write(bytes);
    }

    pub fn write_fingerprint(&mut self, fingerprint: Fingerprint) {
        self.write(&fingerprint.0.to_le_bytes());
    }

    pub fn finish(&self) -> Fingerprint {
        Fingerprint(self.0)
    }
}

/// The compiler's identity: its version and the bytes of the running
/// executable. Hashing the executable is the expensive part, so the result is
/// remembered per process and on disk, keyed by the executable's size and
/// modification time.
pub fn compiler_identity() -> Result<Fingerprint, String> {
    static IDENTITY: OnceLock<Result<Fingerprint, String>> = OnceLock::new();
    IDENTITY.get_or_init(compute_compiler_identity).clone()
}

/// The identity of the compiler's sources, hashed when it was built: the
/// same for every executable built from them. Programs that embed the
/// compiler, such as its tests, use it instead of [`compiler_identity`], so
/// they share cached macro libraries.
pub fn source_identity() -> Fingerprint {
    let mut hasher = Hasher::new();
    hasher.write_str(env!("CARGO_PKG_VERSION"));
    hasher.write_str(env!("STAPLE_COMPILER_SOURCE_HASH"));
    hasher.finish()
}

fn compute_compiler_identity() -> Result<Fingerprint, String> {
    let executable = std::env::current_exe()
        .map_err(|error| format!("could not locate the running compiler: {error}"))?;
    let metadata = std::fs::metadata(&executable)
        .map_err(|error| format!("could not inspect `{}`: {error}", executable.display()))?;
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos());
    let mut location = Hasher::new();
    location.write(executable.as_os_str().as_encoded_bytes());
    let memo = user_cache_root().map(|root| {
        root.join(format!(
            "identity-{}-{modified:x}-{}",
            metadata.len(),
            location.finish()
        ))
    });
    if let Some(memo) = &memo
        && let Ok(text) = std::fs::read_to_string(memo)
        && let Ok(value) = u128::from_str_radix(text.trim(), 16)
    {
        return Ok(Fingerprint(value));
    }

    let bytes = std::fs::read(&executable)
        .map_err(|error| format!("could not read `{}`: {error}", executable.display()))?;
    let mut hasher = Hasher::new();
    hasher.write_str(env!("CARGO_PKG_VERSION"));
    hasher.write_framed(&bytes);
    let identity = hasher.finish();
    if let Some(memo) = memo
        && let Some(parent) = memo.parent()
        && std::fs::create_dir_all(parent).is_ok()
    {
        // Best effort: a missing memo only costs another hash next time.
        let _ = write_atomically(&memo, identity.to_string().as_bytes());
    }
    Ok(identity)
}

/// The extension of the file beside a library that holds the types of the
/// bindings in the compile-time code its check program checked.
pub const BINDING_TYPES_EXTENSION: &str = "types";

/// Writes `contents` to `path` through a temporary file, so a reader sees the
/// old contents or the new ones.
pub fn replace_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    write_atomically(path, contents)
}

fn write_atomically(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let temporary = temporary_sibling(path);
    std::fs::write(&temporary, contents)?;
    std::fs::rename(&temporary, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&temporary);
    })
}

fn temporary_sibling(path: &Path) -> PathBuf {
    // Threads of one process share its ID, and the clock may be coarser than
    // a nanosecond, so a per-process counter keeps concurrent names distinct.
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let name = path.file_name().unwrap_or_else(|| OsStr::new("object"));
    path.with_file_name(format!(
        ".{}.tmp-{}-{nonce}-{sequence}",
        name.to_string_lossy(),
        std::process::id()
    ))
}

/// The name LLVM gives the target: `--target` if given, else the host triple.
pub fn target_triple(target: Option<&str>) -> String {
    match target {
        Some(target) => target.to_owned(),
        None => inkwell::targets::TargetMachine::get_default_triple()
            .as_str()
            .to_string_lossy()
            .into_owned(),
    }
}

/// `$XDG_CACHE_HOME/staple`, else `~/.cache/staple`.
pub fn user_cache_root() -> Option<PathBuf> {
    if let Some(cache) = std::env::var_os("XDG_CACHE_HOME").filter(|cache| !cache.is_empty()) {
        return Some(PathBuf::from(cache).join("staple"));
    }
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(|home| PathBuf::from(home).join(".cache/staple"))
}

pub fn runtime_fingerprint(identity: Fingerprint, triple: &str) -> Fingerprint {
    let mut hasher = Hasher::new();
    hasher.write_str("runtime");
    hasher.write_fingerprint(identity);
    hasher.write_str(triple);
    hasher.finish()
}

/// The standard library's package: the target of the `std` alias every package
/// carries.
pub fn standard_library_package(graph: &PackageGraph) -> Option<PackageId> {
    graph
        .packages
        .iter()
        .flat_map(|package| &package.dependencies)
        .find(|dependency| dependency.alias == "std")
        .map(|dependency| dependency.package)
}

/// Fingerprints every package of `packages`, which lists dependencies before
/// the packages that use them.
pub fn package_fingerprints(
    graph: &PackageGraph,
    active: &ActiveFeatures,
    packages: &[LoweredPackage],
    identity: Fingerprint,
    triple: &str,
) -> Result<HashMap<PackageId, Fingerprint>, String> {
    package_fingerprints_with(
        "package",
        None,
        graph,
        active,
        packages,
        identity,
        triple,
        &[],
    )
}

/// Macro-mode fingerprints for every package of `packages` (ordered
/// dependencies first), incorporating `opt_level` and each dependency's own
/// macro-mode fingerprint.
pub fn package_macro_fingerprints(
    graph: &PackageGraph,
    active: &ActiveFeatures,
    packages: &[LoweredPackage],
    identity: Fingerprint,
    triple: &str,
    opt_level: &str,
) -> Result<HashMap<PackageId, Fingerprint>, String> {
    package_macro_fingerprints_with_sources(
        graph,
        active,
        packages,
        identity,
        triple,
        opt_level,
        &[],
    )
}

/// Like [`package_macro_fingerprints`], with `edited` giving the text of
/// files a program loaded from memory instead of from disk; that text is
/// hashed in place of the file's.
pub fn package_macro_fingerprints_with_sources(
    graph: &PackageGraph,
    active: &ActiveFeatures,
    packages: &[LoweredPackage],
    identity: Fingerprint,
    triple: &str,
    opt_level: &str,
    edited: &[(PathBuf, String)],
) -> Result<HashMap<PackageId, Fingerprint>, String> {
    package_fingerprints_with(
        "macro-mode",
        Some(opt_level),
        graph,
        active,
        packages,
        identity,
        triple,
        edited,
    )
}

#[allow(clippy::too_many_arguments)]
fn package_fingerprints_with(
    tag: &str,
    opt_level: Option<&str>,
    graph: &PackageGraph,
    active: &ActiveFeatures,
    packages: &[LoweredPackage],
    identity: Fingerprint,
    triple: &str,
    edited: &[(PathBuf, String)],
) -> Result<HashMap<PackageId, Fingerprint>, String> {
    let edited = edited
        .iter()
        .map(|(path, text)| {
            (
                std::fs::canonicalize(path).unwrap_or_else(|_| path.clone()),
                text,
            )
        })
        .collect::<HashMap<_, _>>();
    let mut fingerprints = HashMap::new();
    for lowered in packages {
        let package = graph.package(lowered.id);
        let mut hasher = Hasher::new();
        hasher.write_str(tag);
        if let Some(opt_level) = opt_level {
            hasher.write_str(opt_level);
        }
        hasher.write_fingerprint(identity);
        hasher.write_str(triple);
        hasher.write_str(&package.name);
        hasher.write_str(&format!("{:?}", package.kind));
        hasher.write(&[u8::from(package.prelude)]);

        let mut features = active
            .get(&lowered.id)
            .map(|features| features.iter().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        features.sort();
        hasher.write(&(features.len() as u64).to_le_bytes());
        for feature in &features {
            hasher.write_str(feature);
        }

        let mut files = Vec::new();
        collect_sources(package.source_root(), package, &mut files)
            .map_err(|error| format!("could not read package `{}`: {error}", package.name))?;
        files.sort();
        hasher.write(&(files.len() as u64).to_le_bytes());
        for (relative, path) in &files {
            let edit = (!edited.is_empty())
                .then(|| std::fs::canonicalize(path).ok())
                .flatten()
                .and_then(|path| edited.get(&path));
            let contents = match edit {
                Some(text) => text.as_bytes().to_vec(),
                None => std::fs::read(path)
                    .map_err(|error| format!("could not read `{}`: {error}", path.display()))?,
            };
            hasher.write_str(relative);
            hasher.write_framed(&contents);
        }

        hasher.write(&(lowered.dependencies.len() as u64).to_le_bytes());
        for dependency in &lowered.dependencies {
            let fingerprint = fingerprints.get(dependency).ok_or_else(|| {
                format!(
                    "package `{}` is not ordered after its dependency `{}`",
                    package.name,
                    graph.package(*dependency).name
                )
            })?;
            hasher.write_str(&graph.package(*dependency).name);
            hasher.write_fingerprint(*fingerprint);
        }
        fingerprints.insert(lowered.id, hasher.finish());
    }
    Ok(fingerprints)
}

/// The `.sta` files under `directory` with their `/`-separated paths relative
/// to the package's source root. Hidden directories and the package's own
/// `target` and `build` directories hold no sources.
fn collect_sources(
    directory: &Path,
    package: &staple_project::Package,
    files: &mut Vec<(String, PathBuf)>,
) -> std::io::Result<()> {
    let source_root = package.source_root();
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        if entry.file_type()?.is_dir() {
            let hidden = name.to_string_lossy().starts_with('.');
            let generated =
                path == package.directory.join("target") || path == package.directory.join("build");
            if !hidden && !generated {
                collect_sources(&path, package, files)?;
            }
        } else if path.extension() == Some(OsStr::new("sta")) {
            let relative = path
                .strip_prefix(source_root)
                .unwrap_or(&path)
                .components()
                .map(|component| component.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            files.push((relative, path));
        }
    }
    Ok(())
}

/// A directory objects are written to. `prune` removes the older objects of
/// the same name, so only directories owned by one project should set it: the
/// user cache is shared by unrelated projects whose packages may share names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Destination {
    pub directory: PathBuf,
    pub prune: bool,
}

/// Where to look for an object and where to put one that is missing. Reading
/// and writing are separate because the installed standard library is read
/// but not written by ordinary builds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Placement {
    pub read: Vec<PathBuf>,
    pub write: Vec<Destination>,
}

fn artifact_name(name: &str, fingerprint: Fingerprint, extension: &str) -> String {
    format!("{name}-{fingerprint}.{extension}")
}

/// The cached artifact for `name`/`fingerprint` with `extension`, calling
/// `emit` to create it (at the path it is given) when no read directory has
/// one. `emit` writes a temporary file that is renamed into place, so
/// concurrent builds see either no artifact or a complete one.
pub fn ensure_artifact(
    placement: &Placement,
    name: &str,
    fingerprint: Fingerprint,
    extension: &str,
    emit: &mut dyn FnMut(&Path) -> Result<(), String>,
) -> Result<PathBuf, String> {
    let file = artifact_name(name, fingerprint, extension);
    for directory in &placement.read {
        let path = directory.join(&file);
        if path.is_file() {
            return Ok(path);
        }
    }
    let mut last_error = format!("no cache directory to store `{name}` in");
    for destination in &placement.write {
        let path = destination.directory.join(&file);
        let temporary = temporary_sibling(&path);
        // Creating the temporary file first finds an unwritable directory
        // before the compiler spends time on an artifact it cannot store.
        let probe = std::fs::create_dir_all(&destination.directory)
            .and_then(|()| std::fs::File::create_new(&temporary));
        if let Err(error) = probe {
            last_error = format!(
                "could not write to `{}`: {error}",
                destination.directory.display()
            );
            continue;
        }
        let result = emit(&temporary).and_then(|()| {
            std::fs::rename(&temporary, &path)
                .map_err(|error| format!("could not create `{}`: {error}", path.display()))
        });
        if let Err(error) = result {
            let _ = std::fs::remove_file(&temporary);
            return Err(error);
        }
        if destination.prune {
            prune_stale(&destination.directory, name, &file, extension);
        }
        return Ok(path);
    }
    Err(last_error)
}

/// The cached object for `name`/`fingerprint`, calling `emit` to create it
/// (at the path it is given) when no read directory has one. `emit` writes a
/// temporary file that is renamed into place, so concurrent builds see either
/// no object or a complete one.
pub fn ensure_object(
    placement: &Placement,
    name: &str,
    fingerprint: Fingerprint,
    emit: &mut dyn FnMut(&Path) -> Result<(), String>,
) -> Result<PathBuf, String> {
    ensure_artifact(placement, name, fingerprint, "o", emit)
}

/// The cached shared library for `name`/`fingerprint`, with its `.manifest`
/// sidecar, calling `emit` to create both beside the given temporary path.
/// Both files are renamed into place only after `emit` succeeds.
pub fn ensure_library(
    placement: &Placement,
    name: &str,
    fingerprint: Fingerprint,
    extension: &str,
    emit: &mut dyn FnMut(&Path) -> Result<(), String>,
) -> Result<PathBuf, String> {
    let file = artifact_name(name, fingerprint, extension);
    for directory in &placement.read {
        let path = directory.join(&file);
        if path.is_file() && path.with_extension("manifest").is_file() {
            mark_used(&path);
            return Ok(path);
        }
    }
    let mut last_error = format!("no cache directory to store `{name}` in");
    for destination in &placement.write {
        let path = destination.directory.join(&file);
        // The unique part of the temporary name goes before the extension, so
        // the manifest `emit` writes beside it (`with_extension`) is unique
        // to this build too.
        let temporary = PathBuf::from(format!(
            "{}.{extension}",
            temporary_sibling(&path).display()
        ));
        let temporary_manifest = temporary.with_extension("manifest");
        let manifest = path.with_extension("manifest");
        let probe = std::fs::create_dir_all(&destination.directory)
            .and_then(|()| std::fs::File::create_new(&temporary));
        if let Err(error) = probe {
            last_error = format!(
                "could not write to `{}`: {error}",
                destination.directory.display()
            );
            continue;
        }
        // The manifest goes into place first, so a library is never seen
        // without one.
        let result = emit(&temporary).and_then(|()| {
            if !temporary_manifest.is_file() {
                return Err(format!("no manifest was written for `{}`", path.display()));
            }
            std::fs::rename(&temporary_manifest, &manifest)
                .map_err(|error| format!("could not create `{}`: {error}", manifest.display()))?;
            std::fs::rename(&temporary, &path)
                .map_err(|error| format!("could not create `{}`: {error}", path.display()))
        });
        if let Err(error) = result {
            let _ = std::fs::remove_file(&temporary);
            let _ = std::fs::remove_file(&temporary_manifest);
            return Err(error);
        }
        if destination.prune {
            prune_stale(&destination.directory, name, &file, extension);
        }
        return Ok(path);
    }
    Err(last_error)
}

/// Held while this process builds one library, so that another process that
/// needs it waits and then finds it in the cache.
pub struct BuildLock {
    path: PathBuf,
    // Closing the file releases the lock, as the process ending does.
    _file: std::fs::File,
}

impl Drop for BuildLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Waits until no other process is building `name`/`fingerprint` into the
/// first directory it can be stored in. Without a lock the library is only
/// built twice, so a directory or file system that can't hold one gives none.
pub fn lock_build(
    placement: &Placement,
    name: &str,
    fingerprint: Fingerprint,
) -> Option<BuildLock> {
    placement.write.iter().find_map(|destination| {
        std::fs::create_dir_all(&destination.directory).ok()?;
        let path = destination
            .directory
            .join(format!(".{name}-{fingerprint}.lock"));
        loop {
            let file = std::fs::File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
                .ok()?;
            file.lock().ok()?;
            // The process that held the lock removed the file; another may
            // have locked a new one since.
            if same_file(&file, &path) {
                return Some(BuildLock { path, _file: file });
            }
        }
    })
}

#[cfg(unix)]
fn same_file(file: &std::fs::File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (file.metadata(), std::fs::metadata(path)) {
        (Ok(open), Ok(named)) => (open.dev(), open.ino()) == (named.dev(), named.ino()),
        _ => false,
    }
}

/// An open file can't be removed, so the path still names it.
#[cfg(not(unix))]
fn same_file(_: &std::fs::File, _: &Path) -> bool {
    true
}

/// How long an artifact another process may be using is kept: a build prunes
/// only artifacts neither current nor used for this long.
pub const RECENT_USE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Records that the artifact at `path` was used, by setting its modification
/// time to now, so pruning keeps it for [`RECENT_USE`]. Loading a shared
/// library marks it; an object found for a build is left as it is, so its time
/// still says when it was built. A failure only makes the artifact look older,
/// so it is ignored.
pub fn mark_used(path: &Path) {
    let _ = std::fs::File::options()
        .write(true)
        .open(path)
        .and_then(|file| file.set_modified(std::time::SystemTime::now()));
}

/// Whether the file at `path` was written or used within [`RECENT_USE`]. A
/// file whose time can't be read counts as recent, so it is kept.
fn recently_used(path: &Path) -> bool {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .map_or(true, |modified| {
            modified
                .elapsed()
                .map_or(true, |elapsed| elapsed < RECENT_USE)
        })
}

/// Removes `<name>-<fingerprint>.<extension>` files other than `keep` that
/// weren't used within [`RECENT_USE`], and their `.manifest` sidecars. Another
/// process may still be loading an older fingerprint, so pruning uses no locks:
/// it leaves anything recent alone.
fn prune_stale(directory: &Path, name: &str, keep: &str, extension: &str) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        if recently_used(&entry.path()) {
            continue;
        }
        let file = entry.file_name();
        let Some(file) = file.to_str() else { continue };
        let is_artifact = file
            .strip_prefix(name)
            .and_then(|rest| rest.strip_prefix('-'))
            .and_then(|rest| rest.strip_suffix(&format!(".{extension}")))
            .is_some_and(|hash| hash.len() == 32 && hash.bytes().all(|b| b.is_ascii_hexdigit()));
        if is_artifact {
            if file != keep {
                let _ = std::fs::remove_file(entry.path());
                let _ = std::fs::remove_file(entry.path().with_extension("manifest"));
                let _ = std::fs::remove_file(entry.path().with_extension(BINDING_TYPES_EXTENSION));
            }
        } else if entry
            .path()
            .extension()
            .is_some_and(|other| other == "manifest")
        {
            let stem = entry.path().with_extension(extension);
            let Some(stem) = stem.file_name().and_then(|stem| stem.to_str()) else {
                continue;
            };
            let stale = stem
                .strip_prefix(name)
                .and_then(|rest| rest.strip_prefix('-'))
                .and_then(|rest| rest.strip_suffix(&format!(".{extension}")))
                .is_some_and(|hash| {
                    hash.len() == 32 && hash.bytes().all(|b| b.is_ascii_hexdigit())
                });
            if stale && stem != keep {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use staple_project::{Dependency, Package, PackageKind};
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "staple-cache-test-{}-{nonce}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn write(&self, relative: &str, contents: &str) {
            let path = self.0.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn package(scratch: &Scratch, name: &str, dependencies: &[usize]) -> Package {
        let directory = scratch.0.join(name);
        Package {
            name: name.to_owned(),
            kind: PackageKind::Library,
            manifest: directory.join("staple.kdl"),
            directory: directory.clone(),
            root: directory.join("src/lib.sta"),
            entry: None,
            dependencies: dependencies
                .iter()
                .map(|&package| Dependency {
                    alias: format!("dep{package}"),
                    package: PackageId(package),
                    default_features: true,
                    features: Vec::new(),
                })
                .collect(),
            features: HashMap::new(),
            default_features: Vec::new(),
            prelude: false,
        }
    }

    /// `leaf` (0) <- `middle` (1) <- `app` (2).
    fn graph(scratch: &Scratch) -> (PackageGraph, Vec<LoweredPackage>) {
        scratch.write("leaf/src/lib.sta", "pub fn leaf() {}\n");
        scratch.write("middle/src/lib.sta", "pub fn middle() {}\n");
        scratch.write("app/src/lib.sta", "pub fn app() {}\n");
        let graph = PackageGraph {
            root: PackageId(2),
            packages: vec![
                package(scratch, "leaf", &[]),
                package(scratch, "middle", &[0]),
                package(scratch, "app", &[1]),
            ],
        };
        let packages = (0..3)
            .map(|index| LoweredPackage {
                id: PackageId(index),
                name: graph.packages[index].name.clone(),
                is_root: index == 2,
                dependencies: if index == 0 {
                    Vec::new()
                } else {
                    vec![PackageId(index - 1)]
                },
            })
            .collect();
        (graph, packages)
    }

    fn fingerprints(
        graph: &PackageGraph,
        packages: &[LoweredPackage],
        active: &ActiveFeatures,
    ) -> HashMap<PackageId, Fingerprint> {
        package_fingerprints(graph, active, packages, Fingerprint(1), "triple").unwrap()
    }

    /// Threads of one test process share its ID and may read the same clock
    /// value, so temporary names must not depend on those alone.
    #[test]
    fn temporary_names_differ_between_concurrent_threads() {
        let path = Path::new("/cache/std-0.o");
        let names = std::thread::scope(|scope| {
            let workers = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        (0..100)
                            .map(|_| temporary_sibling(path))
                            .collect::<Vec<_>>()
                    })
                })
                .collect::<Vec<_>>();
            workers
                .into_iter()
                .flat_map(|worker| worker.join().unwrap())
                .collect::<Vec<_>>()
        });
        let unique = names.iter().collect::<HashSet<_>>();
        assert_eq!(unique.len(), names.len());
    }

    #[test]
    fn hashes_match_published_fnv1a_vectors() {
        assert_eq!(
            Hasher::new().finish().to_string(),
            "6c62272e07bb014262b821756295c58d"
        );
        let mut hasher = Hasher::new();
        hasher.write(b"a");
        assert_eq!(
            hasher.finish().to_string(),
            "d228cb696f1a8caf78912b704e4a8964"
        );
    }

    #[test]
    fn fingerprints_are_stable() {
        let scratch = Scratch::new();
        let (graph, packages) = graph(&scratch);
        let none = ActiveFeatures::new();
        assert_eq!(
            fingerprints(&graph, &packages, &none),
            fingerprints(&graph, &packages, &none)
        );
    }

    #[test]
    fn a_source_change_rebuilds_the_package_and_its_dependents_only() {
        let scratch = Scratch::new();
        let (graph, packages) = graph(&scratch);
        let none = ActiveFeatures::new();
        let before = fingerprints(&graph, &packages, &none);
        scratch.write("middle/src/lib.sta", "pub fn middle() { }\n");
        let after = fingerprints(&graph, &packages, &none);
        assert_eq!(before[&PackageId(0)], after[&PackageId(0)]);
        assert_ne!(before[&PackageId(1)], after[&PackageId(1)]);
        assert_ne!(before[&PackageId(2)], after[&PackageId(2)]);
    }

    #[test]
    fn added_and_renamed_files_change_the_fingerprint() {
        let scratch = Scratch::new();
        let (graph, packages) = graph(&scratch);
        let none = ActiveFeatures::new();
        let before = fingerprints(&graph, &packages, &none)[&PackageId(0)];
        scratch.write("leaf/src/extra.sta", "");
        let added = fingerprints(&graph, &packages, &none)[&PackageId(0)];
        assert_ne!(before, added);
        std::fs::rename(
            scratch.0.join("leaf/src/extra.sta"),
            scratch.0.join("leaf/src/other.sta"),
        )
        .unwrap();
        assert_ne!(added, fingerprints(&graph, &packages, &none)[&PackageId(0)]);
    }

    #[test]
    fn features_target_and_compiler_change_the_fingerprint() {
        let scratch = Scratch::new();
        let (graph, packages) = graph(&scratch);
        let none = ActiveFeatures::new();
        let before = fingerprints(&graph, &packages, &none);
        let mut active = ActiveFeatures::new();
        active.insert(PackageId(0), HashSet::from(["fast".to_owned()]));
        let after = fingerprints(&graph, &packages, &active);
        assert_ne!(before[&PackageId(0)], after[&PackageId(0)]);
        assert_ne!(before[&PackageId(2)], after[&PackageId(2)]);

        let other =
            package_fingerprints(&graph, &none, &packages, Fingerprint(1), "other").unwrap();
        assert_ne!(before[&PackageId(0)], other[&PackageId(0)]);
        let other =
            package_fingerprints(&graph, &none, &packages, Fingerprint(2), "triple").unwrap();
        assert_ne!(before[&PackageId(0)], other[&PackageId(0)]);
    }

    #[test]
    fn a_missing_object_is_emitted_once_and_then_reused() {
        let scratch = Scratch::new();
        let placement = Placement {
            read: vec![scratch.0.join("cache")],
            write: vec![Destination {
                directory: scratch.0.join("cache"),
                prune: true,
            }],
        };
        let emitted = std::cell::Cell::new(0);
        let mut emit = |path: &Path| {
            emitted.set(emitted.get() + 1);
            std::fs::write(path, "object").map_err(|error| error.to_string())
        };
        let first = ensure_object(&placement, "pkg", Fingerprint(1), &mut emit).unwrap();
        let second = ensure_object(&placement, "pkg", Fingerprint(1), &mut emit).unwrap();
        assert_eq!(first, second);
        assert_eq!(emitted.get(), 1);

        // A new fingerprint replaces the object once it is no longer used,
        // and leaves no temporaries.
        age(&first);
        let third = ensure_object(&placement, "pkg", Fingerprint(2), &mut emit).unwrap();
        assert_eq!(emitted.get(), 2);
        assert!(!first.exists());
        let names = std::fs::read_dir(scratch.0.join("cache"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        assert_eq!(names, vec![third]);
    }

    #[test]
    fn a_library_and_its_manifest_are_written_from_unique_temporaries() {
        let scratch = Scratch::new();
        let placement = Placement {
            read: vec![scratch.0.join("cache")],
            write: vec![Destination {
                directory: scratch.0.join("cache"),
                prune: true,
            }],
        };
        let mut temporaries = Vec::new();
        let mut emit = |path: &Path| {
            let manifest = path.with_extension("manifest");
            temporaries.push(manifest.clone());
            std::fs::write(path, "library").map_err(|error| error.to_string())?;
            std::fs::write(manifest, "manifest").map_err(|error| error.to_string())
        };
        let first = ensure_library(&placement, "pkg", Fingerprint(1), "so", &mut emit).unwrap();
        age(&first);
        age(&first.with_extension("manifest"));
        let path = ensure_library(&placement, "pkg", Fingerprint(2), "so", &mut emit).unwrap();
        // Each build's manifest has a name of its own, so concurrent builds
        // can't write or rename each other's.
        assert_eq!(temporaries.len(), 2);
        assert_ne!(temporaries[0], temporaries[1]);
        let mut names = std::fs::read_dir(scratch.0.join("cache"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(names, vec![path.with_extension("manifest"), path]);
    }

    /// Makes the file at `path` look unused for longer than [`RECENT_USE`].
    fn age(path: &Path) {
        let past = SystemTime::now() - RECENT_USE - std::time::Duration::from_secs(60 * 60);
        std::fs::File::options()
            .write(true)
            .open(path)
            .and_then(|file| file.set_modified(past))
            .unwrap();
    }

    fn library_placement(scratch: &Scratch) -> Placement {
        Placement {
            read: vec![scratch.0.join("cache")],
            write: vec![Destination {
                directory: scratch.0.join("cache"),
                prune: true,
            }],
        }
    }

    fn write_library(path: &Path) -> Result<(), String> {
        std::fs::write(path, "library").map_err(|error| error.to_string())?;
        std::fs::write(path.with_extension("manifest"), "manifest")
            .map_err(|error| error.to_string())
    }

    #[test]
    fn a_recently_used_library_survives_another_builds_prune() {
        let scratch = Scratch::new();
        let placement = library_placement(&scratch);
        let old =
            ensure_library(&placement, "pkg", Fingerprint(1), "so", &mut write_library).unwrap();
        let new =
            ensure_library(&placement, "pkg", Fingerprint(2), "so", &mut write_library).unwrap();
        assert!(old.is_file() && old.with_extension("manifest").is_file());
        assert!(new.is_file());
    }

    #[test]
    fn a_stale_library_older_than_the_limit_is_removed() {
        let scratch = Scratch::new();
        let placement = library_placement(&scratch);
        let old =
            ensure_library(&placement, "pkg", Fingerprint(1), "so", &mut write_library).unwrap();
        age(&old);
        age(&old.with_extension("manifest"));
        let new =
            ensure_library(&placement, "pkg", Fingerprint(2), "so", &mut write_library).unwrap();
        assert!(!old.exists());
        assert!(!old.with_extension("manifest").exists());
        assert!(new.is_file() && new.with_extension("manifest").is_file());
    }

    #[test]
    fn loading_a_library_marks_it_used() {
        let scratch = Scratch::new();
        let placement = library_placement(&scratch);
        let old =
            ensure_library(&placement, "pkg", Fingerprint(1), "so", &mut write_library).unwrap();
        age(&old);
        let mut unused = |_: &Path| -> Result<(), String> { panic!("the library is cached") };
        let loaded = ensure_library(&placement, "pkg", Fingerprint(1), "so", &mut unused).unwrap();
        assert_eq!(loaded, old);
        assert!(recently_used(&old));
        ensure_library(&placement, "pkg", Fingerprint(2), "so", &mut write_library).unwrap();
        assert!(old.is_file());
    }

    #[test]
    fn a_manifest_waiting_for_its_library_is_not_pruned() {
        // Another build renames its manifest into place before its library.
        let scratch = Scratch::new();
        let placement = library_placement(&scratch);
        let pending = scratch.0.join(format!(
            "cache/{}",
            artifact_name("pkg", Fingerprint(1), "manifest")
        ));
        std::fs::create_dir_all(scratch.0.join("cache")).unwrap();
        std::fs::write(&pending, "manifest").unwrap();
        ensure_library(&placement, "pkg", Fingerprint(2), "so", &mut write_library).unwrap();
        assert!(pending.is_file());
    }

    #[test]
    fn a_library_without_a_manifest_is_not_stored() {
        let scratch = Scratch::new();
        let placement = Placement {
            read: Vec::new(),
            write: vec![Destination {
                directory: scratch.0.join("cache"),
                prune: false,
            }],
        };
        let error = ensure_library(&placement, "pkg", Fingerprint(1), "so", &mut |path| {
            std::fs::write(path, "library").map_err(|error| error.to_string())
        })
        .unwrap_err();
        assert!(error.starts_with("no manifest was written"), "{error}");
        assert_eq!(
            std::fs::read_dir(scratch.0.join("cache")).unwrap().count(),
            0
        );
    }

    #[test]
    fn a_failed_emission_leaves_nothing_behind() {
        let scratch = Scratch::new();
        let placement = Placement {
            read: Vec::new(),
            write: vec![Destination {
                directory: scratch.0.join("cache"),
                prune: false,
            }],
        };
        let error = ensure_object(&placement, "pkg", Fingerprint(1), &mut |_| {
            Err("boom".to_owned())
        })
        .unwrap_err();
        assert_eq!(error, "boom");
        assert_eq!(
            std::fs::read_dir(scratch.0.join("cache")).unwrap().count(),
            0
        );
    }

    #[test]
    fn an_unwritable_destination_falls_through_to_the_next() {
        let scratch = Scratch::new();
        scratch.write("blocker", "a file, not a directory");
        let placement = Placement {
            read: Vec::new(),
            write: vec![
                Destination {
                    directory: scratch.0.join("blocker/inside"),
                    prune: false,
                },
                Destination {
                    directory: scratch.0.join("fallback"),
                    prune: false,
                },
            ],
        };
        let path = ensure_object(&placement, "pkg", Fingerprint(1), &mut |path| {
            std::fs::write(path, "object").map_err(|error| error.to_string())
        })
        .unwrap();
        assert!(path.starts_with(scratch.0.join("fallback")));
    }

    #[test]
    fn two_threads_build_the_same_library_concurrently() {
        let scratch = Scratch::new();
        let cache = scratch.0.join("cache");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let mut handles = Vec::new();
        for id in 0..2 {
            let cache = cache.clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                let placement = Placement {
                    read: vec![cache.clone()],
                    write: vec![Destination {
                        directory: cache,
                        prune: false,
                    }],
                };
                barrier.wait();
                ensure_library(
                    &placement,
                    "closure-m",
                    Fingerprint(9),
                    "dylib",
                    &mut |path| {
                        // Stagger completion slightly so both threads race on rename.
                        if id == 0 {
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                        std::fs::write(path, b"dylib-bytes").map_err(|e| e.to_string())?;
                        std::fs::write(path.with_extension("manifest"), b"manifest-bytes")
                            .map_err(|e| e.to_string())
                    },
                )
                .unwrap()
            }));
        }
        let first = handles.remove(0).join().unwrap();
        let second = handles.remove(0).join().unwrap();
        assert_eq!(first, second);
        assert_eq!(std::fs::read(&first).unwrap(), b"dylib-bytes");
        assert_eq!(
            std::fs::read(first.with_extension("manifest")).unwrap(),
            b"manifest-bytes"
        );
        // No temporary files should remain after both atomic renames settle.
        assert_eq!(std::fs::read_dir(&cache).unwrap().count(), 2);
    }

    #[test]
    fn a_build_waits_for_the_one_holding_the_lock() {
        let scratch = Scratch::new();
        let placement = library_placement(&scratch);
        let building = std::sync::atomic::AtomicUsize::new(0);
        // Each lock opens the file itself, as another process would.
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..20 {
                        let lock = lock_build(&placement, "pkg", Fingerprint(1));
                        assert!(lock.is_some());
                        use std::sync::atomic::Ordering;
                        assert_eq!(building.fetch_add(1, Ordering::SeqCst), 0);
                        std::thread::yield_now();
                        building.fetch_sub(1, Ordering::SeqCst);
                    }
                });
            }
        });
        let left = std::fs::read_dir(&placement.write[0].directory)
            .unwrap()
            .count();
        assert_eq!(left, 0, "the lock file is removed");
    }

    #[test]
    fn macro_fingerprints_depend_on_identity_triple_features_opt_level_and_dependencies() {
        let scratch = Scratch::new();
        scratch.write("dep/src/lib.sta", "pub def x = 1\n");
        scratch.write("app/src/lib.sta", "use dep0.x\npub def main = () => x\n");
        let graph = PackageGraph {
            root: PackageId(1),
            packages: vec![
                package(&scratch, "dep", &[]),
                package(&scratch, "app", &[0]),
            ],
        };
        let lowered = vec![
            LoweredPackage {
                id: PackageId(0),
                name: "dep".to_owned(),
                is_root: false,
                dependencies: Vec::new(),
            },
            LoweredPackage {
                id: PackageId(1),
                name: "app".to_owned(),
                is_root: true,
                dependencies: vec![PackageId(0)],
            },
        ];
        let base_features = ActiveFeatures::new();
        let base = package_macro_fingerprints(
            &graph,
            &base_features,
            &lowered,
            Fingerprint(1),
            "aarch64-apple-darwin",
            "default",
        )
        .unwrap();
        let diff_id = package_macro_fingerprints(
            &graph,
            &base_features,
            &lowered,
            Fingerprint(2),
            "aarch64-apple-darwin",
            "default",
        )
        .unwrap();
        let diff_triple = package_macro_fingerprints(
            &graph,
            &base_features,
            &lowered,
            Fingerprint(1),
            "x86_64-unknown-linux-gnu",
            "default",
        )
        .unwrap();
        let diff_opt = package_macro_fingerprints(
            &graph,
            &base_features,
            &lowered,
            Fingerprint(1),
            "aarch64-apple-darwin",
            "O2",
        )
        .unwrap();
        let mut with_feature = ActiveFeatures::new();
        with_feature.insert(PackageId(1), ["extra".to_owned()].into_iter().collect());
        let diff_feat = package_macro_fingerprints(
            &graph,
            &with_feature,
            &lowered,
            Fingerprint(1),
            "aarch64-apple-darwin",
            "default",
        )
        .unwrap();
        assert_ne!(base[&PackageId(1)], diff_id[&PackageId(1)]);
        assert_ne!(base[&PackageId(1)], diff_triple[&PackageId(1)]);
        assert_ne!(base[&PackageId(1)], diff_opt[&PackageId(1)]);
        assert_ne!(base[&PackageId(1)], diff_feat[&PackageId(1)]);

        // A dependency's change reaches its dependents through its own
        // macro-mode fingerprint; a dependent's change leaves it alone.
        let fingerprints = || {
            package_macro_fingerprints(
                &graph,
                &base_features,
                &lowered,
                Fingerprint(1),
                "aarch64-apple-darwin",
                "default",
            )
            .unwrap()
        };
        scratch.write("dep/src/lib.sta", "pub def x = 2\n");
        let dep_changed = fingerprints();
        assert_ne!(base[&PackageId(0)], dep_changed[&PackageId(0)]);
        assert_ne!(base[&PackageId(1)], dep_changed[&PackageId(1)]);
        scratch.write(
            "app/src/lib.sta",
            "use dep0.x\npub def main = () => x + 1\n",
        );
        let app_changed = fingerprints();
        assert_eq!(dep_changed[&PackageId(0)], app_changed[&PackageId(0)]);
        assert_ne!(dep_changed[&PackageId(1)], app_changed[&PackageId(1)]);

        // A file loaded from memory is hashed by that text, not the disk's.
        let with_edits = |edited: &[(PathBuf, String)]| {
            package_macro_fingerprints_with_sources(
                &graph,
                &base_features,
                &lowered,
                Fingerprint(1),
                "aarch64-apple-darwin",
                "default",
                edited,
            )
            .unwrap()
        };
        let dep_source = scratch.0.join("dep/src/lib.sta");
        let unchanged = with_edits(&[(dep_source.clone(), "pub def x = 2\n".to_owned())]);
        assert_eq!(app_changed, unchanged);
        let edited = with_edits(&[(dep_source, "pub def x = 3\n".to_owned())]);
        assert_ne!(app_changed[&PackageId(0)], edited[&PackageId(0)]);
        assert_ne!(app_changed[&PackageId(1)], edited[&PackageId(1)]);
    }
}
