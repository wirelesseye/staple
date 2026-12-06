//! Product packs: a trait implemented once for products of every length, by
//! recursing on a head element and a rest element `...T`.

mod common;

// Test binaries compile the standard library many times over; mimalloc keeps
// the compiler's small allocations from dominating the suite.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use inkwell::context::Context;
use staple_compiler::{CodeGenerator, Lowerer, NameResolver, ProgramLoader, TypeChecker};
use staple_syntax::Diagnostic;
use std::{
    path::Path,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

fn check(source: &str) -> Result<staple_compiler::TypedModule, Vec<Diagnostic>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let program = ProgramLoader::new()
        .with_standard_library_root(root.join("stdlib"))
        .load_source(source, root)
        .unwrap_or_else(|error| panic!("load: {error}"));
    let resolved = NameResolver::new().resolve_program(program)?;
    TypeChecker::new().check(resolved)
}

fn check_errors(source: &str) -> Vec<String> {
    check(source)
        .expect_err("source should fail checking")
        .into_iter()
        .map(|diagnostic| diagnostic.message)
        .collect()
}

#[cfg(unix)]
fn run(source: &str) -> String {
    let typed = check(source).unwrap_or_else(|errors| panic!("check: {errors:?}"));
    let lowered = Lowerer::new()
        .lower(&typed)
        .unwrap_or_else(|errors| panic!("lower: {errors:?}"));
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("staple-packs-{}-{nonce}", std::process::id()));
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

/// `Make` builds a value from a counter, so each output shows which
/// implementation produced each position and in what order.
const MAKE: &str = r#"
trait Make T {
    make: I32 -> T
}

impl Make I32 {
    make = n => n
}

impl Make Bool {
    make = n => n > 0
}

impl<H, T where Make H, Make T> Make (H, ...T) {
    make = n => (Make.make.<H> n, ...Make.make.<T> (n + 1))
}

impl<H, T where Make H, Make T> Make (H; ...T) {
    make = n => (Make.make.<H> n; ...Make.make.<T> (n + 10))
}
"#;

#[cfg(unix)]
#[test]
fn rest_implementations_build_products_of_every_length() {
    let output = run(&format!(
        "{MAKE}{}",
        r#"
use std.io.println

let pair: (I32, Bool) = Make.make 0
println "${pair:?}"
let four: (I32, I32, I32, Bool) = Make.make 5
println "${four:?}"
let named: (x: I32, y: I32) = Make.make 7
println "${named:?}"
let slotted: (I32; I32; Bool) = Make.make 1
println "${slotted:?}"
"#
    ));
    assert_eq!(
        output,
        "(0, True)\n(5, 6, 7, True)\n(x: 7, y: 8)\n(1; 11; True)\n"
    );
}

/// A pack is a list of element types, so a product element stays one
/// element: `(I32, (I32, Bool))` recurses into the pair instead of
/// flattening it, and its instance stays apart from `(I32, I32, Bool)`'s.
#[cfg(unix)]
#[test]
fn nested_products_stay_nested() {
    let output = run(&format!(
        "{MAKE}{}",
        r#"
use std.io.println

let nested: (I32, (I32, Bool)) = Make.make 1
println "${nested:?}"
let flat: (I32, I32, Bool) = Make.make 1
println "${flat:?}"
let mixed: ((I32, I32), I32, (Bool, I32)) = Make.make (0 - 1)
println "${mixed:?}"
"#
    ));
    assert_eq!(
        output,
        "(1, (2, True))\n(1, 2, True)\n((-1, 0), 0, (True, 2))\n"
    );
}

/// A value of type `(...T)` can be bound before it is spread, whatever the
/// pack's length turns out to be.
#[cfg(unix)]
#[test]
fn pack_values_can_be_bound() {
    let output = run(r#"
use std.io.println

trait Make T {
    make: I32 -> T
}

impl Make I32 {
    make = n => n
}

impl<H, T where Make H, Make T> Make (H, ...T) {
    make = n => {
        let rest = Make.make.<T> (n + 1)
        (Make.make.<H> n, ...rest)
    }
}

let flat: (I32, I32, I32) = Make.make 1
println "${flat:?}"
let nested: (I32, (I32, I32)) = Make.make 1
println "${nested:?}"
"#);
    assert_eq!(output, "(1, 2, 3)\n(1, (2, 3))\n");
}

#[test]
fn rest_headers_match_only_products_of_their_kind() {
    let only_rest = r#"
trait Count T {
    count: () -> T
}

impl Count I32 {
    count = () => 1
}

impl<H, T where Count H, Count T> Count (H; ...T) {
    count = () => (Count.count.<H> (); ...Count.count.<T> ())
}
"#;
    check(&format!(
        "{only_rest}def ok = () => (I32; I32) :: Count.count ()\n"
    ))
    .unwrap_or_else(|errors| panic!("check: {errors:?}"));
    // A plain product doesn't match a slotted rest header.
    let errors = check_errors(&format!(
        "{only_rest}def plain = () => (I32, I32) :: Count.count ()\n"
    ));
    assert!(
        errors
            .iter()
            .any(|message| message.contains("no trait implementation")),
        "{errors:?}"
    );
    // The two-position minimum: `(H; ...T)` never matches `Bool` as `(Bool)`.
    let errors = check_errors(&format!(
        "{only_rest}def single = () => Bool :: Count.count ()\n"
    ));
    assert!(
        errors
            .iter()
            .any(|message| message.contains("no trait implementation")),
        "{errors:?}"
    );
}

#[test]
fn rest_headers_overlap_matching_products() {
    let errors = check_errors(&format!(
        "{MAKE}{}",
        r#"
impl Make (I32, I32) {
    make = n => (n, n)
}
"#
    ));
    assert!(
        errors
            .iter()
            .any(|message| message.contains("duplicate trait implementation")),
        "{errors:?}"
    );
    // A product too short for the rest header's prefix doesn't overlap it.
    check(
        r#"
trait Pick T {
    pick: () -> T
}

impl<A, B, C, T> Pick (A, B, C, ...T) {
    pick = () => Pick.pick ()
}

impl Pick (I32, I32) {
    pick = () => (1, 2)
}
"#,
    )
    .unwrap_or_else(|errors| panic!("check: {errors:?}"));
}

#[test]
fn packs_may_only_end_a_top_level_header_product() {
    let base = "trait Other T {\n    other: () -> T\n}\n";
    for header in [
        "impl<T> Other (...T, ...T) {\n    other = () => Other.other ()\n}\n",
        "impl<T> Other List<(I32, ...T)> {\n    other = () => Other.other ()\n}\n",
    ] {
        let errors = check_errors(&format!("{base}{header}"));
        assert!(
            errors
                .iter()
                .any(|message| message.contains("must end a top-level product")),
            "{header}: {errors:?}"
        );
    }
    let errors = check_errors(&format!(
        "{base}{}",
        "impl<H, T> Other (H, ...T, List<T>) {\n    other = () => Other.other ()\n}\n"
    ));
    assert!(
        errors
            .iter()
            .any(|message| message.contains("rest element")),
        "{errors:?}"
    );
}

/// `Show` consumes a product: `(head, ...tail)` binds the first element and
/// the rest, which its own implementation shows. A one-element rest is that
/// element, so a nested pair is shown as a pair.
const SHOW: &str = r#"
trait Show T {
    show: T -> String
}

impl Show I32 {
    show = n => "${n}"
}

impl Show Bool {
    show = b => if b { "yes" } else { "no" }
}

impl Show String {
    show = text => text
}

impl<H, T where Show H, Show T> Show (H, ...T) {
    show = (head, ...tail) => {
        let first = Show.show head
        let rest = Show.show tail
        "${first} [${rest}]"
    }
}

impl<H, T where Show H, Show T> Show (H; ...T) {
    show = (head; ...tail) => {
        let first = Show.show head
        let rest = Show.show tail
        "${first}; ${rest}"
    }
}
"#;

#[cfg(unix)]
#[test]
fn rest_patterns_take_products_apart_in_rest_implementations() {
    let output = run(&format!(
        "{SHOW}{}",
        r#"
use std.io.println

let flat: (I32, Bool, I32) = (1, True, 3)
println (Show.show flat)
let nested: (I32, (Bool, I32)) = (1, (False, 2))
println (Show.show nested)
let words: (String, String, String) = ("a", "b", "c")
println (Show.show words)
let slotted: (I32; Bool; I32) = (4; True; 5)
println (Show.show slotted)
"#
    ));
    assert_eq!(
        output,
        "1 [yes [3]]\n1 [no [2]]\na [b [c]]\n4; yes; 5\n"
    );
}

/// A pair has its own implementation, so the rest of `(A, B, C, ...T)` is at
/// least a pair, passed on as one value. Its pack may be empty, in a slotted
/// header too.
#[cfg(unix)]
#[test]
fn rest_implementations_with_more_fixed_positions_pass_their_rest_on() {
    let output = run(r#"
use std.io.println

trait Show T {
    show: T -> String
}

impl Show I32 {
    show = n => "${n}"
}

impl Show Bool {
    show = b => if b { "yes" } else { "no" }
}

impl<A, B where Show A, Show B> Show (A, B) {
    show = (a, b) => {
        let first = Show.show a
        let second = Show.show b
        "(${first}, ${second})"
    }
}

impl<A, B, C, T where Show A, Show (B, C, ...T)> Show (A, B, C, ...T) {
    show = (a, ...rest) => {
        let first = Show.show a
        let others = Show.show rest
        "${first} then ${others}"
    }
}

impl<A, B where Show A, Show B> Show (A; B) {
    show = (a; b) => {
        let first = Show.show a
        let second = Show.show b
        "(${first}; ${second})"
    }
}

impl<A, B, C, T where Show A, Show (B; C; ...T)> Show (A; B; C; ...T) {
    show = (a; ...rest) => {
        let first = Show.show a
        let others = Show.show rest
        "${first} then ${others}"
    }
}

let three: (I32, Bool, I32) = (1, True, 3)
println (Show.show three)
let four: (I32, Bool, I32, Bool) = (1, True, 3, False)
println (Show.show four)
let slotted_three: (I32; Bool; I32) = (1; False; 3)
println (Show.show slotted_three)
let slotted_four: (I32; Bool; I32; Bool) = (1; False; 3; True)
println (Show.show slotted_four)
"#);
    assert_eq!(
        output,
        "1 then (yes, 3)\n1 then yes then (3, no)\n1 then (no; 3)\n1 then no then (3; yes)\n"
    );
}

/// In a `let`, the rest of a concrete product is the product of its
/// remaining positions, keeping their names, or the one remaining value.
#[cfg(unix)]
#[test]
fn rest_patterns_bind_the_rest_of_a_concrete_product() {
    let output = run(r#"
use std.io.println

def go = () => {
    let triple: (I32, Bool, I32) = (1, True, 3)
    let (first, ...rest) = triple
    let (second, third) = rest
    let total: I32 = first + third
    println "${total} ${second} ${rest:?}"
    let (a, b, ...last) = triple
    println "${a} ${b} ${last}"
    let named: (x: I32, y: String, z: String) = (x: 1, y: "p", z: "q")
    let (x, ...others) = named
    println "${x} ${others:?}"
}

go ()
"#);
    assert_eq!(output, "4 True (True, 3)\n1 True 3\n1 (y: \"p\", z: \"q\")\n");
}

#[test]
fn rest_patterns_are_rejected_in_match_arms() {
    let errors = check_errors(
        "let value: (I32, I32) = (1, 2)\nlet first: I32 = match value {\n    (a, ...rest) => a,\n}\n",
    );
    assert!(
        errors
            .iter()
            .any(|message| message.contains("not allowed in a `match` pattern")),
        "{errors:?}"
    );
}

#[test]
fn rest_patterns_need_enough_fixed_positions() {
    let errors = check_errors(
        "def go = () => {\n    let pair: (I32, I32) = (1, 2)\n    let (a, b, c, ...rest) = pair\n    a\n}\n",
    );
    assert!(
        errors
            .iter()
            .any(|message| message.contains("elements before its rest element")),
        "{errors:?}"
    );
}

/// `Loud` reports when it is dropped, so a test can count each element's
/// drop.
const LOUD: &str = r#"
use std.cinterop.*
use std.ptr.*
use std.io.println

extern "c" {
    printf: (RawPtr<CChar>, ...) -> I32
}

type Loud wrap I32

impl Drop Loud {
    cleanup = Loud tag => {
        printf (c_string "drop %d\n", tag)
        ()
    }
}
"#;

/// A trait member that takes its argument owned has rest implementations
/// whose parameter is marked `move`: as a whole for a plain product, slot by
/// slot for a slotted one. Each element moves into its binding and is
/// dropped once.
#[cfg(unix)]
#[test]
fn owned_rest_implementations_move_each_element_once() {
    let output = run(&format!(
        "{LOUD}{}",
        r#"
trait Encode T {
    encode: move T -> String
}

impl Encode Loud {
    encode = move value => "loud"
}

impl Encode I32 {
    encode = move value => "${value}"
}

impl<H, T where Encode H, Encode T> Encode (H, ...T) {
    encode = move (head, ...tail) => {
        let first = Encode.encode head
        let others = Encode.encode tail
        "${first}, ${others}"
    }
}

impl<H, T where Encode H, Encode T> Encode (H; ...T) {
    encode = (move head; ...move tail) => {
        let first = Encode.encode head
        let others = Encode.encode tail
        "${first}; ${others}"
    }
}

def plain = () => {
    let value: (Loud, I32, Loud) = (Loud 1, 2, Loud 3)
    println (Encode.encode value)
}

def slotted = () => {
    let value: (Loud; I32; Loud) = (Loud 4; 5; Loud 6)
    println (Encode.encode value)
}

plain ()
slotted ()
"#
    ));
    assert_eq!(
        output,
        "drop 1\ndrop 3\nloud, 2, loud\ndrop 4\ndrop 6\nloud; 5; loud\n"
    );
}

/// A rest in a borrowed parameter borrows the value, so the same value can
/// be passed to the recursion twice and is dropped once, by its owner,
/// which drops its elements last to first.
#[cfg(unix)]
#[test]
fn borrowed_rest_recursions_leave_the_value_with_its_owner() {
    let output = run(&format!(
        "{LOUD}{SHOW}{}",
        r#"
impl Show Loud {
    show = value => "loud"
}

def go = () => {
    let value: (Loud, I32, Loud) = (Loud 1, 2, Loud 3)
    println (Show.show value)
    println (Show.show value)
}

go ()
"#
    ));
    assert_eq!(
        output,
        "loud [2 [loud]]\nloud [2 [loud]]\ndrop 3\ndrop 1\n"
    );
}

#[test]
fn borrowed_rests_cannot_be_moved_out() {
    let errors = check_errors(
        r#"
def consume = <T> move value: T => ()

trait Count T {
    count: T -> I32
}

impl Count I32 {
    count = value => 1
}

impl<H, T where Count H, Count T> Count (H, ...T) {
    count = (head, ...tail) => {
        consume tail
        1
    }
}
"#,
    );
    assert!(
        errors
            .iter()
            .any(|message| message.contains("cannot move out of a borrowed value")),
        "{errors:?}"
    );
}

/// A `let` with a rest destructures a borrowed product as any `let` does:
/// a `Copy` product is copied, and any other is rejected.
#[test]
fn rest_lets_on_borrowed_products_need_copy() {
    check(
        r#"
def total = triple: (I32, I32, I32) => {
    let (first, ...rest) = triple
    let (second, third) = rest
    first + second + third
}
"#,
    )
    .unwrap_or_else(|errors| panic!("check: {errors:?}"));
    let errors = check_errors(&format!(
        "{LOUD}{}",
        r#"
def first = triple: (Loud, Loud, Loud) => {
    let (first, ...rest) = triple
    ()
}
"#
    ));
    assert!(
        errors
            .iter()
            .any(|message| message.contains("cannot move out of a borrowed value")),
        "{errors:?}"
    );
}

/// `..._` builds no rest: on an owned value the discarded elements are
/// dropped at once, and the bound ones when their bindings go.
#[cfg(unix)]
#[test]
fn discarded_rests_drop_at_once() {
    let output = run(&format!(
        "{LOUD}{}",
        r#"
def go = () => {
    let value: (Loud, Loud, Loud) = (Loud 1, Loud 2, Loud 3)
    let (first, ..._) = value
    println "after"
}

go ()
"#
    ));
    assert_eq!(output, "drop 3\ndrop 2\nafter\ndrop 1\n");
}

/// `Fields` writes a product's elements with the names its labels bind, and
/// `Describe` adds the parentheses once, as `Lift` does with `LiftElements`.
/// Every fixed header element is labelled, so the rest passed on keeps the
/// names of its elements, and `Describe` labels its own header so its bound
/// on `Fields` keeps them too.
const FIELDS: &str = r#"
use std.string.__label_text

trait Describe T {
    describe: T -> String
}

trait Fields T {
    fields: T -> String
}

impl Describe I32 {
    describe = n => "${n}"
}

def field = <N where N <: String> (text: String) => String :: {
    let name = __label_text.<N> ()
    if (name == "") { text } else { "${name}: ${text}" }
}

impl<NA, NB, A, B where NA <: String, NB <: String, Describe A, Describe B> Fields ([NA]: A, [NB]: B) {
    fields = (a, b) => {
        let first = field.<NA> (Describe.describe a)
        let second = field.<NB> (Describe.describe b)
        "${first}, ${second}"
    }
}

impl<NA, NB, NC, A, B, C, T where NA <: String, NB <: String, NC <: String, Describe A, Fields ([NB]: B, [NC]: C, ...T)> Fields ([NA]: A, [NB]: B, [NC]: C, ...T) {
    fields = (a, ...rest) => {
        let first = field.<NA> (Describe.describe a)
        let others = Fields.fields rest
        "${first}, ${others}"
    }
}

impl<NA, NB, A, B where NA <: String, NB <: String, Describe A, Describe B> Fields ([NA]: A; [NB]: B) {
    fields = (a; b) => {
        let first = field.<NA> (Describe.describe a)
        let second = field.<NB> (Describe.describe b)
        "${first}; ${second}"
    }
}

impl<NA, NB, NC, A, B, C, T where NA <: String, NB <: String, NC <: String, Describe A, Fields ([NB]: B; [NC]: C; ...T)> Fields ([NA]: A; [NB]: B; [NC]: C; ...T) {
    fields = (a; ...rest) => {
        let first = field.<NA> (Describe.describe a)
        let others = Fields.fields rest
        "${first}; ${others}"
    }
}

impl<NA, NB, A, B where NA <: String, NB <: String, Fields ([NA]: A, [NB]: B)> Describe ([NA]: A, [NB]: B) {
    describe = value => {
        let fields = Fields.fields value
        "(${fields})"
    }
}

impl<NA, NB, NC, A, B, C, T where NA <: String, NB <: String, NC <: String, Fields ([NA]: A, [NB]: B, [NC]: C, ...T)> Describe ([NA]: A, [NB]: B, [NC]: C, ...T) {
    describe = value => {
        let fields = Fields.fields value
        "(${fields})"
    }
}

impl<NA, NB, A, B where NA <: String, NB <: String, Fields ([NA]: A; [NB]: B)> Describe ([NA]: A; [NB]: B) {
    describe = value => {
        let fields = Fields.fields value
        "(${fields})"
    }
}
"#;

#[cfg(unix)]
#[test]
fn labelled_rest_implementations_read_element_names() {
    let output = run(&format!(
        "{FIELDS}{}",
        r#"
use std.io.println

println (Describe.describe (x: 1, y: 2))
println (Describe.describe (1, 2))
println (Describe.describe (a: 1, b: 2, c: 3, d: 4))
println (Describe.describe (1, b: 2, 3))
println (Describe.describe (a: 1; 2))
println (Describe.describe (p: (x: 1, y: 2), 3, q: (4, 5, z: 6)))
"#
    ));
    assert_eq!(
        output,
        "(x: 1, y: 2)\n(1, 2)\n(a: 1, b: 2, c: 3, d: 4)\n(1, b: 2, 3)\n(a: 1; 2)\n\
         (p: (x: 1, y: 2), 3, q: (4, 5, z: 6))\n"
    );
}

/// The instances the program plans for the source function `template`.
fn instances(source: &str, template: &str) -> Vec<String> {
    let typed = check(source).unwrap_or_else(|errors| panic!("check: {errors:?}"));
    Lowerer::new()
        .lower(&typed)
        .unwrap_or_else(|errors| panic!("lower: {errors:?}"))
        .planned_instance_names(template)
}

/// Products that differ only in a name are different trait arguments, so
/// each gets an instance, and a labelled implementation reads its own name
/// in each.
#[test]
fn labelled_instances_read_the_names_of_their_own_products() {
    let source = r#"
use std.io.println
use std.string.__label_text

trait Tag T {
    tag: T -> String
}

impl<NA, NB, A, B where NA <: String, NB <: String> Tag ([NA]: A, [NB]: B) {
    tag = _ => __label_text.<NA> ()
}

println (Tag.tag (x: 1, y: 2))
println (Tag.tag (a: 1, y: 2))
"#;
    let names = instances(source, "tag");
    assert_eq!(names.len(), 2, "{names:?}");
    #[cfg(unix)]
    assert_eq!(run(source), "x\na\n");
}

#[test]
fn labels_name_one_header_element_by_a_string_parameter() {
    let base = "trait Tag T {\n    tag: T -> ()\n}\n";
    for (source, expected) in [
        (
            "def f = (value: ([N]: I32, I32)) => ()\n",
            "unknown type parameter `N` in element label",
        ),
        (
            "def f = <N where N <: String> (value: ([N]: I32, I32)) => ()\n",
            "only allowed in an implementation header's product",
        ),
        (
            "impl<N, A, B> Tag ([N]: A, B) {\n    tag = _ => ()\n}\n",
            "must be bounded `N <: String`",
        ),
        (
            "impl<N, A where N <: String> Tag ([N]: A, N) {\n    tag = _ => ()\n}\n",
            "can only name one element of the header",
        ),
        (
            "impl<N, A, B where N <: String> Tag ([N]: A, [N]: B) {\n    tag = _ => ()\n}\n",
            "can only name one element of the header",
        ),
    ] {
        let errors = check_errors(&format!("{base}{source}"));
        assert!(
            errors.iter().any(|message| message.contains(expected)),
            "{source}: {errors:?}"
        );
    }
}
