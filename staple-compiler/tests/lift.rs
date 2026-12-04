//! `std.syntax.Lift`: a value written as syntax by a macro reads back as the
//! same value where it is spliced.

mod common;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use inkwell::context::Context;
use staple_compiler::{CodeGenerator, Lowerer, NameResolver, ProgramLoader, TypeChecker};
use std::{
    path::Path,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

/// Compiles `source` with its macros as compiled code, runs it and returns
/// what it printed.
#[cfg(unix)]
fn run(source: &str) -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let program = ProgramLoader::new()
        .with_standard_library_root(root.join("stdlib"))
        .load_source(source, root)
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
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("staple-lift-{}-{nonce}", std::process::id()));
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
    let _ = std::fs::remove_file(object);
    let _ = std::fs::remove_file(base);
    assert!(
        output.status.success(),
        "execution: {:?}\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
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
fn lifted_products_keep_their_names_and_any_length() {
    // No ascription: the lifted text itself carries the names, the separators
    // and every element, past the lengths a library could list by hand.
    let source = r#"
use std.syntax.(Expr, Lift)
use std.io.println

macro lifted_point: () -> Expr = () => Lift.lift (x: 3i32, y: (inner: 4u8; flag: True))
macro lifted_long: () -> Expr = () => Lift.lift (
    1i32, 2i32, 3i32, 4i32, 5i32, 6i32, 7i32, 8i32, 9i32, 10i32, 11i32, 12i32,
)

let point = lifted_point ()
println "${point.x} ${point.y.inner} ${point.y.flag:?}"
let long = lifted_long ()
println "${long.0} ${long.8} ${long.11}"
"#;
    assert_eq!(run(source), "3 4 True\n1 9 12\n");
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
