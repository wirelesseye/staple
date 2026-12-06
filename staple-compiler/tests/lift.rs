//! `std.syntax.Lift`: a value written as syntax by a macro reads back as the
//! same value where it is spliced.

mod common;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use inkwell::context::Context;
use staple_compiler::{CodeGenerator, Lowerer, NameResolver, ProgramLoader, TypeChecker};
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

fn workspace_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap()
}

/// A fresh directory for one test's files.
fn scratch_directory() -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
    let directory = std::env::temp_dir().join(format!(
        "staple-lift-{}-{nonce}-{sequence}",
        std::process::id()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

/// Compiles `source` with its macros as compiled code, runs it and returns
/// what it printed.
#[cfg(unix)]
fn run(source: &str) -> String {
    run_with_modules(source, &[])
}

/// Like [`run`], with `modules` (a file name and its source each) beside the
/// program, where it can `use` them.
#[cfg(unix)]
fn run_with_modules(source: &str, modules: &[(&str, &str)]) -> String {
    let directory = scratch_directory();
    for (name, module) in modules {
        std::fs::write(directory.join(name), module).unwrap();
    }
    let program = ProgramLoader::new()
        .with_standard_library_root(workspace_root().join("stdlib"))
        .load_source(source, &directory)
        .unwrap_or_else(|error| panic!("load: {error}"));
    let resolved = NameResolver::new()
        .resolve_program(program)
        .unwrap_or_else(|errors| panic!("resolve: {errors:?}"));
    let typed = TypeChecker::new()
        .check(resolved)
        .unwrap_or_else(|errors| panic!("check: {errors:?}"));
    let lowered = Lowerer::new()
        .lower(&typed)
        .unwrap_or_else(|errors| panic!("lower: {errors:?}"));
    let base = directory.join("program");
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
    let _ = std::fs::remove_dir_all(&directory);
    assert!(
        output.status.success(),
        "execution: {:?}\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

/// The diagnostics that compiling `source` reports, one per line.
fn errors(source: &str) -> String {
    let directory = scratch_directory();
    let program = ProgramLoader::new()
        .with_standard_library_root(workspace_root().join("stdlib"))
        .load_source(source, &directory)
        .unwrap_or_else(|error| panic!("load: {error}"));
    let diagnostics = match NameResolver::new().resolve_program(program) {
        Err(errors) => errors,
        Ok(resolved) => match TypeChecker::new().check(resolved) {
            Err(errors) => errors,
            Ok(_) => Vec::new(),
        },
    };
    let _ = std::fs::remove_dir_all(&directory);
    diagnostics
        .iter()
        .map(|diagnostic| diagnostic.message.clone())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(unix)]
#[test]
fn lifted_integers_keep_every_type_s_bounds() {
    let source = r#"
use std.syntax.(Expr, Lift)
use std.io.println

macro lifted_integer_bounds: () -> Expr = () => Lift.lift (
    (I8.Min, I8.Max, I16.Min, I16.Max),
    (I32.Min, I32.Max, I64.Min, I64.Max),
    (U8.Max, U16.Max, U32.Max, U64.Max),
    (0u8, 0i64, -1i32, 7usize),
)

let (a, b, c, d) = ((I8, I8, I16, I16), (I32, I32, I64, I64), (U8, U16, U32, U64), (U8, I64, I32, USize)) :: lifted_integer_bounds ()
println "${a.0} ${a.1} ${a.2} ${a.3}"
println "${b.0} ${b.1} ${b.2} ${b.3}"
println "${c.0} ${c.1} ${c.2} ${c.3}"
println "${d.0} ${d.1} ${d.2} ${d.3}"
"#;
    assert_eq!(
        run(source),
        "-128 127 -32768 32767\n\
         -2147483648 2147483647 -9223372036854775808 9223372036854775807\n\
         255 65535 4294967295 18446744073709551615\n\
         0 0 -1 7\n"
    );
}

#[cfg(unix)]
#[test]
fn lifted_floats_keep_their_exact_bits() {
    // Negative zero, the infinities and NaNs with a sign or a payload are the
    // values no plain literal spells.
    let source = r#"
use std.syntax.(Expr, Lift)
use std.io.println

macro lifted_doubles: () -> Expr = () => Lift.lift (
    (0.1f64, 2.0f64, F64.from_bits 9223372036854775808, 1e300f64),
    (F64.Max, F64.MinPositive, F64.from_bits 1, F64.Infinity),
    (F64.NegInfinity, F64.from_bits 9221120237041090561, F64.from_bits 18444492273895866368, F64.Pi),
)
macro lifted_singles: () -> Expr = () => Lift.lift (
    (0.1f32, F32.Pi, F32.from_bits 2147483648, F32.Max),
    (F32.from_bits 1, F32.Infinity, F32.NegInfinity, F32.from_bits 2143289345),
)

let (a, b, c) = ((F64, F64, F64, F64), (F64, F64, F64, F64), (F64, F64, F64, F64)) :: lifted_doubles ()
println "${F64.to_bits a.0} ${F64.to_bits a.1} ${F64.to_bits a.2} ${F64.to_bits a.3}"
println "${F64.to_bits b.0} ${F64.to_bits b.1} ${F64.to_bits b.2} ${F64.to_bits b.3}"
println "${F64.to_bits c.0} ${F64.to_bits c.1} ${F64.to_bits c.2} ${F64.to_bits c.3}"
let (d, e) = ((F32, F32, F32, F32), (F32, F32, F32, F32)) :: lifted_singles ()
println "${F32.to_bits d.0} ${F32.to_bits d.1} ${F32.to_bits d.2} ${F32.to_bits d.3}"
println "${F32.to_bits e.0} ${F32.to_bits e.1} ${F32.to_bits e.2} ${F32.to_bits e.3}"
"#;
    assert_eq!(
        run(source),
        "4591870180066957722 4611686018427387904 9223372036854775808 9094988921128908188\n\
         9218868437227405311 4503599627370496 1 9218868437227405312\n\
         18442240474082181120 9221120237041090561 18444492273895866368 4614256656552045848\n\
         1036831949 1078530011 2147483648 2139095039\n\
         1 2139095040 4286578688 2143289345\n"
    );
}

#[cfg(unix)]
#[test]
fn lifted_characters_and_strings_keep_their_escapes() {
    let source = r#"
use std.syntax.(Expr, Lift)
use std.io.println

macro lifted_texts: () -> Expr = () => Lift.lift (
    ('\n', '\'', '"', 'é'),
    ("a\"b\\c\n\t", "", "cost: \$5 and \${x}", "日本"),
)

let (c, s) = ((Char, Char, Char, Char), (String, String, String, String)) :: lifted_texts ()
println "${Char.to_string c.0}|${Char.to_string c.1}|${Char.to_string c.2}|${Char.to_string c.3}"
println "${s.0}|${s.1}|${s.2}|${s.3}"
"#;
    assert_eq!(
        run(source),
        "\n|'|\"|é\na\"b\\c\n\t||cost: $5 and ${x}|日本\n"
    );
}

#[cfg(unix)]
#[test]
fn lifted_products_and_options_take_their_names_from_the_ascription() {
    let source = r#"
use std.syntax.(Expr, Lift)
use std.io.println
use std.option.(Option, Some, None)

def no_number = () => Option<I32> :: None
macro lifted_shapes: () -> Expr = () => Lift.lift (
    (1i32, (True, False)),
    Some (2u8, "x"),
    no_number (),
    (),
)
macro lifted_slots: () -> Expr = () => Lift.lift (1i32; Some (Some 3i64))

let (pair, maybe, nothing, unit) = ((x: I32, flags: (Bool, Bool)), Option<(U8, String)>, Option<I32>, ()) :: lifted_shapes ()
let shown = match maybe { Some (number, text) => "Some ${number} ${text}", None => "None" }
let empty = match nothing { Some number => "Some ${number}", None => "None" }
println "${pair.x} ${pair.flags.0:?} ${pair.flags.1:?} ${shown} ${empty} ${unit:?}"
let nested = (a: I32; b: Option<Option<I64>>) :: lifted_slots ()
let inner = match nested.b { Some (Some number) => "Some Some ${number}", _ => "other" }
println "${nested.a} ${inner}"
"#;
    assert_eq!(
        run(source),
        "1 True False Some 2 x None ()\n1 Some Some 3\n"
    );
}

#[cfg(unix)]
#[test]
fn lifted_products_have_any_length_and_take_their_names_from_the_ascription() {
    // A product is written by position, one element after another, however
    // long it is: the ascription gives it its names, checked element by
    // element, and a last element that is itself a product stays one element.
    let source = r#"
use std.syntax.(Expr, Lift)
use std.io.println

macro lifted_point: () -> Expr = () => Lift.lift (x: 3i32, y: (inner: 4u8; flag: True))
macro lifted_long: () -> Expr = () => Lift.lift (
    1i32, 2i32, 3i32, 4i32, 5i32, 6i32, 7i32, 8i32, 9i32, 10i32, 11i32, 12i32,
)
macro lifted_slots: () -> Expr = () => Lift.lift (1i32; False; 3i64; 4u8)
macro lifted_nested: () -> Expr = () => Lift.lift (1i32, 2i32, (3u8, 4u8))

let point = (x: I32, y: (inner: U8; flag: Bool)) :: lifted_point ()
println "${point.x} ${point.y.inner} ${point.y.flag:?}"
let long: (I32 ^ 12) = lifted_long ()
println "${long.0} ${long.8} ${long.11}"
let slots = (a: I32; b: Bool; c: I64; d: U8) :: lifted_slots ()
println "${slots.a} ${slots.b:?} ${slots.c} ${slots.d}"
let (first, second, (third, fourth)) = (I32, I32, (U8, U8)) :: lifted_nested ()
println "${first} ${second} ${third} ${fourth}"
"#;
    assert_eq!(run(source), "3 4 True\n1 9 12\n1 False 3 4\n1 2 3 4\n");
}

#[cfg(unix)]
#[test]
fn lifted_products_write_their_names() {
    // Each element keeps its name, at any depth and any length, so the text
    // names itself where no ascription covers it; an ascription with the
    // same names still checks it.
    let source = r#"
use std.syntax.(Expr, Lift)
use std.io.println

def square = (x: I32) => x * x
macro lifted_point: () -> Expr = () => Lift.lift (x: square 3, y: 2i32)
macro lifted_mixed: () -> Expr = () => Lift.lift (
    1i32, b: 2u8, (c: 3i64; 4i32), d: (inner: 5u8, flag: True),
)
macro lifted_slots: () -> Expr = () => Lift.lift (a: 1i32; b: False; 3i64)

let point = lifted_point ()
println "${point.x} ${point.y}"
let mixed = lifted_mixed ()
println "${mixed.0} ${mixed.b} ${mixed.2.c} ${mixed.d.inner} ${mixed.d.flag:?}"
let slots = lifted_slots ()
println "${slots.a} ${slots.b:?}"
let ascribed = (x: I32, y: I32) :: lifted_point ()
println "${ascribed.x}"
"#;
    assert_eq!(run(source), "9 2\n1 2 3 5 True\n1 False\n9\n");
}

#[cfg(unix)]
#[test]
fn lifted_sums_write_the_alternative_they_hold() {
    let source = r#"
use std.syntax.(Expr, Lift)
use std.io.println
use std.option.(Option, Some, None)
use std.result.(Result, Ok)

def flag = (on: Bool) => Bool :: on
def parsed = () => Result<I64, Bool> :: Ok 5i64
def failed = () => Result<I64, Bool> :: False
def some_number = () => Option<U16> :: Some 9u16
def no_number = () => Option<U16> :: None
def some_pair = () => Option<(U16, Bool)> :: Some (9u16, False)
macro lifted_sums: () -> Expr = () => Lift.lift (
    flag True, flag False, parsed (), failed (), some_number (), no_number (),
)
macro lifted_pair: () -> Expr = () => Lift.lift (some_pair ())

let (on, off, good, bad, some, none) = (Bool, Bool, Result<I64, Bool>, Result<I64, Bool>, Option<U16>, Option<U16>) :: lifted_sums ()
let result = (value: Result<I64, Bool>) => String :: match value { Ok number => "Ok ${number}", True => "error True", False => "error False" }
let option = (value: Option<U16>) => String :: match value { Some number => "Some ${number}", None => "None" }
println "${on:?} ${off:?} ${result good} ${result bad} ${option some} ${option none}"
let pair = Option<(U16, Bool)> :: lifted_pair ()
println (match pair { Some (number, flag) => "Some ${number} ${flag:?}", None => "None" })
"#;
    assert_eq!(
        run(source),
        "True False Ok 5 error False Some 9 None\nSome 9 False\n"
    );
}

/// A module whose derived types have private constructors, so only their own
/// module can name them.
#[cfg(unix)]
const DERIVED_TYPES: &str = r#"pub mod

use std.syntax.(Lift, derive_lift)

@derive_lift
pub type UserId wrap I32

@derive_lift
pub type Tag from String

@derive_lift
pub type Pair<A, B> wrap (A, B)

@derive_lift
pub type Enabled

@derive_lift
pub type Circle wrap I32

@derive_lift
pub type Square wrap U8

pub type Shape = Circle | Square

pub def user = (number: I32) => UserId :: UserId number
pub def user_number = (id: UserId) => I32 :: { let UserId number = id; number }
pub def tag = (text: String) => Tag :: Tag text
pub def tag_text = (tag: Tag) => String :: { let Tag text = tag; text }
pub def pair = (number: I32, flag: Bool) => Pair<I32, Bool> :: Pair (number, flag)
pub def pair_parts = (pair: Pair<I32, Bool>) => (I32, Bool) :: { let Pair parts = pair; parts }
pub def circle = (radius: I32) => Shape :: Circle radius
pub def square = (side: U8) => Shape :: Square side
pub def describe = (shape: Shape) => String :: match shape {
    Circle radius => "circle ${radius}",
    Square side => "square ${side}",
}
"#;

#[cfg(unix)]
#[test]
fn derived_types_lift_with_their_own_module_s_constructors() {
    // The constructors are private to `shapes`, and this module declares a
    // `UserId` of its own: the lifted constructor still resolves in `shapes`,
    // directly, inside an `Option` and inside a product. A sum of derived
    // types lifts through the structural implementation.
    let source = r#"
use std.syntax.(Expr, Lift)
use std.io.println
use std.option.(Option, Some, None)
use shapes

type UserId wrap String

def some_user = () => Option<shapes.UserId> :: Some (shapes.user 7)
macro lifted_user: () -> Expr = () => Lift.lift (shapes.user 42)
macro lifted_some: () -> Expr = () => Lift.lift (some_user ())
macro lifted_users: () -> Expr = () => Lift.lift (shapes.user 1, shapes.user 2)
macro lifted_others: () -> Expr = () => Lift.lift (shapes.tag "t", shapes.pair (3, True), shapes.Enabled)
macro lifted_shapes: () -> Expr = () => Lift.lift (shapes.circle 4, shapes.square 5u8)

let user = shapes.UserId :: lifted_user ()
println "${shapes.user_number user}"
let some = Option<shapes.UserId> :: lifted_some ()
println (match some { Some user => "Some ${shapes.user_number user}", None => "None" })
let users = (shapes.UserId, shapes.UserId) :: lifted_users ()
println "${shapes.user_number users.0} ${shapes.user_number users.1}"
let (tag, pair, enabled) = (shapes.Tag, shapes.Pair<I32, Bool>, shapes.Enabled) :: lifted_others ()
let parts = shapes.pair_parts pair
println "${shapes.tag_text tag} ${parts.0} ${parts.1:?}"
let (circle, square) = (shapes.Shape, shapes.Shape) :: lifted_shapes ()
println "${shapes.describe circle} ${shapes.describe square}"
"#;
    assert_eq!(
        run_with_modules(source, &[("shapes.sta", DERIVED_TYPES)]),
        "42\nSome 7\n1 2\nt 3 True\ncircle 4 square 5\n"
    );
}

/// A program whose macro reaches `Lift` for `Target`, declared by
/// `declarations`.
fn lifting(declarations: &str) -> String {
    format!(
        r#"
use std.syntax.(Expr, Lift, derive_lift)
use std.ptr.RawMutPtr
use std.unique.Unique
use std.alloc.Gc

{declarations}

def lifted = (value: Target) => Expr :: Lift.lift value
macro probe: () -> Expr = () => {{
    let _ = lifted
    Lift.lift 0i32
}}
let _ = probe ()
"#
    )
}

#[test]
fn lift_is_rejected_for_values_with_no_expression() {
    let cases = [
        (
            "pub type Target wrap pub I32\nimpl Drop Target { cleanup = _ => () }\nimpl Lift Target { lift = _ => Lift.lift 0i32 }",
            "`Lift` cannot be implemented for `Target`, which has a `Drop` implementation",
        ),
        (
            "pub type Handle wrap pub I32\nimpl Drop Handle { cleanup = _ => () }\n@derive_lift\npub type Target wrap pub (count: I32, handle: Handle)",
            "`Lift` cannot be implemented for `Target`, which holds `Handle`, which has a `Drop` implementation",
        ),
        (
            "@derive_lift\npub type Target wrap pub RawMutPtr<U8>",
            "`Lift` cannot be implemented for `Target`, which holds `RawMutPtr<U8>`, a raw pointer",
        ),
        (
            "@derive_lift\npub type Target wrap pub Unique<I32>",
            "`Lift` cannot be implemented for `Target`, which holds `Unique<I32>`, a memory handle",
        ),
        (
            "@derive_lift\npub type Target wrap pub (Gc, I32)",
            "`Lift` cannot be implemented for `Target`, which holds `Gc`, a memory handle",
        ),
        (
            "@derive_lift\npub type Target wrap pub (I32 -> I32)",
            "`Lift` cannot be implemented for `Target`, which holds `I32 -> I32`, a function type",
        ),
        (
            "@derive_lift\npub type Target wrap pub Expr",
            "a syntax type",
        ),
    ];
    for (declarations, expected) in cases {
        let reported = errors(&lifting(declarations));
        assert!(
            reported.contains(expected),
            "{declarations}\nexpected: {expected}\nreported:\n{reported}"
        );
    }
}
