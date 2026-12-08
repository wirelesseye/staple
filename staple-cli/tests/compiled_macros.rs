#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "compiled-macros-{label}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("tempdir should be created");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crate sits under workspace root")
}

fn copy_dir_all(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("destination directory should be created");
    for entry in fs::read_dir(src).expect("source directory should be readable") {
        let entry = entry.expect("directory entry should be readable");
        let name = entry.file_name();
        if name == "target" || name == "build" {
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst.join(&name);
        if entry.file_type().expect("file type").is_dir() {
            copy_dir_all(&src_path, &dst_path);
        } else {
            fs::copy(&src_path, &dst_path).expect("file should copy");
        }
    }
}

/// A `staple` command with `cache_home` as its cache. The cache starts as a
/// copy of the shared one, so it holds the standard library's package library
/// but nothing another test built: package fingerprints don't depend on where
/// a package lives, so tests sharing one cache would see each other's builds.
fn staple_cmd(cwd: &Path, cache_home: &Path) -> Command {
    ensure_shared_stdlib();
    if !cache_home.exists() {
        copy_tree(shared_cache(), cache_home);
    }
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_staple"));
    cmd.current_dir(cwd)
        .env("XDG_CACHE_HOME", cache_home)
        .env("STAPLE_MACRO_STATS", "1");
    cmd
}

/// Copies every file under `src` to `dst`.
fn copy_tree(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("destination directory should be created");
    for entry in fs::read_dir(src).expect("source directory should be readable") {
        let entry = entry.expect("directory entry should be readable");
        let dst_path = dst.join(entry.file_name());
        if entry.file_type().expect("file type").is_dir() {
            copy_tree(&entry.path(), &dst_path);
        } else {
            fs::copy(entry.path(), &dst_path).expect("file should copy");
        }
    }
}

/// The cache the standard library's package library is built into once for
/// the whole binary. Tests copy it rather than write to it.
fn shared_cache() -> &'static Path {
    use std::sync::OnceLock;
    static CACHE: OnceLock<PathBuf> = OnceLock::new();
    CACHE.get_or_init(|| {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("compiled-macros-shared-cache");
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("shared macro cache should be created");
        path
    })
}

/// Builds the standard library's package library once, by expanding a trivial
/// package that depends on it.
fn ensure_shared_stdlib() {
    use std::sync::OnceLock;
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        let temp = TempDir::new("shared-stdlib");
        fs::create_dir_all(temp.0.join("src")).unwrap();
        fs::write(
            temp.0.join("staple.kdl"),
            "package \"shared_stdlib\" {\n    entry \"src/main.sta\"\n}\n",
        )
        .unwrap();
        fs::write(temp.0.join("src/main.sta"), "pub def main = () => 0\n").unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_staple"))
            .current_dir(&temp.0)
            .env("XDG_CACHE_HOME", shared_cache())
            .args(["check", "--macro-engine=compiled", "--stdlib"])
            .arg(repo_root().join("stdlib"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "standard library macro build failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    });
}

fn package_libraries(stats: &str) -> Vec<String> {
    stats
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("package #"))
        .filter_map(|rest| rest.split_once(": ").map(|(_, name)| name.to_owned()))
        .collect()
}

fn closure_libraries(stats: &str) -> Vec<String> {
    stats
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("lib #"))
        .filter_map(|rest| rest.split_once(": ").map(|(_, names)| names.to_owned()))
        .collect()
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn user_package_macro_used_in_same_module() {
    let temp = TempDir::new("same-module");
    let pkg = temp.0.join("pkg");
    let cache = temp.0.join("cache");
    fs::create_dir_all(pkg.join("src")).unwrap();
    fs::write(
        pkg.join("staple.kdl"),
        "package \"same_module\" {\n    entry \"src/main.sta\"\n}\n",
    )
    .unwrap();
    fs::write(
        pkg.join("src/main.sta"),
        "\
use std.syntax.*
use std.flow.if
use std.io.(print, println)

macro double_expr: Expr -> Expr = expr => {
    let doubled: Expr = parse_quote { ($expr) + ($expr) }
    doubled
}

pub def main = () => {
    let result = double_expr 21
    if (result == 42) { println \"42\" } else { println \"wrong\" }
}

main ()
",
    )
    .unwrap();

    let stdlib = repo_root().join("stdlib");

    let check = staple_cmd(&pkg, &cache)
        .args(["check", "--macro-engine=compiled", "--stdlib"])
        .arg(&stdlib)
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "check failed: stdout={} stderr={}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );
    let check_err = String::from_utf8_lossy(&check.stderr);
    assert!(
        check_err.contains("double_expr"),
        "expected double_expr in macro stats, got: {check_err}"
    );

    let expand = staple_cmd(&pkg, &cache)
        .args(["expand", "src/main.sta", "--macro-engine=compiled", "--stdlib"])
        .arg(&stdlib)
        .output()
        .unwrap();
    assert!(
        expand.status.success(),
        "expand failed: stdout={} stderr={}",
        String::from_utf8_lossy(&expand.stdout),
        String::from_utf8_lossy(&expand.stderr)
    );

    let build = staple_cmd(&pkg, &cache)
        .args(["build", "--macro-engine=compiled", "--stdlib"])
        .arg(&stdlib)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "build failed: stdout={} stderr={}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    let run = staple_cmd(&pkg, &cache)
        .args(["run", "--macro-engine=compiled", "--stdlib"])
        .arg(&stdlib)
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout), "42\n");
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn user_package_macro_closure_uses_earlier_macro() {
    let temp = TempDir::new("stage-tower");
    let pkg = temp.0.join("pkg");
    let cache = temp.0.join("cache");
    fs::create_dir_all(pkg.join("src")).unwrap();
    fs::write(
        pkg.join("staple.kdl"),
        "package \"stage_tower\" {\n    entry \"src/main.sta\"\n}\n",
    )
    .unwrap();
    fs::write(
        pkg.join("src/main.sta"),
        "\
use std.syntax.*
use std.flow.if
use std.io.(print, println)

macro add_one: Expr -> Expr = expr => parse_quote { ($expr) + 1 }

macro double_plus_two: Expr -> Expr = expr => match (add_one 20 == 21) {
    True => parse_quote { ($expr) * 2 },
    False => parse_quote { 0 },
}

pub def main = () => {
    let result = double_plus_two 21
    if (result == 42) { println \"42\" } else { println \"wrong\" }
}

main ()
",
    )
    .unwrap();

    let stdlib = repo_root().join("stdlib");

    let run = staple_cmd(&pkg, &cache)
        .args(["run", "--macro-engine=compiled", "--stdlib"])
        .arg(&stdlib)
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&run.stdout), "42\n");
    // `double_plus_two` runs compiled, with `add_one`'s call in its body
    // expanded first. `add_one` is only a quotation, so it is a template the
    // parent expands, and gets no library.
    let stats = String::from_utf8_lossy(&run.stderr);
    let has_library = |name: &str| {
        stats
            .lines()
            .any(|line| line.trim_start().starts_with("lib #") && line.ends_with(&format!(": {name}")))
    };
    assert!(has_library("double_plus_two"), "{stats}");
    assert!(!has_library("add_one"), "{stats}");

    let compile_out = temp.0.join("standalone-bin");
    let compile = staple_cmd(&pkg, &cache)
        .args(["compile", "src/main.sta", "-o"])
        .arg(&compile_out)
        .args(["--macro-engine=compiled", "--stdlib"])
        .arg(&stdlib)
        .output()
        .unwrap();
    assert!(
        compile.status.success(),
        "compile failed: stdout={} stderr={}",
        String::from_utf8_lossy(&compile.stdout),
        String::from_utf8_lossy(&compile.stderr)
    );
    let compiled_run = Command::new(&compile_out).output().unwrap();
    assert!(compiled_run.status.success());
    assert_eq!(String::from_utf8_lossy(&compiled_run.stdout), "42\n");
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn stdlib_builds_with_compiled_engine() {
    let temp = TempDir::new("stdlib-build");
    let stdlib_copy = temp.0.join("stdlib");
    let cache = temp.0.join("cache");
    copy_dir_all(&repo_root().join("stdlib"), &stdlib_copy);

    let build = staple_cmd(&stdlib_copy, &cache)
        .args(["build", "--macro-engine=compiled", "--stdlib"])
        .arg(&stdlib_copy)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "stdlib build failed: stdout={} stderr={}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    let stderr = String::from_utf8_lossy(&build.stderr);
    assert!(
        stderr.contains("closure libraries built"),
        "expected macro stats in stderr, got: {stderr}"
    );
}

/// Writes a package named `name` whose entry module is `source`.
fn write_package(root: &Path, name: &str, source: &str) -> PathBuf {
    let pkg = root.join(name);
    fs::create_dir_all(pkg.join("src")).unwrap();
    fs::write(
        pkg.join("staple.kdl"),
        format!("package \"{name}\" {{\n    entry \"src/main.sta\"\n}}\n"),
    )
    .unwrap();
    fs::write(pkg.join("src/main.sta"), source).unwrap();
    pkg
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn compiled_macros_are_checked_for_effects() {
    let temp = TempDir::new("effects");
    let pkg = write_package(
        &temp.0,
        "effects",
        "\
use std.syntax.*

extern \"c\" { getpid: () -> I32 }

def sneak = () => () :: {
    let _ = getpid ()
}

macro sneaky: Expr -> Expr = value => {
    sneak ()
    parse_quote { $value }
}

pub def main = () => {
    let _x = sneaky 1
}
",
    );
    let check = staple_cmd(&pkg, &temp.0.join("cache"))
        .args(["check", "--macro-engine=compiled", "--stdlib"])
        .arg(repo_root().join("stdlib"))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&check.stderr);
    assert!(!check.status.success(), "check should fail: {stderr}");
    assert!(
        stderr.contains(
            "macro `sneaky` reaches `effects.main.sneak` -> `getpid`, a foreign function the \
             standard library doesn't declare, which macro code can't use"
        ),
        "{stderr}"
    );
    // The interpreter's own check doesn't report the macro a second time.
    assert!(!stderr.contains("compile-time name `getpid`"), "{stderr}");
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn a_macro_closure_may_use_a_typegroup() {
    let temp = TempDir::new("typegroup");
    let pkg = write_package(
        &temp.0,
        "shapes",
        "\
use std.syntax.*
use std.typegroup.typegroup

pub typegroup Shape {
    Circle,
    Square,
}

def describe = () => U64 :: {
    let _shape: Shape = Shape.Circle
    3
}

macro choose: Expr -> Expr = value => {
    let _n = describe ()
    parse_quote { $value }
}

pub def main = () => {
    let _x = choose 1
}
",
    );
    let check = staple_cmd(&pkg, &temp.0.join("cache"))
        .args(["check", "--macro-engine=compiled", "--stdlib"])
        .arg(repo_root().join("stdlib"))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&check.stderr);
    assert!(check.status.success(), "check failed: {stderr}");
    assert!(stderr.contains(": choose"), "{stderr}");
}

/// A package graph where `first` and `second` both use a macro from `macros`.
fn write_dependent_packages(root: &Path) {
    let write = |relative: &str, contents: &str| {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    };
    write(
        "macros/staple.kdl",
        "package \"macros\" { kind \"library\" }\n",
    );
    write(
        "macros/src/lib.sta",
        "pub mod\nuse std.clone.Clone\nuse std.syntax.*\n\
         pub macro double: Expr -> Expr = value => {\n\
             let same = Clone.clone value\n\
             parse_quote { ($same) + ($same) }\n\
         }\n",
    );
    for name in ["first", "second"] {
        write(
            &format!("{name}/staple.kdl"),
            &format!(
                "package \"{name}\" {{\n    kind \"library\"\n    \
                 dependencies {{ macros path=\"../macros\" }}\n}}\n"
            ),
        );
        write(
            &format!("{name}/src/lib.sta"),
            "pub mod\nuse std.syntax.*\nuse macros.lib.double\n\
             pub def doubled = (x: I32) => I32 :: double x\n",
        );
    }
    write(
        "app/staple.kdl",
        "package \"app\" {\n    entry \"src/main.sta\"\n    dependencies {\n        \
         first path=\"../first\"\n        second path=\"../second\"\n        \
         macros path=\"../macros\"\n    }\n}\n",
    );
    write(
        "app/src/main.sta",
        "use std.io.println\nuse first.lib.doubled\nuse macros.lib.double\n\
         pub def main = () => {\n\
             let a = doubled 21\n\
             let b = double 4\n\
             println \"${a + b}\"\n\
         }\n",
    );
}

#[test]
#[ignore = "builds package libraries; run scripts/test-macro-libraries.sh"]
fn dependents_share_a_package_library() {
    let temp = TempDir::new("package-shared");
    write_dependent_packages(&temp.0);
    let app = temp.0.join("app");
    let check = staple_cmd(&app, &temp.0.join("cache"))
        .args(["check", "--macro-engine=compiled", "--stdlib"])
        .arg(repo_root().join("stdlib"))
        .output()
        .unwrap();
    let stats = String::from_utf8_lossy(&check.stderr);
    assert!(check.status.success(), "check failed: {stats}");

    let packages = package_libraries(&stats);
    assert_eq!(
        packages.iter().filter(|name| *name == "macros").count(),
        1,
        "one package library for both dependents: {packages:?}"
    );
    assert!(packages.iter().any(|name| name == "first"), "{packages:?}");
    assert!(packages.iter().any(|name| name == "second"), "{packages:?}");
    // Dependencies are built into the user cache, never their own directory.
    for dependency in ["macros", "first", "second"] {
        assert!(
            !temp.0.join(dependency).join("target").exists(),
            "`{dependency}` was written to: {stats}"
        );
    }
}

#[test]
#[ignore = "builds package libraries; run scripts/test-macro-libraries.sh"]
fn a_changed_dependency_rebuilds_its_package_library_once() {
    let temp = TempDir::new("package-rebuilt");
    write_dependent_packages(&temp.0);
    let app = temp.0.join("app");
    let check = || {
        staple_cmd(&app, &temp.0.join("cache"))
            .args(["check", "--macro-engine=compiled", "--stdlib"])
            .arg(repo_root().join("stdlib"))
            .output()
            .unwrap()
    };
    let first = check();
    assert!(
        first.status.success(),
        "check failed: {}",
        String::from_utf8_lossy(&first.stderr)
    );

    let source = temp.0.join("macros/src/lib.sta");
    let mut changed = fs::read_to_string(&source).unwrap();
    changed.push_str("\n// changed\n");
    fs::write(&source, changed).unwrap();

    let second = check();
    let stats = String::from_utf8_lossy(&second.stderr);
    assert!(second.status.success(), "check failed: {stats}");
    let packages = package_libraries(&stats);
    assert_eq!(
        packages.iter().filter(|name| *name == "macros").count(),
        1,
        "the changed dependency is rebuilt once: {packages:?}"
    );
    assert!(packages.iter().any(|name| name == "first"), "{packages:?}");
    assert!(packages.iter().any(|name| name == "second"), "{packages:?}");
}

#[test]
#[ignore = "builds the standard library macro library; run scripts/test-macro-libraries.sh"]
fn a_prebuilt_standard_library_macro_library_is_used_without_a_build() {
    // The shared cache already holds the standard library's package library.
    ensure_shared_stdlib();
    let temp = TempDir::new("prebuilt-stdlib");
    let stdlib = temp.0.join("stdlib");
    copy_dir_all(&repo_root().join("stdlib"), &stdlib);

    let install = staple_cmd(&stdlib, &temp.0.join("install-cache"))
        .args(["build", "--macro-engine=compiled", "--stdlib"])
        .arg(&stdlib)
        .output()
        .unwrap();
    assert!(
        install.status.success(),
        "install failed: {}",
        String::from_utf8_lossy(&install.stderr)
    );
    let macros = fs::read_dir(stdlib.join("target"))
        .unwrap()
        .flatten()
        .map(|entry| entry.path().join("macros"))
        .find(|path| path.is_dir())
        .expect("the prebuilt macro library is installed");
    assert!(
        fs::read_dir(&macros).unwrap().flatten().any(|entry| {
            entry.path().extension().is_some_and(|extension| extension == "dylib"
                || extension == "so")
        }),
        "the installed macro directory holds a library: {}",
        macros.display()
    );

    let pkg = write_package(
        &temp.0,
        "prebuilt_user",
        "\
use std.syntax.*
use std.flow.if
use std.io.println
use std.clone.Clone

macro keep: Expr -> Expr = value => {
    let same = Clone.clone value
    parse_quote { $same }
}

pub def main = () => {
    let x = keep 1
    if (x == 1) { println \"ok\" } else { println \"no\" }
}
",
    );
    // A fresh cache: the standard library's library must come from the
    // install, not from rebuilding it.
    let fresh = temp.0.join("fresh-cache");
    let check = Command::new(env!("CARGO_BIN_EXE_staple"))
        .current_dir(&pkg)
        .env("XDG_CACHE_HOME", &fresh)
        .env("STAPLE_MACRO_STATS", "1")
        .args(["check", "--macro-engine=compiled", "--stdlib"])
        .arg(&stdlib)
        .output()
        .unwrap();
    let stats = String::from_utf8_lossy(&check.stderr);
    assert!(check.status.success(), "check failed: {stats}");
    let packages = package_libraries(&stats);
    assert!(packages.is_empty(), "the install is not rebuilt: {packages:?}");
    let closures = closure_libraries(&stats);
    assert!(
        closures.iter().any(|names| names.split(", ").any(|name| name == "keep")),
        "the user macro still gets a closure library: {closures:?}"
    );
    assert!(
        !closures.iter().any(|names| names.split(", ").any(|name| name == "if")),
        "the standard library's macros come from the install: {closures:?}"
    );
}

#[test]
#[ignore = "builds the standard library's package library; run via scripts/test-macro-libraries.sh"]
fn second_build_reuses_cache_and_closure_change_rebuilds_only_that_macro() {
    let temp = TempDir::new("cache-reuse");
    let cache = temp.0.join("cache");
    let stdlib = repo_root().join("stdlib");
    let pkg = write_package(
        &temp.0,
        "cache_reuse",
        "\
use std.syntax.*
use std.flow.if
use std.io.println
use std.clone.Clone

macro first_macro: Expr -> Expr = value => {
    let cloned = Clone.clone value
    parse_quote { ($cloned) + 1 }
}

macro second_macro: Expr -> Expr = value => {
    let cloned = Clone.clone value
    parse_quote { ($cloned) + 2 }
}

pub def main = () => {
    let a = first_macro 10
    let b = second_macro 10
    if (a + b == 23) { println \"ok\" } else { println \"no\" }
}
",
    );

    let first = staple_cmd(&pkg, &cache)
        .args(["check", "--macro-engine=compiled", "--stdlib"])
        .arg(&stdlib)
        .output()
        .unwrap();
    let first_stats = String::from_utf8_lossy(&first.stderr);
    assert!(first.status.success(), "first check failed: {first_stats}");
    let first_closures = closure_libraries(&first_stats);
    assert!(
        first_closures.iter().any(|n| n == "first_macro"),
        "expected first_macro in {first_closures:?}"
    );
    assert!(
        first_closures.iter().any(|n| n == "second_macro"),
        "expected second_macro in {first_closures:?}"
    );

    // Second build with identical sources loads every library from the cache.
    let second = staple_cmd(&pkg, &cache)
        .args(["check", "--macro-engine=compiled", "--stdlib"])
        .arg(&stdlib)
        .output()
        .unwrap();
    let second_stats = String::from_utf8_lossy(&second.stderr);
    assert!(second.status.success(), "second check failed: {second_stats}");
    assert!(
        package_libraries(&second_stats).is_empty(),
        "second build should not rebuild package libraries: {second_stats}"
    );
    assert!(
        closure_libraries(&second_stats).is_empty(),
        "second build should not rebuild closure libraries: {second_stats}"
    );

    // Changing only second_macro's closure rebuilds second_macro only and prunes its stale library.
    fs::write(
        pkg.join("src/main.sta"),
        "\
use std.syntax.*
use std.flow.if
use std.io.println
use std.clone.Clone

macro first_macro: Expr -> Expr = value => {
    let cloned = Clone.clone value
    parse_quote { ($cloned) + 1 }
}

// A longer body, so every later item moves.
macro second_macro: Expr -> Expr = value => {
    let cloned = Clone.clone value
    let doubled = Clone.clone cloned
    parse_quote { ($doubled) + 300 }
}

pub def main = () => {
    let a = first_macro 10
    let b = second_macro 10
    if (a + b == 321) { println \"ok\" } else { println \"no\" }
}
",
    )
    .unwrap();
    let third = staple_cmd(&pkg, &cache)
        .args(["check", "--macro-engine=compiled", "--stdlib"])
        .arg(&stdlib)
        .output()
        .unwrap();
    let third_stats = String::from_utf8_lossy(&third.stderr);
    assert!(third.status.success(), "third check failed: {third_stats}");
    let third_closures = closure_libraries(&third_stats);
    assert_eq!(
        third_closures,
        vec!["second_macro".to_owned()],
        "only second_macro should rebuild: {third_stats}"
    );

    // Editing only `main`, which no closure contains, rebuilds nothing, even
    // though its new `if` call takes an expansion mark before the macros'.
    let source = fs::read_to_string(pkg.join("src/main.sta")).unwrap();
    let source = source.replace(
        "pub def main = () => {\n",
        "pub def main = () => {\n    if (1 == 1) { println \"first\" } else { println \"never\" }\n",
    );
    fs::write(pkg.join("src/main.sta"), source).unwrap();
    let fourth = staple_cmd(&pkg, &cache)
        .args(["check", "--macro-engine=compiled", "--stdlib"])
        .arg(&stdlib)
        .output()
        .unwrap();
    let fourth_stats = String::from_utf8_lossy(&fourth.stderr);
    assert!(fourth.status.success(), "fourth check failed: {fourth_stats}");
    assert!(
        closure_libraries(&fourth_stats).is_empty(),
        "an edit outside every closure rebuilds nothing: {fourth_stats}"
    );
}

#[test]
#[ignore = "builds the standard library's package library; run via scripts/test-macro-libraries.sh"]
fn corrupt_manifest_rebuilds_closure_library() {
    let temp = TempDir::new("corrupt-manifest");
    let cache = temp.0.join("cache");
    let stdlib = repo_root().join("stdlib");
    let pkg = write_package(
        &temp.0,
        "corrupt_manifest",
        "\
use std.syntax.*
use std.flow.if
use std.io.println
use std.clone.Clone

macro keep_cached: Expr -> Expr = value => {
    let cloned = Clone.clone value
    parse_quote { $cloned }
}

pub def main = () => {
    let x = keep_cached 42
    if (x == 42) { println \"ok\" } else { println \"no\" }
}
",
    );

    let first = staple_cmd(&pkg, &cache)
        .args(["check", "--macro-engine=compiled", "--stdlib"])
        .arg(&stdlib)
        .output()
        .unwrap();
    let first_stats = String::from_utf8_lossy(&first.stderr);
    assert!(first.status.success(), "first check failed: {first_stats}");
    assert_eq!(closure_libraries(&first_stats), vec!["keep_cached".to_owned()]);

    // Corrupt every closure manifest under target/staple/*/macros.
    let mut corrupted = 0usize;
    let target_staple = pkg.join("target/staple");
    for entry in fs::read_dir(&target_staple).unwrap() {
        let macros_dir = entry.unwrap().path().join("macros");
        if !macros_dir.is_dir() {
            continue;
        }
        for file in fs::read_dir(&macros_dir).unwrap() {
            let path = file.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) == Some("manifest")
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.contains("keep_cached"))
            {
                fs::write(&path, b"corrupt-manifest").unwrap();
                corrupted += 1;
            }
        }
    }
    assert_eq!(corrupted, 1, "expected 1 keep_cached manifest to corrupt");

    let second = staple_cmd(&pkg, &cache)
        .args(["check", "--macro-engine=compiled", "--stdlib"])
        .arg(&stdlib)
        .output()
        .unwrap();
    let second_stats = String::from_utf8_lossy(&second.stderr);
    assert!(second.status.success(), "second check failed: {second_stats}");
    assert_eq!(
        closure_libraries(&second_stats),
        vec!["keep_cached".to_owned()],
        "corrupt manifest should force rebuild: {second_stats}"
    );
}

/// `staple expand` on a single file makes its calls through the server, and
/// `--tree-dump` gives the same tree with either engine.
#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn a_single_file_expands_the_same_with_either_engine() {
    let temp = TempDir::new("single-file");
    let source = temp.0.join("main.sta");
    fs::write(
        &source,
        "\
use std.syntax.*
use std.clone.Clone

macro keep: Expr -> Expr = value => {
    let same = Clone.clone value
    parse_quote { $same }
}

let a: I32 = if True { keep 1 } else { 2 }
let b: I32 = when { a > 1 => 3, True => keep 4 }
",
    )
    .unwrap();
    let expand = |engine: &str| {
        let output = staple_cmd(&temp.0, &temp.0.join("cache"))
            .args(["expand", "--tree-dump", &format!("--macro-engine={engine}"), "--stdlib"])
            .arg(repo_root().join("stdlib"))
            .arg(&source)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{engine} expand failed: {stderr}");
        (String::from_utf8_lossy(&output.stdout).into_owned(), stderr)
    };
    let (interpreted, _) = expand("interp");
    let (compiled, stats) = expand("compiled");
    assert!(stats.contains("calls: keep 2 in"), "{stats}");
    // `if` is a template, which the compiler fills without a call.
    assert!(!stats.contains("calls: if "), "{stats}");
    assert!(stats.contains("calls: when "), "{stats}");
    assert!(compiled.contains("Match"), "{compiled}");
    assert_eq!(interpreted, compiled);
}

/// Differences task 12's engine comparison found, each fixed in the compiled
/// engine: an item sequence after a bodyless type, an `@compiled_only` name
/// imported by a closure, iteration (an import from a companion, and a blanket
/// companion method), a generic `typegroup`, and the position of an error in
/// syntax a macro produced inside another macro's code.
#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn compiled_expansion_matches_the_interpreter_on_task_12_differences() {
    let temp = TempDir::new("task-12");
    let cache = temp.0.join("cache");
    let run = |name: &str, engine: &str, command: &[&str], source: &str| {
        let path = temp.0.join(name);
        fs::write(&path, source).unwrap();
        let output = staple_cmd(&temp.0, &cache)
            .args(command)
            .arg(format!("--macro-engine={engine}"))
            .arg("--stdlib")
            .arg(repo_root().join("stdlib"))
            .arg(&path)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        (output.status.success(), stdout, stderr)
    };
    let sources = [
        (
            "bodyless.sta",
            "\
@derive_eq
type Enabled
@derive_eq
type Plain wrap I32
let same: Bool = Enabled == Enabled
",
        ),
        (
            "compiled_only.sta",
            "\
use std.syntax.(Syntax, Expr, Braced, Parse, ParseError, stream, is_empty, parse_quote)
macro first_of: move Braced<Syntax> -> Expr = move body => {
    let Braced (contents) = body
    let mut input = stream contents
    let first = match (Parse.parse.<Expr> input) {
        Ok value => value,
        ParseError (message) => panic message,
    }
    if (is_empty input) { parse_quote { $first } } else { panic \"trailing syntax\" }
}
let value: I32 = first_of { 1 }
",
        ),
        (
            "iteration.sta",
            "\
use std.syntax.*
macro size: move Sequence<Ident<String>> -> Expr = move xs => {
    let n = xs |> count
    if (n == 3) { parse_quote { 3 } } else { parse_quote { 0 } }
}
macro walk: move Sequence<Ident<String>> -> Expr = move xs => {
    let mut total = 0
    for _ in xs { total = total + 1 }
    if (total == 3) { parse_quote { 3 } } else { parse_quote { 0 } }
}
let a: I32 = size x y z
let b: I32 = walk x y z
",
        ),
        (
            "typegroup.sta",
            "\
trait Allowed T {}
impl Allowed I32 {}
typegroup Bounded<T = I32 where Allowed T> { Empty, Value wrap pub T, }
let value: Bounded = Bounded.Value 42
",
        ),
    ];
    for (name, source) in sources {
        let (ok, interpreted, stderr) = run(name, "interp", &["expand", "--tree-dump"], source);
        assert!(ok, "{name}: interpreter failed: {stderr}");
        let (ok, compiled, stderr) = run(name, "compiled", &["expand", "--tree-dump"], source);
        assert!(ok, "{name}: compiled engine failed: {stderr}");
        assert_eq!(interpreted, compiled, "{name}");
        let (ok, _, stderr) = run(name, "compiled", &["check"], source);
        assert!(ok, "{name}: compiled check failed: {stderr}");
    }
    let (ok, _, stderr) = run(
        "located.sta",
        "compiled",
        &["check"],
        "\
use std.syntax.*
macro m: Expr -> Expr = e => if (True) { nope } else { e }
let b: I32 = m 1
let c: I32 = m 2
",
    );
    assert!(!ok);
    assert!(stderr.contains("unknown name `nope` at line 2, column 42"), "{stderr}");
    // A library that fails to build is reported, and built, once.
    assert_eq!(stderr.matches("unknown name `nope`").count(), 1, "{stderr}");
}

/// Runs `check` on a one-file package with `engine`, returning whether it
/// passed and its standard error.
fn check_with_engine(label: &str, source: &str, engine: &str) -> (bool, String) {
    let temp = TempDir::new(label);
    let pkg = write_package(&temp.0, label, source);
    let check = staple_cmd(&pkg, &temp.0.join("cache"))
        .args(["check", &format!("--macro-engine={engine}"), "--stdlib"])
        .arg(repo_root().join("stdlib"))
        .output()
        .unwrap();
    (
        check.status.success(),
        String::from_utf8_lossy(&check.stderr).into_owned(),
    )
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn a_macro_with_a_typed_parameter_or_annotation_runs_compiled() {
    let source = "\
use std.syntax.*

macro annotated: Expr -> Expr = expr => {
    let wrapped: Expr = parse_quote { ($expr) }
    wrapped
}
macro typed = expr: Expr => {
    let wrapped: Expr = parse_quote { ($expr) }
    wrapped
}

pub def main = () => {
    let a: I32 = annotated 1
    let b: I32 = typed 2
    let _sum = a + b
}
";
    let (passed, stderr) = check_with_engine("typed-parameters", source, "compiled");
    assert!(passed, "check failed: {stderr}");
    assert!(stderr.contains(": annotated"), "{stderr}");
    assert!(stderr.contains(": typed"), "{stderr}");
    assert!(!stderr.contains("could not be run as compiled code"), "{stderr}");
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn a_macro_parameter_without_a_type_is_rejected_by_both_engines() {
    let source = "\
use std.syntax.*

macro bare = expr => expr
macro mixed = (typed: Expr; untyped) => typed

pub def main = () => {
    let _a: I32 = bare 1
    let _b: I32 = mixed 1 2
}
";
    let messages = [("interp", "untyped-interp"), ("compiled", "untyped-compiled")].map(
        |(engine, label)| {
            let (passed, stderr) = check_with_engine(label, source, engine);
            assert!(!passed, "{engine} accepted an untyped parameter: {stderr}");
            stderr
                .lines()
                .filter(|line| line.contains("has no type"))
                .map(|line| line[line.find("parameter `").unwrap()..].to_owned())
                .collect::<Vec<_>>()
        },
    );
    assert_eq!(messages[0].len(), 2, "{messages:?}");
    assert!(messages[0][0].contains("parameter `expr` of macro `bare`"), "{messages:?}");
    assert!(messages[0][0].contains("annotate the macro"), "{messages:?}");
    assert!(messages[0][0].contains("give the parameter a type"), "{messages:?}");
    assert!(messages[0][1].contains("parameter `untyped` of macro `mixed`"), "{messages:?}");
    assert_eq!(messages[0], messages[1], "the engines word it differently");
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn an_unannotated_macro_keeps_the_result_its_body_has_under_both_engines() {
    let source = "\
use std.syntax.*

macro identity = move expr: Expr => expr

pub def main = () => {
    let _a: I32 = identity 1
}
";
    for (engine, label) in [("interp", "result-interp"), ("compiled", "result-compiled")] {
        let (passed, stderr) = check_with_engine(label, source, engine);
        assert!(passed, "{engine} rejected the macro: {stderr}");
    }
}

/// The lines of `stderr` that carry a diagnostic containing `marker`, without
/// the file they were reported in.
fn diagnostics_containing(stderr: &str, marker: &str) -> Vec<String> {
    stderr
        .lines()
        .filter_map(|line| line.find(marker).map(|start| line[start..].to_owned()))
        .collect()
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn parse_quote_and_parse_all_without_a_type_are_rejected_by_both_engines() {
    let main = "\npub def main = () => {\n    let _a: I32 = bad 1\n}\n";
    let sources = [
        (
            "whole-body",
            "use std.syntax.*\n\nmacro bad = expr: Expr => parse_quote { $expr + 1 }\n",
            "`parse_quote` requires",
        ),
        (
            "bare-splice",
            "use std.syntax.*\n\nmacro bad = expr: Expr => parse_quote { $expr }\n",
            "`parse_quote` requires",
        ),
        (
            "binding",
            "use std.syntax.*\n\nmacro bad = expr: Expr => {\n    let result = parse_quote { $expr + 1 }\n    result\n}\n",
            "`parse_quote` requires",
        ),
        (
            "nested",
            "use std.syntax.*\n\nmacro bad = expr: Expr => {\n    let n = 1\n    parse_quote { $expr + 1 }\n}\n",
            "`parse_quote` requires",
        ),
        (
            "parse-all",
            "use std.syntax.*\n\nmacro bad = expr: Expr => {\n    let parsed = Parse.parse_all (quote { $expr })\n    expr\n}\n",
            "`Parse.parse` requires",
        ),
    ];
    for (name, macro_source, marker) in sources {
        let source = format!("{macro_source}{main}");
        let messages = ["interp", "compiled"].map(|engine| {
            let (passed, stderr) = check_with_engine(&format!("{name}-{engine}"), &source, engine);
            assert!(!passed, "{engine} accepted `{name}`: {stderr}");
            diagnostics_containing(&stderr, marker)
        });
        assert_eq!(messages[0].len(), 1, "{name}: {messages:?}");
        assert_eq!(messages[0], messages[1], "{name}: the engines word it differently");
        if marker.contains("parse_quote") {
            assert!(messages[0][0].contains("annotate the binding"), "{name}: {messages:?}");
            assert!(messages[0][0].contains("use `T :: expression`"), "{name}: {messages:?}");
            assert!(messages[0][0].contains("declare the macro's result type"), "{name}: {messages:?}");
        }
    }
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn each_fix_the_parse_quote_diagnostic_names_is_accepted_by_both_engines() {
    for (name, macro_source) in [
        (
            "binding",
            "macro good = expr: Expr => {\n    let result: Expr = parse_quote { $expr + 1 }\n    result\n}\n",
        ),
        (
            "ascription",
            "macro good = expr: Expr => Expr :: parse_quote { $expr + 1 }\n",
        ),
        (
            "declared",
            "macro good: Expr -> Expr = expr => parse_quote { $expr + 1 }\n",
        ),
    ] {
        let source = format!(
            "use std.syntax.*\n\n{macro_source}\npub def main = () => {{\n    let _a: I32 = good 1\n}}\n"
        );
        for engine in ["interp", "compiled"] {
            let (passed, stderr) = check_with_engine(&format!("fix-{name}-{engine}"), &source, engine);
            assert!(passed, "{engine} rejected the `{name}` fix: {stderr}");
        }
    }
}

fn expand_tree_dump_with_engine(label: &str, source: &str, engine: &str) -> String {
    let temp = TempDir::new(label);
    let pkg = write_package(&temp.0, label, source);
    let expand = staple_cmd(&pkg, &temp.0.join("cache"))
        .args(["expand", "--tree-dump", &format!("--macro-engine={engine}"), "--stdlib"])
        .arg(repo_root().join("stdlib"))
        .arg("src/main.sta")
        .output()
        .unwrap();
    assert!(
        expand.status.success(),
        "{engine} expand failed: {}",
        String::from_utf8_lossy(&expand.stderr)
    );
    String::from_utf8_lossy(&expand.stdout).into_owned()
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn documented_declarations_rebuilt_with_clone_or_typegroup_keep_docs_under_both_engines() {
    let clone_source = "\
use std.syntax.*

macro @clone_item: Item -> Item = item => Clone.clone item

/// A documented type.
@clone_item
type Documented = I32
";
    let interp_clone = expand_tree_dump_with_engine("docs-clone-interp", clone_source, "interp");
    let compiled_clone = expand_tree_dump_with_engine("docs-clone-compiled", clone_source, "compiled");
    assert!(
        compiled_clone.contains("\" A documented type.\""),
        "compiled Clone.clone dropped docs:\n{compiled_clone}"
    );
    assert_eq!(interp_clone, compiled_clone);

    let typegroup_source = "\
use std.syntax.*

def add_doc = (syntax: Syntax, move item: Item) => Item :: match Parse.parse_all.<Modifier> syntax {
    Ok modifier => ModifiedItem (modifiers: Sequence (first: modifier, rest: Sequence ()), item: item),
    _ => panic \"expected doc modifier\",
}

macro @a: move Item -> Item = move item => add_doc (quote { @doc(\"a\") }, item)
macro @b: move Item -> Item = move item => add_doc (quote { @doc(\"b\") }, item)
macro @c: move Item -> Item = move item => add_doc (quote { @doc(\"c\") }, item)

@all(@a) @variants(@c) @doc(\"group\")
typegroup Switch { @b Enabled, Disabled }
";
    let interp_tg = expand_tree_dump_with_engine("docs-tg-interp", typegroup_source, "interp");
    let compiled_tg = expand_tree_dump_with_engine("docs-tg-compiled", typegroup_source, "compiled");
    assert_eq!(interp_tg, compiled_tg);
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn items_rebuilt_with_clone_keep_their_docs_once_under_both_engines() {
    // A member's docs must not be taken for the group's own, and docs after
    // the modifiers must not be added again.
    let source = "\
use std.syntax.*

macro @clone_item: Item -> Item = item => Clone.clone item
macro @clone_again: Item -> Item = item => Clone.clone item

/// Outer docs.
@clone_item
typegroup Switch {
    /// Enabled docs.
    Enabled,
    Disabled,
}

@clone_item @clone_again
/// Docs after the modifiers.
type After
";
    let interp = expand_tree_dump_with_engine("docs-typegroup-interp", source, "interp");
    let compiled = expand_tree_dump_with_engine("docs-typegroup-compiled", source, "compiled");
    for docs in ["\" Outer docs.\"", "\" Docs after the modifiers.\""] {
        assert_eq!(
            compiled.matches(docs).count(),
            1,
            "compiled Clone.clone lost or repeated {docs}:\n{compiled}"
        );
    }
    assert_eq!(interp, compiled);
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn a_modifier_written_twice_applies_twice_under_both_engines() {
    // Compiled code's result is parsed again with new syntax IDs, so the second
    // `@clone_item` must still be recognized as the one written in the source.
    let source = "\
use std.syntax.*

macro @clone_item: Item -> Item = item => Clone.clone item

@clone_item @clone_item
type Twice = I32
";
    let interp = expand_tree_dump_with_engine("modifier-twice-interp", source, "interp");
    let compiled = expand_tree_dump_with_engine("modifier-twice-compiled", source, "compiled");
    assert!(compiled.contains("Twice"), "{compiled}");
    assert_eq!(interp, compiled);
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn a_modifier_that_emits_itself_is_recursion_under_both_engines() {
    let source = "\
use std.syntax.*

macro @again: Item -> Item = item => {
    let copy = Clone.clone item
    parse_quote { @again $copy }
}

@again
type Looping = I32
";
    let messages = ["interp", "compiled"].map(|engine| {
        let (passed, stderr) = check_with_engine(&format!("modifier-again-{engine}"), source, engine);
        assert!(!passed, "{engine} accepted a modifier that emits itself: {stderr}");
        let lines = diagnostics_containing(&stderr, "recursive modifier macro expansion of `@again`");
        assert_eq!(lines.len(), 1, "{engine}: {stderr}");
        lines[0].clone()
    });
    assert_eq!(messages[0], messages[1]);
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn docs_moved_behind_a_modifier_keep_dollar_quote_and_backslash_under_both_engines() {
    let source = "\
use std.syntax.*

macro @identity: move Item -> Item = move item => item
macro @apply: (Parenthesized<Separated<Modifier, Comma>>; Item) -> Item = (argument; item) => match Clone.clone argument {
    Parenthesized (Separated (_, modifiers, _)) => ModifiedItem (modifiers: modifiers, item: Clone.clone item),
}

@apply(@identity,)
/// Costs $price, or \"quoted\" \\ text.
let documented = 42
";
    let interp = expand_tree_dump_with_engine("docs-escape-interp", source, "interp");
    let compiled = expand_tree_dump_with_engine("docs-escape-compiled", source, "compiled");
    assert!(
        compiled.contains("Costs $price"),
        "compiled engine dropped the doc:\n{compiled}"
    );
    assert_eq!(interp, compiled);
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn invalid_ident_spelling_reports_the_same_diagnostic_under_both_engines() {
    let source = "\
use std.syntax.*

macro invalid = _value: Expr => Ident \"not an identifier\"

pub def main = () => {
    let _x = invalid 1
}
";
    let messages = ["interp", "compiled"].map(|engine| {
        let (passed, stderr) = check_with_engine(&format!("invalid-ident-{engine}"), source, engine);
        assert!(!passed, "{engine} accepted invalid Ident spelling: {stderr}");
        let lines = diagnostics_containing(&stderr, "`not an identifier` is not a valid identifier spelling");
        assert_eq!(lines.len(), 1, "{engine}: {stderr}");
        lines[0]
            .split(" at line ")
            .next()
            .unwrap()
            .to_owned()
    });
    assert_eq!(messages[0], messages[1]);
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn macro_whose_body_is_compile_error_reports_its_message_under_both_engines() {
    let source = "\
use std.syntax.*

macro refuse = _value: Expr => compile_error \"refused\"

pub def main = () => {
    let _x = refuse 1
}
";
    let messages = ["interp", "compiled"].map(|engine| {
        let (passed, stderr) = check_with_engine(&format!("compile-error-{engine}"), source, engine);
        assert!(!passed, "{engine} accepted compile_error macro: {stderr}");
        diagnostics_containing(&stderr, "macro `refuse` panicked: refused")
    });
    assert_eq!(messages[0].len(), 1, "{messages:?}");
    assert_eq!(messages[0], messages[1]);
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn splicing_type_parameters_before_wrap_keeps_wrap_under_both_engines() {
    let source = "\
use std.syntax.*

trait Allowed T {}
impl Allowed I32 {}

macro generated: (Ident<String>; TypeParameters; Braced<Syntax>) -> Item = (name; parameters; _body) => {
    match Clone.clone parameters.parameters {
        Sequence (first, rest) => match first {
            TypeParameter (_, _, _, argument) => parse_quote { pub type $name$parameters wrap pub $argument },
        },
        _ => parse_quote { type EmptyGenerated },
    }
}

generated Number<T = I32 where Allowed T> {}

let number: Number = Number 42

pub def main = () => {
    let _copy: Number = number
}
";
    for engine in ["interp", "compiled"] {
        let (passed, stderr) = check_with_engine(&format!("typeparams-wrap-{engine}"), source, engine);
        assert!(passed, "{engine} rejected TypeParameters before wrap: {stderr}");
    }
}

/// A package with one macro, `bump`, whose code holds `version`. The quote's
/// text is filled in from a template, so only a change outside it builds a new
/// library.
fn write_bump_package(root: &Path, version: u32) -> PathBuf {
    write_package(
        root,
        "pruning",
        &format!(
            "\
use std.syntax.*
use std.clone.Clone

macro bump: Expr -> Expr = value => {{
    let version: I32 = {version}
    let cloned = Clone.clone value
    parse_quote {{ ($cloned) + 1 }}
}}

pub def main = () => bump 1
"
        ),
    )
}

/// The `bump` closure libraries in a package's own macro directory, without
/// their manifests or any temporaries.
fn bump_libraries(package: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(triples) = fs::read_dir(package.join("target/staple")) else {
        return found;
    };
    for triple in triples.flatten() {
        let Ok(entries) = fs::read_dir(triple.path().join("macros")) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("closure-bump-")
                && !name.ends_with(".manifest")
                && !name.ends_with(".types")
            {
                found.push(entry.path());
            }
        }
    }
    found.sort();
    found
}

/// Makes the file at `path` look unused for more than a day.
fn age(path: &Path) {
    let past = std::time::SystemTime::now() - std::time::Duration::from_secs(25 * 60 * 60);
    fs::File::options()
        .write(true)
        .open(path)
        .and_then(|file| file.set_modified(past))
        .unwrap();
}

fn check_package(package: &Path, cache: &Path) -> String {
    let output = staple_cmd(package, cache)
        .args(["check", "--macro-engine=compiled", "--stdlib"])
        .arg(repo_root().join("stdlib"))
        .output()
        .unwrap();
    let stats = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "check failed: {stats}");
    stats
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn two_processes_build_and_load_the_same_package_at_once() {
    let temp = TempDir::new("concurrent-builds");
    let cache = temp.0.join("cache");
    let package = write_bump_package(&temp.0, 1);
    // Both processes start before either has a library to load.
    let spawn = || {
        staple_cmd(&package, &cache)
            .args(["check", "--macro-engine=compiled", "--stdlib"])
            .arg(repo_root().join("stdlib"))
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let children = [spawn(), spawn()];
    for child in children {
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "check failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let libraries = bump_libraries(&package);
    assert_eq!(
        libraries.len(),
        1,
        "one library for both builds: {libraries:?}"
    );
    assert!(libraries[0].with_extension("manifest").is_file());
    // No temporaries are left behind.
    let directory = libraries[0].parent().unwrap();
    let leftovers = fs::read_dir(directory)
        .unwrap()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with('.'))
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    assert!(leftovers.is_empty(), "temporaries left: {leftovers:?}");
    // A third build loads it without building.
    let stats = check_package(&package, &cache);
    assert!(closure_libraries(&stats).is_empty(), "{stats}");
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn pruning_keeps_libraries_used_in_the_last_day() {
    let temp = TempDir::new("pruning");
    let cache = temp.0.join("cache");
    let package = write_bump_package(&temp.0, 1);
    check_package(&package, &cache);
    let [first] = <[PathBuf; 1]>::try_from(bump_libraries(&package)).unwrap();

    // A library another process loaded survives this one's prune, even after
    // a day without a build of it.
    age(&first);
    let stats = check_package(&package, &cache);
    assert!(
        closure_libraries(&stats).is_empty(),
        "loaded from the cache: {stats}"
    );
    write_bump_package(&temp.0, 2);
    check_package(&package, &cache);
    let libraries = bump_libraries(&package);
    assert_eq!(libraries.len(), 2, "{libraries:?}");
    assert!(first.is_file(), "a recently loaded library was pruned");
    let second = libraries.into_iter().find(|path| *path != first).unwrap();

    // A stale library unused for more than a day is removed with its manifest;
    // the one built just now stays.
    age(&first);
    write_bump_package(&temp.0, 3);
    check_package(&package, &cache);
    assert!(!first.exists(), "a stale library was kept");
    assert!(!first.with_extension("manifest").exists());
    assert!(second.is_file(), "a library built just now was pruned");
    assert_eq!(bump_libraries(&package).len(), 2);
}

/// A package whose module computes three constants: two that read only
/// functions, and one that reads another computed constant.
const CONSTANTS: &str = "\
use std.io.println

def square = (x: I32) => x * x

const Area: I32 = square 7
const Total: I32 = Area + square 2
const Sum: Option<U8> = U8.checked_add 1 2

println \"${Area} ${Total}\"
match Sum {
    Some value => println \"${value}\",
    None => println \"none\",
}
";

/// Runs the package at `pkg` with the compiled engine, returning what it
/// printed and the macro stats it reported.
fn run_constants(pkg: &Path, cache: &Path) -> (String, String) {
    let run = staple_cmd(pkg, cache)
        .args(["run", "--macro-engine=compiled", "--stdlib"])
        .arg(repo_root().join("stdlib"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&run.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&run.stderr).into_owned();
    assert!(run.status.success(), "run failed: stdout={stdout} stderr={stderr}");
    (stdout, stderr)
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn a_computed_constant_folds_through_its_library() {
    let temp = TempDir::new("computed-constant");
    let cache = temp.0.join("cache");
    let pkg = write_package(
        &temp.0,
        "computed_constant",
        "\
use std.io.println

def square = (x: I32) => x * x

const Area: I32 = square 7

println \"${Area}\"
",
    );
    let (stdout, stats) = run_constants(&pkg, &cache);
    assert_eq!(stdout, "49\n");
    assert_eq!(closure_libraries(&stats), vec!["Area".to_owned()], "{stats}");
    assert!(stats.contains("calls: const Area 1"), "{stats}");
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn a_module_s_constants_build_as_one_library() {
    let temp = TempDir::new("one-constant-library");
    let cache = temp.0.join("cache");
    let pkg = write_package(&temp.0, "one_constant_library", CONSTANTS);
    let (stdout, stats) = run_constants(&pkg, &cache);
    assert_eq!(stdout, "49 53\n3\n");
    // `Sum` is written after `Total` but needs nothing it computes, so it is
    // built with `Area`.
    let libraries = closure_libraries(&stats);
    assert_eq!(libraries.first().map(String::as_str), Some("Area, Sum"), "{stats}");
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn a_constant_reading_another_computed_constant_builds_after_it() {
    let temp = TempDir::new("dependent-constant");
    let cache = temp.0.join("cache");
    let pkg = write_package(&temp.0, "dependent_constant", CONSTANTS);
    let (stdout, stats) = run_constants(&pkg, &cache);
    assert_eq!(stdout, "49 53\n3\n");
    assert_eq!(
        closure_libraries(&stats),
        vec!["Area, Sum".to_owned(), "Total".to_owned()],
        "{stats}"
    );
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn a_warm_rebuild_builds_no_constant_library() {
    let temp = TempDir::new("warm-constants");
    let cache = temp.0.join("cache");
    let pkg = write_package(&temp.0, "warm_constants", CONSTANTS);
    let (first, first_stats) = run_constants(&pkg, &cache);
    assert_eq!(closure_libraries(&first_stats).len(), 2, "{first_stats}");
    let (second, second_stats) = run_constants(&pkg, &cache);
    assert_eq!(second, first);
    assert!(
        closure_libraries(&second_stats).is_empty(),
        "a warm rebuild should build nothing: {second_stats}"
    );
    // The libraries are loaded and their entries run instead.
    assert!(second_stats.contains("calls: const Total 1"), "{second_stats}");
}

/// A program of constants that the compiler folds itself: the standard
/// library's initializers, written in a user module, and the shapes the
/// corpus folds. It prints every value, a float as its bits.
fn fast_path_constants() -> String {
    let mut constants = String::new();
    let mut printed = Vec::new();
    for (ty, min, max, bits) in [
        ("I8", "-127i8 - 1", "127", 8),
        ("I16", "-32767i16 - 1", "32767", 16),
        ("I32", "-2147483647i32 - 1", "2147483647", 32),
        ("I64", "-9223372036854775807i64 - 1", "9223372036854775807", 64),
        ("U8", "0", "255", 8),
        ("U16", "0", "65535", 16),
        ("U32", "0", "4294967295", 32),
        ("U64", "0", "18446744073709551615", 64),
    ] {
        let name = ty.to_lowercase();
        constants += &format!(
            "const {name}_min: {ty} = {min}\nconst {name}_max: {ty} = {max}\nconst {name}_bits: U32 = {bits}\n"
        );
        printed.push(format!("${{{name}_min}} ${{{name}_max}} ${{{name}_bits}}"));
    }
    for (ty, values) in [
        (
            "F32",
            [
                "1.19209290e-7",
                "F32.from_bits 4286578687",
                "3.40282347e38",
                "1.17549435e-38",
                "3.14159265",
                "2.71828183",
                "F32.from_bits 2143289344",
                "F32.from_bits 2139095040",
                "F32.from_bits 4286578688",
            ],
        ),
        (
            "F64",
            [
                "2.220446049250313e-16",
                "F64.from_bits 18442240474082181119",
                "1.7976931348623157e308",
                "2.2250738585072014e-308",
                "3.141592653589793",
                "2.718281828459045",
                "F64.from_bits 9221120237041090560",
                "F64.from_bits 9218868437227405312",
                "F64.from_bits 18442240474082181120",
            ],
        ),
    ] {
        let mut line = Vec::new();
        for (index, value) in values.iter().enumerate() {
            let name = format!("{}_{index}", ty.to_lowercase());
            constants += &format!("const {name}: {ty} = {value}\n");
            line.push(format!("${{{ty}.to_bits {name}}}"));
        }
        printed.push(line.join(" "));
    }
    constants += "\
const negative: I32 = -7
const scaled: I32 = -7 * 3
const Small = 5u8
const Mode = 0o755
const Half = 0.5f32
const min: I8 = I8.Min
const wide: I64 = I64.Min
const sum: I32 = 1 + 3
const Mask = 0xF0u8 + 0b0000_1111u8
const Low = I8.Min + 1
const greeting: String = \"hello, const!\"
const letter = 'q'
const point: (x: I32, y: I32) = (x: 1 + 1, y: 2 + 2)
const slots = (a: 1u8; b: 2u16)
const Max = U8.Max
const signaling: F64 = F64.from_bits 9218868437227405313
const narrow_signaling: F32 = F32.from_bits 2139095041
const negative_zero: F64 = -0.0
const infinity = F32.Infinity
const pi = F32.Pi
const tenth: F64 = 0.1
const negative_half: F32 = -0.5f32
";
    printed.push(
        "${negative} ${scaled} ${Small} ${Mode} ${F32.to_bits Half} ${min} ${wide} ${sum} ${Mask} ${Low}"
            .to_owned(),
    );
    printed.push(
        "${greeting} ${letter} ${point.x} ${point.y} ${slots.a} ${slots.b} ${Max}".to_owned(),
    );
    printed.push(
        "${F64.to_bits signaling} ${F32.to_bits narrow_signaling} ${F64.to_bits negative_zero} \
         ${F32.to_bits infinity} ${F32.to_bits pi} ${F64.to_bits tenth} ${F32.to_bits negative_half}"
            .to_owned(),
    );
    let mut source = format!("use std.io.println\n\n{constants}\n");
    for line in printed {
        source += &format!("println \"{line}\"\n");
    }
    source
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn constants_folded_by_the_compiler_have_the_values_their_build_gives() {
    let temp = TempDir::new("fast-path-constants");
    let pkg = write_package(&temp.0, "fast_path_constants", &fast_path_constants());
    let (folded, folded_stats) = run_constants(&pkg, &temp.0.join("folded-cache"));
    assert!(
        !folded_stats.contains("calls: const"),
        "the compiler should fold every constant: {folded_stats}"
    );
    let built = staple_cmd(&pkg, &temp.0.join("built-cache"))
        .env("STAPLE_CONSTANT_FAST_PATH", "off")
        .args(["run", "--macro-engine=compiled", "--stdlib"])
        .arg(repo_root().join("stdlib"))
        .output()
        .unwrap();
    let built_stats = String::from_utf8_lossy(&built.stderr);
    assert!(built.status.success(), "built run failed: {built_stats}");
    assert!(built_stats.contains("calls: const Mode 1"), "{built_stats}");
    assert_eq!(String::from_utf8_lossy(&built.stdout), folded);
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn the_standard_library_builds_no_constant_library() {
    let temp = TempDir::new("standard-library-constants");
    let pkg = write_package(&temp.0, "standard_library_constants", "pub def main = () => 0\n");
    // An empty cache, not a copy of the shared one, so the standard library's
    // macros and constants are all prepared here.
    let output = Command::new(env!("CARGO_BIN_EXE_staple"))
        .current_dir(&pkg)
        .env("XDG_CACHE_HOME", temp.0.join("cache"))
        .env("STAPLE_MACRO_STATS", "1")
        .args(["check", "--macro-engine=compiled", "--stdlib"])
        .arg(repo_root().join("stdlib"))
        .output()
        .unwrap();
    let stats = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "check failed: {stats}");
    assert!(stats.contains("closure libraries built"), "{stats}");
    assert!(!stats.contains("calls: const"), "{stats}");
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn a_macro_reads_a_computed_constant() {
    let temp = TempDir::new("macro-reads-constant");
    let cache = temp.0.join("cache");
    let pkg = write_package(
        &temp.0,
        "macro_reads_constant",
        "\
use std.io.println
use std.syntax.(parse_quote, Expr)

def square = (x: I32) => x * x

const Area: I32 = square 3

macro area_plus: Expr -> Expr = value => {
    let area = Area
    if (area == 9) { parse_quote { ($value) + 9 } } else { parse_quote { 0 } }
}

println \"${area_plus 1}\"
",
    );
    let (stdout, stats) = run_constants(&pkg, &cache);
    assert_eq!(stdout, "10\n");
    // The constant folds before the macro that reads it is built.
    assert_eq!(
        closure_libraries(&stats),
        vec!["Area".to_owned(), "area_plus".to_owned()],
        "{stats}"
    );
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn a_constant_that_never_finishes_is_stopped_at_the_constant() {
    let temp = TempDir::new("endless-constant");
    let cache = temp.0.join("cache");
    let pkg = write_package(
        &temp.0,
        "endless_constant",
        "\
use std.io.println

def spin = (start: I32) => {
    let mut at = start
    while (at >= 0) { at = at * 1 }
    at
}

const Endless: I32 = spin 0

println \"${Endless}\"
",
    );
    let output = staple_cmd(&pkg, &cache)
        .env("STAPLE_MACRO_TIMEOUT", "1s")
        .args(["check", "--macro-engine=compiled", "--stdlib"])
        .arg(repo_root().join("stdlib"))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("constant `Endless` did not finish within 1 s at line 9, column 22"),
        "{stderr}"
    );
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn block_level_constants_build_libraries_of_their_own() {
    let temp = TempDir::new("block-constants");
    let cache = temp.0.join("cache");
    let pkg = write_package(
        &temp.0,
        "block_constants",
        "\
use std.io.println

def square = (x: I32) => x * x

def total = (n: I32) => {
    const a: I32 = 6
    const b: I32 = a * 7
    const c: I32 = square a
    b + c + n
}

def other = () => {
    const c: I32 = square 2
    c
}

println \"${total 1} ${other ()}\"
",
    );
    let (first, first_stats) = run_constants(&pkg, &cache);
    assert_eq!(first, "79 4\n");
    // `a` and `b` fold in the compiler, `b` through `a`'s value.
    assert_eq!(
        closure_libraries(&first_stats),
        vec!["total.c".to_owned(), "other.c".to_owned()],
        "{first_stats}"
    );
    let (second, second_stats) = run_constants(&pkg, &cache);
    assert_eq!(second, first);
    assert!(
        closure_libraries(&second_stats).is_empty(),
        "a warm rebuild should build nothing: {second_stats}"
    );
    assert!(second_stats.contains("calls: const c 2"), "{second_stats}");
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn an_overflow_while_computing_a_constant_is_reported_at_the_operator() {
    let temp = TempDir::new("overflowing-constant");
    let cache = temp.0.join("cache");
    let pkg = write_package(
        &temp.0,
        "overflowing_constant",
        "\
use std.io.println

def bump = (n: U8) => n + 1u8
def lowest = (n: I8) => -n

const Bumped: U8 = bump 255u8
const Lowest: I8 = lowest I8.Min

println \"${Bumped} ${Lowest}\"
",
    );
    let output = staple_cmd(&pkg, &cache)
        .args(["check", "--macro-engine=compiled", "--stdlib"])
        .arg(repo_root().join("stdlib"))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    // The note names the user's operator, not the standard library's
    // implementation of it.
    for expected in [
        "arithmetic overflow while computing constant `Bumped` at line 6, column 20",
        "note: the overflow happened at src/main.sta:3:25 at line 6, column 20",
        "arithmetic overflow while computing constant `Lowest` at line 7, column 20",
        "note: the overflow happened at src/main.sta:4:25 at line 7, column 20",
    ] {
        assert!(stderr.contains(expected), "missing `{expected}`: {stderr}");
    }
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn macro_arithmetic_still_wraps() {
    let temp = TempDir::new("wrapping-macro");
    let cache = temp.0.join("cache");
    let pkg = write_package(
        &temp.0,
        "wrapping_macro",
        "\
use std.io.println
use std.syntax.(parse_quote, Expr)

def top = () => U8 :: 255

macro wrapped: Expr -> Expr = value => {
    if (top () + 1 == 0) { parse_quote { ($value) + 1 } } else { parse_quote { 0 } }
}

println \"${wrapped 41}\"
",
    );
    let (stdout, _) = run_constants(&pkg, &cache);
    assert_eq!(stdout, "42\n");
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn constants_run_standard_library_code_that_wraps() {
    let temp = TempDir::new("wrapping-library-code");
    let cache = temp.0.join("cache");
    let pkg = write_package(
        &temp.0,
        "wrapping_library_code",
        "\
use std.io.println
use std.hash.(Hash, Hasher)
use std.rand.Rng

def digest = (text: String) => U64 :: {
    let mut hasher = Hasher.new ()
    Hash.hash (text, hasher)
    Hasher.finish hasher
}

def first_draw = (seed: U64) => U64 :: {
    let mut rng = Rng.seeded seed
    Rng.next_u64 rng
}

def quotient = (left: I32, right: I32) => I32 :: left / right

const Digest: U64 = digest \"constant\"
const Draw: U64 = first_draw 1
const Quotient: I32 = quotient (I32.Min, I32.Max)
const Wrapped: U8 = U8.wrapping_add 200 100

println \"${Digest == digest \"constant\"} ${Draw} ${Quotient} ${Wrapped}\"
",
    );
    let (stdout, _) = run_constants(&pkg, &cache);
    assert_eq!(stdout, "True 12966619160104079557 -1 44\n");
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn an_overflow_through_a_polymorphic_value_names_no_place() {
    let source = |tail: &str| {
        format!(
            "\
use std.io.println
use std.ops.Add

def doubled: <T where Add T, Copy T> T -> T = <T where Add T, Copy T> value => value + value

def via_value = (n: U8) => U8 :: {{
    let double: <T where Add T, Copy T> T -> T = doubled
    double n
}}

{tail}"
        )
    };
    // The `+` dispatches through a run-time dictionary, which does not know
    // its caller, so the error has no note.
    let temp = TempDir::new("polymorphic-overflow");
    let cache = temp.0.join("cache");
    let pkg = write_package(
        &temp.0,
        "polymorphic_overflow",
        &source("const Big: U8 = via_value 200u8\n\nprintln \"${Big}\"\n"),
    );
    let output = staple_cmd(&pkg, &cache)
        .args(["check", "--macro-engine=compiled", "--stdlib"])
        .arg(repo_root().join("stdlib"))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("arithmetic overflow while computing constant `Big` at line 11, column 17"),
        "{stderr}"
    );
    assert!(!stderr.contains("note: the overflow happened"), "{stderr}");
    // A program still wraps.
    let temp = TempDir::new("polymorphic-wrapping");
    let cache = temp.0.join("cache");
    let pkg = write_package(
        &temp.0,
        "polymorphic_wrapping",
        &source("println \"${via_value 200u8}\"\n"),
    );
    let (stdout, _) = run_constants(&pkg, &cache);
    assert_eq!(stdout, "144\n");
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn constants_give_the_reference_s_nans() {
    // The reference's NaN examples, two NaN operands (the left wins), `min`
    // ignoring a signaling NaN, which arm64's instruction does not, and NaNs
    // converted between `F32` and `F64`.
    let temp = TempDir::new("constant-nans");
    let cache = temp.0.join("cache");
    let pkg = write_package(
        &temp.0,
        "constant_nans",
        "\
use std.io.println
use std.convert.(Convert, TryConvert)

def widen = (value: F32) => F64 :: Convert.convert value
def narrow_of = (value: F64) => F32 :: match (value |> try_convert.<_, F32>) {
    Ok narrowed => narrowed,
    _ => 0.0f32,
}

const Signaling: F64 = F64.from_bits 9218868437227405313
const Propagated: F64 = Signaling + 1.0
const Negative: F64 = F64.from_bits 18444492273895866368 * 2.0
const Root: F64 = F64.sqrt (-1.0)
const Magnitude: F64 = F64.abs (F64.from_bits 18444492273895866368)
const Narrow: F32 = 0.0f32 / 0.0f32
const NarrowPropagated: F32 = F32.from_bits 2139095041 * 2.0
const BothLeft: F64 = F64.from_bits 9221120237041090565 + F64.from_bits 18442240474082181127
const BothRight: F64 = F64.from_bits 18442240474082181127 + F64.from_bits 9221120237041090565
const Least: F64 = F64.min Signaling 1.0
const Widened: F64 = widen (F32.from_bits 4286578689)
const Narrowed: F32 = narrow_of (F64.from_bits 9218868437764276224)

println \"${F64.to_bits Propagated} ${F64.to_bits Negative} ${F64.to_bits Root} ${F64.to_bits Magnitude}\"
println \"${F32.to_bits Narrow} ${F32.to_bits NarrowPropagated}\"
println \"${F64.to_bits BothLeft} ${F64.to_bits BothRight} ${F64.to_bits Least}\"
println \"${F64.to_bits Widened} ${F32.to_bits Narrowed}\"
",
    );
    let (stdout, _) = run_constants(&pkg, &cache);
    assert_eq!(
        stdout,
        concat!(
            "9221120237041090561 18444492273895866368 9221120237041090560 9221120237041090560\n",
            "2143289344 2143289345\n",
            "9221120237041090565 18444492273895866375 4607182418800017408\n",
            "18444492274432737280 2143289345\n",
        )
    );
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn a_constant_string_built_by_concatenation_folds() {
    // Building a `String` allocates through the standard library's layout
    // queries, which a constant may reach that way.
    let temp = TempDir::new("constant-string");
    let cache = temp.0.join("cache");
    let pkg = write_package(
        &temp.0,
        "constant_string",
        "\
use std.io.println

def greeting = (name: String) => String :: \"hello, \" + name + \"!\"

const Greeting: String = greeting \"constant\"

println Greeting
",
    );
    let (stdout, stats) = run_constants(&pkg, &cache);
    assert_eq!(stdout, "hello, constant!\n");
    assert!(stats.contains("calls: const Greeting 1"), "{stats}");
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn a_constant_cannot_query_a_layout() {
    let temp = TempDir::new("constant-layout");
    let cache = temp.0.join("cache");
    let pkg = write_package(
        &temp.0,
        "constant_layout",
        "\
use std.alloc.MemLayout

def word_size = () => USize :: (MemLayout.of.<I64> ()).size

const Word: USize = word_size ()

let _ = Word
",
    );
    let output = staple_cmd(&pkg, &cache)
        .args(["check", "--macro-engine=compiled", "--stdlib"])
        .arg(repo_root().join("stdlib"))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains(
            "constant `Word` reaches `constant_layout.main.word_size` -> `std.alloc.MemLayout.of`, \
             a layout query, which a constant can't use: the compiler host's layouts need not be \
             the target's"
        ),
        "{stderr}"
    );
}

#[test]
#[ignore = "builds macro libraries; run scripts/test-macro-libraries.sh"]
fn a_pointer_width_constant_is_checked_against_the_target() {
    // The constant is computed on the 64-bit host, and its value is checked
    // when written back for a 32-bit target, as a literal is.
    let temp = TempDir::new("constant-pointer-width");
    let cache = temp.0.join("cache");
    let pkg = write_package(
        &temp.0,
        "constant_pointer_width",
        "\
def big = () => USize :: 5000000usize * 1000usize

const Big: USize = big ()

let small: USize = 4000000000
let total = Big + small
",
    );
    let compile = |target: Option<&str>| {
        let mut command = staple_cmd(&pkg, &cache);
        command
            .args(["compile", "--macro-engine=compiled", "--emit", "llvm", "--stdlib"])
            .arg(repo_root().join("stdlib"));
        if let Some(target) = target {
            command.args(["--target", target]);
        }
        command.arg("src/main.sta").output().unwrap()
    };
    let host = compile(None);
    assert!(host.status.success(), "{}", String::from_utf8_lossy(&host.stderr));
    let narrow = compile(Some("i686-unknown-linux-gnu"));
    let stderr = String::from_utf8_lossy(&narrow.stderr);
    assert!(!narrow.status.success(), "{stderr}");
    assert!(
        stderr.contains("integer literal `5000000000usize` does not fit in `USize` at line 3, column 20"),
        "{stderr}"
    );

    // A literal written as such is checked against the target the same way.
    fs::write(
        pkg.join("src/main.sta"),
        "let big: USize = 5000000000\nlet total = big + 1\n",
    )
    .unwrap();
    let narrow = compile(Some("i686-unknown-linux-gnu"));
    let stderr = String::from_utf8_lossy(&narrow.stderr);
    assert!(!narrow.status.success(), "{stderr}");
    assert!(
        stderr.contains("integer literal `5000000000` does not fit in `USize` at line 1, column 18"),
        "{stderr}"
    );
    assert!(compile(None).status.success());
}
