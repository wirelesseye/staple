//! Shared code-generation corpus and strict emission/structure tests.

/// Where one corpus program's source comes from.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CorpusSource {
    /// Source text inline in the corpus.
    Inline(&'static str),
    /// A path relative to the workspace root.
    File(&'static str),
}

/// What the CLI harness requires of one corpus program.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CorpusExpectation {
    /// The program declares a C symbol no library defines (the census
    /// programs' `inspect`), so it cannot link or run. The CLI harness checks strict compilation.
    CompileOnly,
    /// The program must compile strictly and match the pinned behavior.
    MustRun,
}

/// The generic artifact family a `MustRun` fixture must instantiate twice.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CorpusGenericArtifacts {
    /// A generic coroutine's `resume`/`cleanup` pair.
    CoroutinePairs,
    /// A generic reaction's runner.
    ReactionRunners,
    /// A generic `until`'s runner.
    UntilRunners,
    /// A generic derived binding's runner.
    DerivedRunners,
}

/// One code-generation corpus program.
#[doc(hidden)]
#[derive(Clone, Copy, Debug)]
pub struct CorpusProgram {
    /// Stable label used in reports and failure messages.
    pub name: &'static str,
    pub source: CorpusSource,
    /// The feature family exercised by the entry.
    pub topic: &'static str,
    /// What the CLI harness requires of the program.
    pub expectation: CorpusExpectation,
    /// Template names from the program's own module
    /// (matched against `LoweredFunction::name`). Every instance of each
    /// listed template must be fully emitted by the lowered emitter and
    /// defined with its catalog name. This is the per-feature gate that does not
    /// need a runnable program.
    pub emits: &'static [&'static str],
    /// The exact stdout a `MustRun` program prints. The CLI harness asserts it
    /// under the default emitter.
    pub expected_stdout: Option<&'static str>,
    /// A `MustRun` program that must end in an `llvm.trap` (killed by the
    /// platform's trap signal) under the default emitter.
    pub traps: bool,
    /// A `MustRun` program that must end in a Staple panic (exit status 1,
    /// with the message on stderr) under the default emitter.
    pub panics: bool,
    /// A `MustRun` program's generic artifact family: the in-process harness
    /// requires two distinct artifacts of it.
    pub generic_artifacts: Option<CorpusGenericArtifacts>,
}

const fn inline(name: &'static str, source: &'static str, topic: &'static str) -> CorpusProgram {
    CorpusProgram {
        name,
        source: CorpusSource::Inline(source),
        topic,
        expectation: CorpusExpectation::MustRun,
        emits: &[],
        expected_stdout: None,
        traps: false,
        panics: false,
        generic_artifacts: None,
    }
}

const fn file(name: &'static str, path: &'static str, topic: &'static str) -> CorpusProgram {
    CorpusProgram {
        name,
        source: CorpusSource::File(path),
        topic,
        expectation: CorpusExpectation::MustRun,
        emits: &[],
        expected_stdout: None,
        traps: false,
        panics: false,
        generic_artifacts: None,
    }
}

/// Requires distinct artifacts for multiple concrete generic instantiations.
const fn generic_artifact_fixture(
    mut program: CorpusProgram,
    generic_artifacts: CorpusGenericArtifacts,
) -> CorpusProgram {
    program.expectation = CorpusExpectation::MustRun;
    program.generic_artifacts = Some(generic_artifacts);
    program
}

/// Marks a corpus entry as unlinkable because its external symbol is undefined.
const fn compile_only(mut program: CorpusProgram) -> CorpusProgram {
    program.expectation = CorpusExpectation::CompileOnly;
    program
}

/// An entry that compiles strictly and runs identically under the default emitter.
const fn must_run(mut program: CorpusProgram) -> CorpusProgram {
    program.expectation = CorpusExpectation::MustRun;
    program
}

/// Requires a `MustRun` entry to end in an `llvm.trap` under the default
/// emitter.
const fn expect_trap(mut program: CorpusProgram) -> CorpusProgram {
    program.traps = true;
    program
}

/// Pins the exact stdout a `MustRun` entry prints under the default emitter.
const fn expect_stdout(mut program: CorpusProgram, stdout: &'static str) -> CorpusProgram {
    program.expected_stdout = Some(stdout);
    program
}

/// Names the functions the entry must fully emit.
const fn emits(mut program: CorpusProgram, templates: &'static [&'static str]) -> CorpusProgram {
    program.emits = templates;
    program
}

/// The shared code-generation corpus: the empty program, a non-generic
/// integer-arithmetic program, a two-module program with module globals and
/// initialization state, the artifact census programs plus an
/// every-artifact-family fixture, `staple-compiler/examples/*.sta` (excluding
/// `macros.sta`, covered by the standalone example gate), and `game_loop`
/// example.
#[doc(hidden)]
pub fn codegen_corpus() -> &'static [CorpusProgram] {
    &CORPUS
}

static CORPUS: [CorpusProgram; 161] = [
    // A generic body selects its sum alternative once; an instantiation that
    // makes two alternatives coincide must not reselect it.
    expect_stdout(
        must_run(emits(
            inline(
                "implicit_ok_parametric",
                concat!(
                    "use std.io.println\n",
                    "def success = <T, E> move value: T => Result<T, E> :: value\n",
                    "def success_body = <T, E> move value: T => Result<T, E> :: { value }\n",
                    "def failure = <T, E> move error: E => Result<T, E> :: error\n",
                    "def show = (result: Result<I32, I32>) => match result {\n",
                    "    Ok n => println \"ok ${n}\",\n",
                    "    n: I32 => println \"error ${n}\",\n",
                    "}\n",
                    "def parse = (flag: Bool) => Result<I32, String> :: when {\n",
                    "    flag => 42,\n",
                    "    else => \"bad\",\n",
                    "}\n",
                    "show (success.<I32, I32> 1)\n",
                    "show (success_body.<I32, I32> 2)\n",
                    "show (failure.<I32, I32> 3)\n",
                    "match parse True { Ok n => println \"parsed ${n}\", _ => println \"bad\" }\n",
                ),
                "implicit-ok-parametric",
            ),
            &["success", "success_body", "failure"],
        )),
        "ok 1\nok 2\nerror 3\nparsed 42\n",
    ),
    expect_stdout(
        must_run(emits(
            inline(
                "buffer_ownership",
                concat!(
                    "use std.io.println\n",
                    "use std.cinterop.(CString, c_string)\n",
                    "extern \"c\" { puts: CString -> I32 }\n",
                    "type Resource wrap CString\n",
                    "impl Drop Resource { cleanup = Resource value => { puts value; () } }\n",
                    "def discard = <T> move values: List<T> => () :: ()\n",
                    "def run = () => {\n",
                    "  let mut list: List<Resource> = List.new ()\n",
                    "  List.push list (Resource (c_string \"a\"))\n",
                    "  List.push list (Resource (c_string \"b\"))\n",
                    "  List.push list (Resource (c_string \"c\"))\n",
                    "  println \"pushed\"\n",
                    "  List.set_unchecked list 1 (Resource (c_string \"B\"))\n",
                    "  println \"set\"\n",
                    "  match List.set list 9 (Resource (c_string \"lost\")) {\n",
                    "    None() => println \"oob\",\n",
                    "    Some _ => println \"bad\",\n",
                    "  }\n",
                    "  drop list\n",
                    "  println \"dropped\"\n",
                    "  discard (List.singleton (Resource (c_string \"g\")))\n",
                    "  println \"end\"\n",
                    "}\n",
                    "run ()\n",
                ),
                "buffer-ownership",
            ),
            &["discard", "run"],
        )),
        "pushed\nb\nset\nlost\noob\na\nB\nc\ndropped\ng\nend\n",
    ),
    expect_stdout(
        must_run(emits(
            inline(
                "unique_ownership",
                concat!(
                    "use std.shared.(Shared)\n",
                    "use std.unique.(Unique)\n",
                    "use std.io.println\n",
                    "use std.ptr.(RawMutPtr)\n",
                    "use std.cinterop.(CString, c_string)\n",
                    "extern \"c\" { puts: CString -> I32 }\n",
                    "type Resource wrap CString\n",
                    "type Chain wrap (value: Resource, next: Option<Unique<Chain>>)\n",
                    "impl Drop Resource { cleanup = Resource value => { puts value; () } }\n",
                    "def make = <T> move value: T => Unique<T> :: Unique value\n",
                    "def take = <T> move owner: Unique<T> => T :: owner.*\n",
                    "def unpack: <T> move Unique<T> -> T = <T> move owner => Unique.into_inner owner\n",
                    "def inspect: <T> Unique<T> -> () = <T> _ => ()\n",
                    "def run = () => {\n",
                    "  let mut value = Unique (x: 1, y: 2)\n",
                    "  value.x = 3\n",
                    "  println \"${value.x} ${value.y}\"\n",
                    "  let mut tuple = Unique (10, 20)\n",
                    "  tuple[1] = 21\n",
                    "  println \"${tuple[0]} ${tuple[1]}\"\n",
                    "  let nested = Unique (Shared (x: 7, y: 8))\n",
                    "  println \"${nested.x}\"\n",
                    "  let mut shared = Shared (Unique (x: 1, y: 2))\n",
                    "  let mut alias = shared\n",
                    "  shared.x = { drop (Shared.replace (alias, Unique (x: 9, y: 8))); 42 }\n",
                    "  println \"${shared.x} ${shared.y}\"\n",
                    "  let r = make (Resource (c_string \"drop 1\"))\n",
                    "  let ptr = Unique.unsafe_into_raw r\n",
                    "  println \"raw\"\n",
                    "  let restored = Unique.unsafe_from_raw ptr\n",
                    "  drop restored\n",
                    "  let owner2 = make (Resource (c_string \"drop 2\"))\n",
                    "  let r2 = take owner2\n",
                    "  println \"taken\"\n",
                    "  drop r2\n",
                    "  let owner3 = make (Resource (c_string \"drop 3\"))\n",
                    "  let r3 = unpack owner3\n",
                    "  println \"unpacked\"\n",
                    "  drop r3\n",
                    "  drop (Unique (Unique (Resource (c_string \"drop 4\"))))\n",
                    "  drop (Unique ())\n",
                    "  let retained = Unique (Resource (c_string \"drop 5\"))\n",
                    "  inspect retained\n",
                    "  println \"retained\"\n",
                    "  drop retained\n",
                    "  let leaf = Chain (Resource (c_string \"leaf\"), None)\n",
                    "  let middle = Chain (Resource (c_string \"middle\"), Some (Unique leaf))\n",
                    "  let root = Chain (Resource (c_string \"root\"), Some (Unique middle))\n",
                    "  drop (Unique root)\n",
                    "  println \"done\"\n",
                    "}\n",
                    "run ()\n",
                ),
                "unique",
            ),
            &["make", "take", "unpack", "inspect", "run"],
        )),
        "3 2\n10 21\n7\n42 8\nraw\ndrop 1\ntaken\ndrop 2\nunpacked\ndrop 3\ndrop 4\nretained\ndrop 5\nleaf\nmiddle\nroot\ndone\n",
    ),
    expect_stdout(
        file(
            "generic_trait_members_values",
            "staple-compiler/tests/fixtures/generic_trait_members/values.sta",
            "generic-trait-members",
        ),
        "dynamic\n42\nTrue\n7\n13\n14\nmember effect\n15\nTrue\n16\n",
    ),
    expect_stdout(
        file(
            "generic_trait_members_dictionaries",
            "staple-compiler/tests/fixtures/generic_trait_members/dictionaries.sta",
            "generic-trait-members",
        ),
        "42\nbuilder\ndefault\n9\n7\nbound\n12\n3\neffect\n4\nTrue\nFalse\n5\n6\n21\n22\n23\n24\n25\neffect\n26\n27\n28\n29\nTrue\n5\neffect\n4\n30\n1\neffect\n1\n31\nTrue\n27\n28\n29\nFalse\n5\neffect\n4\n30\n1\neffect\n1\n31\nTrue\n40\nTrue\nTrue\n41\n42\n",
    ),
    expect_stdout(
        file(
            "generic_trait_members_static",
            "staple-compiler/tests/fixtures/generic_trait_members/static.sta",
            "generic-trait-members",
        ),
        "42\ngeneric\nTrue\ndefault\n7\n",
    ),
    expect_stdout(
        must_run(inline(
            "trait_dictionary_adapters",
            r#"use std.io.(IO, println)
use std.fmt.Display
use std.cmp.(Eq, Ord)
def show: <T where Display T> move T ->{IO} () = <T where Display T> move value => println "${value}"
let stored: <T where Display T> move T ->{IO} () = show
let int_show: move I32 ->{IO} () = stored
int_show 5
def apply: <A where Display A> move A ->{IO} () = <A where Display A> move a => {
    let narrowed: move A ->{IO} () = stored
    narrowed a
}
apply 6
let text: String = "seven"
apply text
def different: <T where Eq T> (T, T) -> Bool = <T where Eq T> (a, b) => Eq.ne (a; b)
let eq_poly: <T where Eq T> (T, T) -> Bool = different
let ord_poly: <U where Ord U> (U, U) -> Bool = eq_poly
println "${ord_poly (1, 2):?} ${ord_poly (3, 3):?}"
"#,
            "trait-dictionaries",
        )),
        "5\n6\nseven\nTrue False\n",
    ),
    expect_stdout(
        must_run(inline(
            "trait_dictionary_captures",
            r#"use std.io.(IO, println)
use std.fmt.Display
use std.cmp.(Eq, Ord)
let lam: <T where Display T> move T ->{IO} () = <T where Display T> move value => println "lambda ${value}"
lam 3
def compare: <T where Ord T> (T, T) -> Bool = <T where Ord T> (a, b) => Eq.ne (a; b)
let cmp: <T where Ord T> (T, T) -> Bool = compare
println "${cmp (1, 2):?} ${cmp (2, 2):?}"
def make: <A where Copy A, Display A> A -> (<T where Display T> move T ->{IO} ()) = <A where Copy A, Display A> prefix => {
    let inner: <T where Display T> move T ->{IO} () = <T where Display T> move value => println "${prefix} ${value}"
    inner
}
let made = make 100
made 7
let label: String = "x"
made label
type Wrapped<T> wrap T
impl<T where Display T> Display Wrapped<T> { fmt = (Wrapped inner, mut formatter) => Display.fmt (inner, formatter) }
def call_with_wrapped: <A where Display A> move A ->{IO} () = <A where Display A> move a => {
    let poly: <T where Display T> move T ->{IO} () = lam
    poly (Wrapped a)
}
call_with_wrapped 55
def make_wrapped: <A where Copy A, Display A> A -> (<T where Display T> move T ->{IO} ()) = <A where Copy A, Display A> prefix => make (Wrapped prefix)
let wrapped_made = make_wrapped 9
wrapped_made 1
let wrapped_again = make_wrapped 10
wrapped_again 2
wrapped_made 3
"#,
            "trait-dictionaries",
        )),
        "lambda 3\nTrue False\n100 7\n100 x\nlambda 55\n9 1\n10 2\n9 3\n",
    ),
    expect_stdout(
        must_run(inline(
            "trait_dictionary_subsumption",
            r#"use std.io.(IO, println)
use std.fmt.Display
type Wrapped<T> wrap T
impl<T where Display T> Display Wrapped<T> { fmt = (Wrapped inner, mut formatter) => Display.fmt (inner, formatter) }
def show: <T where Display T> move T ->{IO} () = <T where Display T> move value => println "${value}"
let stored: <T where Display T> move T ->{IO} () = show
let wrapped_show: <U where Display U> move Wrapped<U> ->{IO} () = stored
wrapped_show (Wrapped 5)
def local: () ->{IO} () = () => {
    let inner: <U where Display U> move Wrapped<U> ->{IO} () = stored
    inner (Wrapped 6)
}
local ()
"#,
            "trait-dictionaries",
        )),
        "5\n6\n",
    ),
    expect_stdout(
        must_run(inline(
            "trait_dictionary_structural",
            r#"use std.shared.(Shared)
use std.io.(IO, println)
use std.fmt.Display
def first: <T where Copy T> (T, T) -> T = <T where Copy T> pair => pair[USize :: 0]
def second: <T where Copy T> (T, T) -> T = <T where Copy T> pair => pair[USize :: 1]
let stored_first: <T where Copy T> (T, T) -> T = first
let stored_second: <T where Copy T> (T, T) -> T = second
println "${stored_first (3, 4)} ${stored_second (3, 4)}"
def put: <T where Copy T> (mut (T, T), T) -> () = <T where Copy T> (mut pair, value) => { pair[USize :: 1] = value }
let stored_put: <T where Copy T> (mut (T, T), T) -> () = put
let mut pair = (1, 2)
stored_put (pair, 9)
println "${pair[USize :: 1]}"
def total: <T where Copy T, Display T> (T, T, T) ->{IO} () = <T where Copy T, Display T> triple => {
    for item in triple { println "${item}" }
}
let stored_total: <T where Copy T, Display T> (T, T, T) ->{IO} () = total
stored_total (7, 8, 9)
def get_shared: <T where Copy T> Shared<(T, T)> -> T = <T where Copy T> r => r[USize :: 0]
let stored_get_shared: <T where Copy T> Shared<(T, T)> -> T = get_shared
println "${stored_get_shared (Shared (5, 6))}"
def put_shared: <T where Copy T> (mut Shared<(T, T)>, T) -> () = <T where Copy T> (mut r, value) => { r[USize :: 1] = value }
let stored_put_shared: <T where Copy T> (mut Shared<(T, T)>, T) -> () = put_shared
let mut cell: Shared<(I32, I32)> = Shared (1, 2)
stored_put_shared (cell, 11)
println "${cell[USize :: 1]}"
"#,
            "trait-dictionaries",
        )),
        "3 4\n9\n7\n8\n9\n5\n11\n",
    ),
    expect_stdout(
        must_run(inline(
            "trait_dictionary_members",
            r#"use std.io.(IO, println)
use std.fmt.Display
use std.ops.Add
trait Speak T { speak: T ->{IO} () }
impl Speak I32 { speak = value => println "int ${value}" }
type Cat wrap I32
impl Speak Cat { speak = Cat value => println "cat ${value}" }
def twice: <T where Speak T, Copy T> T ->{IO} () = <T where Speak T, Copy T> value => { Speak.speak value; Speak.speak value }
let speak_twice: <T where Speak T, Copy T> T ->{IO} () = twice
speak_twice 1
speak_twice (Cat 2)
trait Describe T {
    name: T -> String
    describe: T -> String = value => "<${name value}>"
}
impl Describe I32 { name = value => "int" }
type Dog wrap I32
impl Describe Dog { name = Dog value => "dog"
    describe = Dog value => "DOG!" }
def describe_value: <T where Describe T> move T ->{IO} () = <T where Describe T> move value => println (Describe.describe value)
let describe_stored: <T where Describe T> move T ->{IO} () = describe_value
describe_stored 1
describe_stored (Dog 2)
def sum: <T where Add T, Copy T> (T, T) -> T = <T where Add T, Copy T> (a, b) => a + b
let sum_stored: <T where Add T, Copy T> (T, T) -> T = sum
println "${sum_stored (1, 2)} ${sum_stored (1.5, 2.25)}"
type Wrapped<T> wrap T
impl<T where Display T> Display Wrapped<T> { fmt = (Wrapped inner, mut formatter) => Display.fmt (inner, formatter) }
let wrap_value: <T where Display T> move T -> Wrapped<T> = Wrapped
let wrapped = wrap_value 5
println "${wrapped}"
def id: <T> move T -> T = <T> move x => x
let identity_bounded: <T where Display T> move T -> T = id
let answer: I32 = identity_bounded 7
println "${answer}"
"#,
            "trait-dictionaries",
        )),
        "int 1\nint 1\ncat 2\ncat 2\n<int>\nDOG!\n3 3.75\n5\n7\n",
    ),
    expect_stdout(
        must_run(inline(
            "trait_dictionary_values",
            r#"use std.io.(IO, println)
use std.fmt.Display
use std.string.ToString
def show: <T where Display T> move T ->{IO} () = <T where Display T> move value => println "${value}"
let stored: <T where Display T> move T ->{IO} () = show
def twice: (<T where Display T> move T ->{IO} ()) ->{IO} () = print => {
    print 42
    print.<String> "text"
}
twice stored
def describe: <T where Display T> T -> String = <T where Display T> value => ToString.to_string value
let described: <T where Display T> T -> String = describe
println (described 7)
"#,
            "trait-dictionaries",
        )),
        "42\ntext\n7\n",
    ),
    expect_stdout(
        must_run(inline(
            "trait_dictionary_builder",
            r#"use std.io.(IO, println)
use std.fmt.Display
use std.string.ToString
use std.clone.Clone
use std.cmp.Eq
trait Measure T { measure: T -> I32 }
type MeasuredBox<T> wrap T
impl Measure I32 { measure = value => value }
impl<T where Measure T> Measure MeasuredBox<T> { measure = MeasuredBox value => Measure.measure value + 1 }
def measured: <T where Measure T> T -> I32 = <T where Measure T> value => Measure.measure value
def nested: <T where Measure T> move T -> I32 = <T where Measure T> move value => measured (MeasuredBox value)
def twice: <T where Measure T> move T -> I32 = <T where Measure T> move value => measured (MeasuredBox (MeasuredBox value))
def describe: <T where Display T> T -> String = <T where Display T> value => ToString.to_string value
println "${nested 4} ${twice 4} ${describe 42} ${describe 7}"
"#,
            "trait-dictionaries",
        )),
        "5 6 42 7\n",
    ),
    expect_stdout(
        must_run(inline(
            "trait_dictionary_environment",
            r#"use std.io.(IO, println)
use std.cmp.(Eq, Ord)
trait Measure T { measure: T -> I32 }
impl Measure I32 { measure = value => value }
type Boxed wrap I32
impl Measure Boxed { measure = Boxed value => value + 100 }
def measured: <T where Measure T> T -> I32 = <T where Measure T> value => Measure.measure value
def forward: <T where Measure T> T -> I32 = <T where Measure T> value => measured value
def twice: <T where Measure T> (T, T) -> I32 = <T where Measure T> (a, b) => Measure.measure a + Measure.measure b
def compare: <T where Ord T> (T, T) -> Bool = <T where Ord T> (a, b) => Eq.ne (a; b)
println "${measured 5} ${forward (Boxed 7)} ${twice (1, 2)} ${compare (1, 2):?} ${compare (3, 3):?}"
"#,
            "trait-dictionaries",
        )),
        "5 107 3 True False\n",
    ),
    expect_stdout(
        must_run(inline(
            "trait_dictionary_compound_baseline",
            r#"use std.io.(IO, println)
use std.clone.Clone
use std.fmt.(Display, Debug)
use std.cmp.Eq
use std.index.(Index, MutateIndex)
trait Measure T { measure: T -> I32 }
type MeasuredBox<T> wrap T
impl<T where Measure T> Measure MeasuredBox<T> { measure = MeasuredBox value => Measure.measure value }
impl Measure I32 { measure = value => value }
type MeasuredNumber wrap I32
impl Eq MeasuredNumber {
    eq = (MeasuredNumber a; MeasuredNumber b) => a == b
    ne = (a; b) => False
}
def measured: <T where Measure T> T -> I32 = <T where Measure T> value => Measure.measure value
def nested: <T where Measure T> move T -> I32 = <T where Measure T> move value => measured (MeasuredBox value)
def equal: <T where Eq T> (T, T) -> Bool = <T where Eq T> (a, b) => Eq.ne (a; b)
def index: <T where Index T USize> T -> Index.Output T USize = <T where Index T USize> value => value[USize :: 0]
def replace: <T where MutateIndex T USize> (mut T, move MutateIndex.Value T USize) -> () = <T where MutateIndex T USize> (mut target, move value) => { target[USize :: 0] = value }
def debug_sum: <T where Debug T> move T ->{IO} () = <T where Debug T> move value => {
    let sum: T | String = value
    println "${sum:?}"
}
def clone_list: <T where Clone T> List<T> -> List<T> = <T where Clone T> value => Clone.clone value
def walk: <T where Display T> move List<T> ->{IO} () = <T where Display T> move values => {
    for value in values { println "${value}" }
}
def capture: <T where Copy T, Measure T> T -> (() -> I32) = <T where Copy T, Measure T> value => () => Measure.measure value
def callback: <T where Measure T> (move T, T -> I32) -> I32 = <T where Measure T> (move value, f) => f value
def run: () ->{IO} () = () => {
println "${nested 4} ${equal (MeasuredNumber 1, MeasuredNumber 2):?}"
let values = List.singleton 8
let mut copied = clone_list values
let first: I32 = index.<List<I32>> copied
println "${first}"
replace.<List<I32>> (copied, 11)
walk copied
debug_sum 12
let held = capture 9
println "${held ()} ${callback (10, (value: I32) => measured value)}"
}
run ()
"#,
            "trait-dictionaries",
        )),
        "4 False\n8\n11\n12\n9 10\n",
    ),
    expect_stdout(
        must_run(inline(
            "trait_dictionary_static_baseline",
            r#"use std.io.(IO, println)
use std.clone.Clone
use std.fmt.(Display, Debug)
use std.string.ToString
use std.cmp.(Eq, Ord)
def describe: <T where Display T> T -> String = <T where Display T> value => ToString.to_string value
def forward: <T where Display T> T -> String = <T where Display T> value => describe value
def compare: <T where Ord T> (T, T) -> Bool = <T where Ord T> (a, b) => Eq.ne (a; b)
def duplicate: <T where Clone T> T -> T = <T where Clone T> value => Clone.clone value
def member: <T where Display T> T -> String = <T where Display T> value => {
    let convert: T -> String = ToString.to_string
    convert value
}
def debug_pair: <T where Debug T> move T ->{IO} () = <T where Debug T> move value => println "${(value, 1):?}"
println (forward 42)
println (forward "text")
println "${compare (1, 2):?} ${duplicate 7} ${member 9}"
debug_pair 5
"#,
            "trait-dictionaries",
        )),
        "42\ntext\nTrue 7 9\n(5, 1)\n",
    ),
    expect_stdout(
        must_run(inline(
            "from_types",
            concat!(
                "use std.io.println\n",
                "type Meters from F64\n",
                "type Label from String\n",
                "type Triple from (I32, I32, I32)\n",
                "type Other\n",
                "def show: Meters -> F64 = meters => meters.*\n",
                "def kind: Meters | Other -> String = value => match value {\n",
                "    meters: Meters => \"meters ${meters.*}\",\n",
                "    _: Other => \"other\",\n",
                "}\n",
                "def describe: Bool | I32 -> String = value => match value {\n",
                "    True => \"yes\",\n",
                "    False => \"no\",\n",
                "    number: I32 => \"${number}\",\n",
                "}\n",
                "def bump: Option<I32> -> Option<I32> = value => {\n",
                "    let ?Some(number) = value\n",
                "    Some (number + 1)\n",
                "}\n",
                "def unwrap: Option<I32> -> I32 = value => match value {\n",
                "    Some number => number,\n",
                "    None => 0,\n",
                "}\n",
                "def run = () => {\n",
                "    let distance = 2.5\n",
                "    let label: Label = \"route\"\n",
                "    let mut triple: Triple = (1, 2, 3)\n",
                "    triple.*[1] = 20\n",
                "    println \"${show 1.5} ${show distance} ${label.*}\"\n",
                "    println \"${kind 4.0} ${describe True} ${describe 7}\"\n",
                "    println \"${unwrap (bump (Some 4))} ${unwrap (bump None)} ${triple.*[1]}\"\n",
                "}\n",
                "run ()\n",
            ),
            "types",
        )),
        "1.5 2.5 route\nmeters 4 yes 7\n5 0 20\n",
    ),
    expect_stdout(
        must_run(inline(
            "parameter_products",
            concat!(
                "use std.io.println\n",
                "type Inputs = (I32; I32)\n",
                "type Callable<Args, Result> = Args -> Result\n",
                "type Add = Callable<Inputs, I32>\n",
                "type Handler<Args> wrap (callback: Args -> I32, label: String)\n",
                "def add: Add = (a; b) => a + b\n",
                "def keep: <A> (Handler<A>; A -> I32) -> Handler<A> = <A> (handler; callback) => Handler (callback: callback, label: handler.label)\n",
                "def forward: <A> (A -> I32) -> A -> I32 = <A> f => f\n",
                "let handler: Handler<Inputs> = Handler (callback: add, label: \"sum\")\n",
                "let kept = keep handler add\n",
                "let callback: Inputs -> I32 = forward add\n",
                "println \"${add 1 2}\"\n",
                "println \"${kept.callback 3 4}\"\n",
                "println \"${callback 5 6}\"\n",
            ),
            "parameter-products",
        )),
        "3\n7\n11\n",
    ),
    expect_stdout(must_run(inline("empty", "", "core")), ""),
    expect_stdout(
        must_run(inline(
            "integer_arithmetic",
            concat!(
                "def plus: (I32, I32) -> I32 = (left, right) => left + right\n",
                "let first = plus (1, 2)\n",
                "let second = first + 3\n",
            ),
            "core",
        )),
        "",
    ),
    expect_stdout(
        must_run(inline(
            "module_globals",
            concat!(
                "mod first {\n",
                "    pub let base = 1\n",
                "    pub let doubled = base + base\n",
                "}\n",
                "mod second {\n",
                "    pub let extra = 3\n",
                "    pub let total = extra + extra\n",
                "}\n",
                "let answer = first.doubled + second.total\n",
            ),
            "core",
        )),
        "",
    ),
    expect_stdout(
        must_run(inline(
            "census_constructor_adapters",
            concat!(
                "use std.shared.(Shared)\n",
                "type Point wrap (I32, I32)\n",
                "let make: () -> ((I32, I32) -> Point) = () => Point\n",
                "type Resource wrap I32\n",
                "impl Drop Resource { cleanup = Resource value => () }\n",
                "let make_resource: () -> (Resource -> Shared<Resource>) = () => Shared\n",
                "def shared_maker: <T where Copy T> () -> (T -> Shared<T>) = <T where Copy T> () => Shared\n",
                "let maker_i32: I32 -> Shared<I32> = shared_maker ()\n",
                "let maker_u8: U8 -> Shared<U8> = shared_maker ()\n",
            ),
            "core",
        )),
        "",
    ),
    expect_stdout(
        must_run(inline(
            "census_structural_methods",
            concat!(
                "use std.shared.(Shared)\n",
                "def show_pair: (I32, I32) -> String = pair => \"${pair:?}\"\n",
                "def pick: Bool -> (I32 | U8) = condition => when { condition => 1, else => (U8 :: 1) }\n",
                "def show_sum: (I32 | U8) -> String = value => \"${value:?}\"\n",
                "def index_mixed: (U8, I32) -> (I32 | U8) = pair => pair[0]\n",
                "def count_pair: (U8, I32) -> I32 = pair => {\n",
                "  let mut count = 0\n",
                "  for item in pair { count = count + 1 }\n",
                "  count\n",
                "}\n",
                "def deref_mixed: (Shared<(U8, I32)>) -> (I32 | U8) = reference => reference[0]\n",
                "let a = show_pair (1, 2)\n",
                "let b = show_sum (pick True)\n",
                "let c = index_mixed ((U8 :: 1), 2)\n",
                "let d = count_pair ((U8 :: 1), 2)\n",
                "let e = deref_mixed (Shared ((U8 :: 1), 2))\n",
            ),
            "core",
        )),
        "",
    ),
    compile_only(inline(
        "census_cleanup",
        concat!(
            "use std.cinterop.(CString, c_string)\n",
            "use std.buffer.*\n",
            "extern \"c\" { inspect: CString -> I32 }\n",
            "extern \"c\" { abs: I32 -> I32 }\n",
            "def capture: move CString -> (() -> I32) = move value => () => inspect value\n",
            "def counter: () -> I32 = () => {\n",
            "  let mut total = 0\n",
            "  let bump = () => { total = total + 1 }\n",
            "  total\n",
            "}\n",
            "let mut strings: Buffer<CString> = Buffer.with_capacity (USize :: 2)\n",
            "let run = capture (c_string \"x\")\n",
            "let absolute = abs\n",
            "let counted = counter ()\n",
        ),
        "core",
    )),
    compile_only(inline(
        "census_coroutines_and_runners",
        concat!(
            "use std.coroutine.*\n",
            "use std.cinterop.(CString, c_string)\n",
            "extern \"c\" { inspect: CString -> I32 }\n",
            "let signal flag = 0\n",
            "def task: () -> Coroutine{}<I32> = () => coro { 1 }\n",
            "def owning: move CString -> Coroutine{}<I32> = move value => coro { inspect value; 1 }\n",
            "def peek: <T> T -> I32 = <T> _ => 1\n",
            "def generic: <T where Copy T> T -> Coroutine{}<I32> = <T where Copy T> value => coro { peek value; 1 }\n",
            "def waiting: () -> Coroutine{Reactive}<()> = () => coro {\n",
            "  let _ = await (until { flag >= 1 })\n",
            "  ()\n",
            "}\n",
            "let a = task ()\n",
            "let b = owning (c_string \"x\")\n",
            "let c: Coroutine{}<I32> = generic 1\n",
            "let d: Coroutine{}<I32> = generic (U8 :: 1)\n",
            "let e = with Reactive = reactive_scope () { waiting () }\n",
            "let f = with Reactive = reactive_scope () { reaction { () } }\n",
            "let doubled = flag + flag\n",
        ),
        "core",
    )),
    compile_only(inline(
        "all_artifact_families",
        concat!(
            "use std.shared.(Shared)\n",
            "use std.coroutine.*\n",
            "use std.cinterop.(CString, c_string)\n",
            "use std.buffer.*\n",
            "extern \"c\" { inspect: CString -> I32 }\n",
            "extern \"c\" { abs: I32 -> I32 }\n",
            "type Point wrap (I32, I32)\n",
            "let make_point: () -> ((I32, I32) -> Point) = () => Point\n",
            "let pair = (1, 2)\n",
            "let shown = \"${pair:?}\"\n",
            "type Resource wrap I32\n",
            "impl Drop Resource { cleanup = Resource value => () }\n",
            "let reference: Shared<Resource> = Shared (Resource 1)\n",
            "def capture: move CString -> (() -> I32) = move value => () => inspect value\n",
            "def counter: () -> I32 = () => {\n",
            "  let mut total = 0\n",
            "  let bump = () => { total = total + 1 }\n",
            "  total\n",
            "}\n",
            "let mut strings: Buffer<CString> = Buffer.with_capacity (USize :: 1)\n",
            "let run = capture (c_string \"x\")\n",
            "let counted = counter ()\n",
            "let absolute = abs\n",
            "let signal flag = 0\n",
            "def task: () -> Coroutine{}<I32> = () => coro { 1 }\n",
            "def waiting: () -> Coroutine{Reactive}<()> = () => coro {\n",
            "  let _ = await (until { flag >= 1 })\n",
            "  ()\n",
            "}\n",
            "let started = task ()\n",
            "let reaction_scope = with Reactive = reactive_scope () { reaction { () } }\n",
            "let coroutine_scope = with Reactive = reactive_scope () { waiting () }\n",
            "let doubled = flag + flag\n",
        ),
        "core",
    )),
    expect_stdout(
        must_run(file(
            "example_c_interop",
            "staple-compiler/examples/c_interop.sta",
            "core",
        )),
        "hello, world!\nowned Staple String\nCString round trip\n",
    ),
    expect_stdout(
        must_run(file(
            "example_coroutines",
            "staple-compiler/examples/coroutines.sta",
            "core",
        )),
        "-- pump 1 --\nworker 4: start\nworker 9: start\npump 1: executed=4 ready=2\n-- pump 2 --\nworker 4: done\ngreeter: host sent 200\npump 2: executed=4 ready=1\n-- pump 3 --\nconsumer: worker produced 40\npump 3: executed=1 ready=0\ndoomed finished: True\nscope closed\n",
    ),
    expect_stdout(
        must_run(file(
            "example_hello_world",
            "staple-compiler/examples/hello_world.sta",
            "core",
        )),
        "Hello, world!\n",
    ),
    expect_stdout(
        must_run(file(
            "example_language_tour",
            "staple-compiler/examples/language_tour.sta",
            "core",
        )),
        "Staple language tour\nProducts, closures, nested patterns, and operators evaluated successfully.\nResults: 2026, 42, 42, 7.\nRadix and separator literals: 16711680, 5, 1000000.\n",
    ),
    expect_stdout(
        must_run(file(
            "example_list_and_collections",
            "staple-compiler/examples/list_and_collections.sta",
            "core",
        )),
        "8\n8\n0\n7\n128\n7\n7\n3\n",
    ),
    expect_stdout(
        must_run(file(
            "example_modules_and_imports",
            "staple-compiler/examples/modules_and_imports.sta",
            "core",
        )),
        "module imports\nStart: 0, 0.\nFinish: 20, 22.\nNamespace, selected, renamed, and glob imports evaluated successfully.\n",
    ),
    expect_stdout(
        must_run(file(
            "example_signals_and_reactions",
            "staple-compiler/examples/signals_and_reactions.sta",
            "core",
        )),
        "count: 0, doubled: 0\ncount: 3, doubled: 6\ninitial snapshot: 0, current count: 3\n",
    ),
    expect_stdout(
        must_run(file(
            "example_sums_and_propagation",
            "staple-compiler/examples/sums_and_propagation.sta",
            "core",
        )),
        "found\nnot found\nExplicit return: 42.\n",
    ),
    expect_stdout(
        must_run(file(
            "example_traits_and_generics",
            "staple-compiler/examples/traits_and_generics.sta",
            "core",
        )),
        "integer\ntrue\n",
    ),
    expect_stdout(
        must_run(file(
            "example_types_and_matching",
            "staple-compiler/examples/types_and_matching.sta",
            "core",
        )),
        "Results: 42, 1.\nNominal patterns, generic constructors, and singleton matches evaluated successfully.\ndifferent\n",
    ),
    // A two-module program: `main.sta` resolves `use game.*` against its own
    // directory.
    expect_stdout(
        must_run(file(
            "example_game_loop",
            "staple-compiler/examples/game_loop/main.sta",
            "core",
        )),
        "fixed tick 1\nfixed tick 2\nfixed tick 3\nentity destroyed\nwall sleeper woke: wall_ms=300\nfinal: game_ms=100 wall_ms=400 frame=4 fixed=3\n",
    ),
    expect_stdout(
        must_run(
            // Calls, callable values, closures, resources, and intrinsics. Each
            // entry names the functions its `emits` list must fully emit.
            emits(
                inline(
                    "calls_generic",
                    concat!(
                        "def identity: <T> move T -> T = <T> move value => value\n",
                        "def first: <T where Copy T> T -> T = <T where Copy T> value => value\n",
                        "let one = identity 41\n",
                        "let text = identity \"hello\"\n",
                        "let two = first 2\n",
                        "let total = one + two\n",
                    ),
                    "calls",
                ),
                &["identity", "first"],
            ),
        ),
        "",
    ),
    expect_stdout(
        must_run(emits(
            inline(
                "calls_curried_defaults",
                concat!(
                    "type Sum3 from (I32, b: I32 = 2, c: I32 = 3)\n",
                    "def sum3: Sum3 -> I32 = args => {\n",
                    "    let (a, b, c) = args\n",
                    "    a + b + c\n",
                    "}\n",
                    "def pair_of: (I32, I32) -> (I32, I32) = (left, right) => (left, right)\n",
                    "def total: () -> I32 = () => sum3 (1, .c: 9)\n",
                    "def spread: (I32, I32) -> I32 = (left, right) => {\n",
                    "    let pair = pair_of (left, right)\n",
                    "    sum3 (1, ...pair)\n",
                    "}\n",
                    "def curried: I32 -> I32 -> I32 = a => b => a + b\n",
                    "let value = total ()\n",
                    "let spread_value = spread (4, 5)\n",
                    "let make = curried 1\n",
                    "let curried_value = make 2\n",
                ),
                "calls",
            ),
            &["total", "spread", "curried", "sum3", "pair_of"],
        )),
        "",
    ),
    expect_stdout(
        must_run(emits(
            inline(
                "calls_mutation",
                concat!(
                    "type MoveOnly wrap I32\n",
                    "impl !Copy MoveOnly {}\n",
                    "def bump: mut I32 -> () = mut target => { target = target + 1 }\n",
                    "def borrow: MoveOnly -> I32 = value => 1\n",
                    "def exercise: I32 -> I32 = seed => {\n",
                    "    let mut total = seed\n",
                    "    bump total\n",
                    "    bump (seed + 1)\n",
                    "    let value = MoveOnly 2\n",
                    "    total + borrow value + borrow (MoveOnly 3)\n",
                    "}\n",
                    "let result = exercise 1\n",
                ),
                "calls",
            ),
            &["bump", "borrow", "exercise"],
        )),
        "",
    ),
    expect_stdout(
        must_run(emits(
            inline(
                "closures_captures",
                concat!(
                    "type MoveOnly wrap I32\n",
                    "impl !Copy MoveOnly {}\n",
                    // A `move T` parameter cannot be moved into a nested closure
                    // (the checker rejects moving out of the borrowed parameter
                    // storage), so the value-capture case uses a `Copy` bound; the
                    // move-into-closure shape is covered by `extern_values` and
                    // `constructors`.
                    "def keeper: <T where Copy T> T -> (() -> T) = <T where Copy T> value => () => value\n",
                    "def counter: <T where Copy T> T -> (() ->{state.read} T) = <T where Copy T> start => {\n",
                    "    let mut total = start\n",
                    "    let current = () => total\n",
                    "    current\n",
                    "}\n",
                    "def reader: <T, effect E> (() ->{E} T) ->{E} T = <T, effect E> callback => callback ()\n",
                    "def consume: MoveOnly -> I32 = value => 1\n",
                    "def borrowed: MoveOnly -> I32 = value => {\n",
                    "    let peek = () => consume value\n",
                    "    peek ()\n",
                    "}\n",
                    "let held = keeper 7\n",
                    "let counted = counter 0\n",
                    "let first = reader held\n",
                    "let second = reader counted\n",
                    "let third = borrowed (MoveOnly 4)\n",
                ),
                "calls",
            ),
            &["keeper", "counter", "reader", "borrowed", "consume"],
        )),
        "",
    ),
    expect_stdout(
        must_run(emits(
            inline(
                "extern_values",
                concat!(
                    "use std.cinterop.(CString, c_string)\n",
                    "extern \"c\" {\n",
                    "    puts: CString -> I32\n",
                    "}\n",
                    "def call_extern: CString -> I32 = value => puts value\n",
                    // An extern used as a closure value inside a function (the
                    // `ExternAdapterValue` adapter), not only in an initializer.
                    "def extern_value: () -> (CString -> I32) = () => puts\n",
                    "let adapter = extern_value ()\n",
                    "let owned = c_string \"staple\\n\"\n",
                    "let first = call_extern owned\n",
                    "let second = puts (c_string \"again\\n\")\n",
                    "let as_value = puts\n",
                ),
                "calls",
            ),
            &["call_extern", "extern_value"],
        )),
        "staple\n\nagain\n\n",
    ),
    expect_stdout(
        must_run(emits(
            inline(
                "constructors",
                concat!(
                    "use std.shared.(Shared)\n",
                    "type Point wrap (I32, I32)\n",
                    "type Resource wrap I32\n",
                    "impl Drop Resource { cleanup = Resource value => () }\n",
                    "def make: I32 -> Point = x => Point (x, x)\n",
                    "def call_make: I32 -> Point = x => make x\n",
                    // A managed `Shared` construction inside a function, so the
                    // payload-finalizer path is a focus body, not only an
                    // initializer.
                    "def make_shared: I32 -> Shared<Resource> = x => Shared (Resource x)\n",
                    "let made = make_shared 5\n",
                    "let point = Point (1, 2)\n",
                    "let reference: Shared<Resource> = Shared (Resource 1)\n",
                    "let make_point: () -> ((I32, I32) -> Point) = () => Point\n",
                    "let point_value = make_point ()\n",
                    "let second = point_value (3, 4)\n",
                ),
                "calls",
            ),
            &["make", "call_make", "make_shared"],
        )),
        "",
    ),
    expect_stdout(
        must_run(emits(
            inline(
                "resources_with",
                concat!(
                    "pub type Counter wrap pub (value: I32)\n",
                    "def get: () ->{Counter} I32 = () => 1\n",
                    "def forward: () ->{Counter} I32 = () => get ()\n",
                    "def value_of: Counter -> I32 = counter => counter.value\n",
                    "def read: () ->{Counter} I32 = () => value_of (resource Counter)\n",
                    // A resource assignment place through a `with mut` provider.
                    "def bump: () ->{mut Counter} () = () => {\n",
                    "    (resource Counter).value = 1\n",
                    "}\n",
                    "def run: I32 -> I32 = seed => {\n",
                    "    let counter = Counter (value: seed)\n",
                    "    with Counter = counter { forward () + read () }\n",
                    "}\n",
                    "let mut shared = Counter (value: 0)\n",
                    "with mut Counter = shared { bump () }\n",
                ),
                "calls",
            ),
            &["get", "forward", "value_of", "read", "run", "bump"],
        )),
        "",
    ),
    expect_stdout(
        must_run(emits(
            inline(
                "numeric_intrinsics",
                concat!(
                    "use std.list.List\n",
                    "use std.string.ToString\n",
                    "def integers: (I32, I32) -> I32 = (left, right) => left + right * left - right / left\n",
                    "def compare: (I32, I32) -> Bool = (left, right) => left < right\n",
                    "def floats: (F64, F64) -> F64 = (left, right) => left * right + left / right\n",
                    "def float_compare: (F32, F32) -> Bool = (left, right) => left >= right\n",
                    "def describe: I32 -> String = value => ToString.to_string value\n",
                    "def combine: (String, String) -> String = (left, right) => left + right\n",
                    "def bytes_length: String -> USize = text => List.length (String.to_bytes text)\n",
                    "let first = describe 41\n",
                    "let second = combine (\"staple\", \"!\")\n",
                    "let third = bytes_length second\n",
                ),
                "calls",
            ),
            &[
                "integers",
                "compare",
                "floats",
                "float_compare",
                "describe",
                "combine",
                "bytes_length",
            ],
        )),
        "",
    ),
    expect_stdout(
        must_run(emits(
            inline(
                "bitwise_intrinsics",
                concat!(
                    "use std.io.println\n",
                    "use std.ops.(BitAnd, BitNot, BitOr, BitXor, ShiftLeft, ShiftRight)\n",
                    "def combine: <T where Copy T, BitAnd T, BitOr T> (T, T) -> T = <T where Copy T, BitAnd T, BitOr T> (left, right) => BitOr.bit_or (BitAnd.bit_and (left; right); right)\n",
                    "def signed_right = (value: I8, count: I8) => ShiftRight.shift_right (value; count)\n",
                    "def unsigned_right = (value: U8, count: U8) => ShiftRight.shift_right (value; count)\n",
                    "let and_value = BitAnd.bit_and (6; 3)\n",
                    "let or_value = BitOr.bit_or (6; 3)\n",
                    "let xor_value = BitXor.bit_xor (6; 3)\n",
                    "let not_value = BitNot.bit_not (I8 :: 0)\n",
                    "let left = ShiftLeft.shift_left ((U8 :: 3); 2)\n",
                    "let shifted_signed = signed_right ((I8 :: 0) - (I8 :: 8), I8 :: 3)\n",
                    "let shifted_unsigned = unsigned_right (8, 3)\n",
                    "let generic = combine ((U64 :: 65280), (U64 :: 255))\n",
                    "println \"${and_value} ${or_value} ${xor_value} ${not_value} ${left} ${shifted_signed} ${shifted_unsigned} ${generic}\"\n",
                ),
                "calls",
            ),
            &["combine", "signed_right", "unsigned_right"],
        )),
        "2 7 5 -1 12 -1 1 255\n",
    ),
    expect_stdout(
        must_run(emits(
            inline(
                "thunk_arguments",
                concat!(
                    "use std.cinterop.(CString, c_string)\n",
                    "def evaluate: (() -> I32) -> I32 = callback => callback ()\n",
                    "def thunk_plain: I32 -> I32 = value => evaluate { value + 1 }\n",
                    "extern \"c\" { puts: CString -> I32 }\n",
                    // The thunk captures an owned `CString`, so lowering records a
                    // `ThunkArgumentEnvironment` finalizer use. `thunk_env` owns
                    // its moved parameter; emission emits its scope exit.
                    // emission fixed the extern adapter ABI, so the thunk
                    // can now call the `puts` extern value and print the text.
                    "def thunk_env: move CString -> I32 = move value => evaluate { puts value }\n",
                    "let first = thunk_plain 1\n",
                    "let second = thunk_env (c_string \"thunk\\n\")\n",
                ),
                "calls",
            ),
            &["evaluate", "thunk_plain", "thunk_env"],
        )),
        "thunk\n\n",
    ),
    expect_stdout(
        must_run(emits(
            inline(
                "match_sums_products",
                concat!(
                    "type Ok<T> wrap T\n",
                    "type IOError wrap String\n",
                    "type Inner wrap (I32, I32)\n",
                    "type Sign wrap I32\n",
                    "\n",
                    "def nested: Ok<Inner | IOError> | IOError -> I32 = result => match result {\n",
                    "    Ok inner => match inner {\n",
                    "        Inner pair@(left, right) => left + right,\n",
                    "        IOError _ => 0,\n",
                    "    },\n",
                    "    IOError _ => 0,\n",
                    "}\n",
                    "\n",
                    "def nominal: Sign | Bool -> I32 = value => match value {\n",
                    "    Sign inner => inner,\n",
                    "    True => 1,\n",
                    "    False => 0,\n",
                    "}\n",
                    "\n",
                    "def wildcard: Bool -> I32 = value => match value {\n",
                    "    True => 1,\n",
                    "    _ => 0,\n",
                    "}\n",
                    "\n",
                    "def flag: Bool -> I32 = value => match value {\n",
                    "    True => 1,\n",
                    "    False => 0,\n",
                    "}\n",
                    "\n",
                    "let inner: Inner | IOError = Inner (1, 2)\n",
                    "let result: Ok<Inner | IOError> | IOError = Ok inner\n",
                    "let first = nested result\n",
                    "let second = nominal (Sign 7)\n",
                    "let third = wildcard False\n",
                    "let fourth = flag True\n",
                ),
                "expressions",
            ),
            &["nested", "nominal", "wildcard", "flag"],
        )),
        "",
    ),
    expect_stdout(
        must_run(emits(
            inline(
                "match_strings_literals",
                concat!(
                    "def fallback: String -> I32 = value => match value {\n",
                    "    \"literal\" => 1,\n",
                    "    text => 2,\n",
                    "}\n",
                    "\n",
                    "def describe: \"literal\" -> I32 = value => match value {\n",
                    "    \"literal\" => 1,\n",
                    "}\n",
                    "\n",
                    "let first = fallback \"literal\"\n",
                    "let second = describe \"literal\"\n",
                ),
                "expressions",
            ),
            &["fallback", "describe"],
        )),
        "",
    ),
    expect_stdout(
        must_run(emits(
            inline(
                "destructuring",
                concat!(
                    "pub type Pair wrap pub (I32, I32)\n",
                    "type Outer wrap (Pair, String)\n",
                    "\n",
                    "def sum_pair: Pair -> I32 = Pair (left, right) => left + right\n",
                    "def destructure: (Pair, I32) -> I32 = (Pair (left, right), extra) => left + right + extra\n",
                    "def nested = value: Outer => {\n",
                    "    let Outer (Pair (left, right), text) = value\n",
                    "    left + right\n",
                    "}\n",
                    "\n",
                    "let pair = Pair (1, 2)\n",
                    "let first = sum_pair pair\n",
                    "let second = destructure (pair, 3)\n",
                    "let outer = Outer (pair, \"text\")\n",
                    "let third = nested outer\n",
                ),
                "expressions",
            ),
            &["sum_pair", "destructure", "nested"],
        )),
        "",
    ),
    expect_stdout(
        must_run(emits(
            inline(
                "places_assignment",
                concat!(
                    "use std.shared.(Shared)\n",
                    "type Counter wrap I32\n",
                    "type Wrapper wrap (value: I32)\n",
                    "impl Index Counter String { type Output = I32; index = (counter, key) => 0 }\n",
                    "impl MutateIndex Counter String { type Value = I32; mutate_index = (mut counter, key, move value) => () }\n",
                    "def make_counter = () => Counter 0\n",
                    "\n",
                    "def places = (mut direct: I32, mut pair: (I32, I32), mut wrapper: Wrapper, mut counter: Counter, mut values: (I32 ^ 2)) => {\n",
                    "    direct = 1\n",
                    "    pair.0 = 2\n",
                    "    wrapper.value = 3\n",
                    "    counter.* = 4\n",
                    "    values[0] = 5\n",
                    "    (make_counter())[\"key\"] = 6\n",
                    "}\n",
                    "\n",
                    "def shared_place: mut Shared<(I32, I32)> -> () = mut reference => {\n",
                    "    reference.0 = 1\n",
                    "}\n",
                    "\n",
                    "let mut direct: I32 = 0\n",
                    "let mut pair: (I32, I32) = (0, 0)\n",
                    "let mut wrapper: Wrapper = Wrapper (value: 0)\n",
                    "let mut counter: Counter = Counter 0\n",
                    "let mut values: (I32 ^ 2) = (0, 0)\n",
                    "places (direct, pair, wrapper, counter, values)\n",
                ),
                "expressions",
            ),
            &["places", "shared_place", "make_counter"],
        )),
        "",
    ),
    expect_stdout(
        must_run(emits(
            inline(
                "coercions",
                concat!(
                    "use std.shared_buffer.SharedBuffer\n",
                    "\n",
                    "type Ok<T> wrap T\n",
                    "type IOError wrap String\n",
                    "type Other wrap String\n",
                    "\n",
                    "def read: () -> Ok<I32> | IOError = () => Ok (42)\n",
                    "def widen: () -> Ok<I32> | IOError | Other = () => read ()\n",
                    "def inject: Ok<I32> -> Ok<I32> | IOError = value => value\n",
                    "def shared_from_array: (I32 ^ 2) -> SharedBuffer<I32> = value => SharedBuffer.from_array value\n",
                    "def take: Ok<I32> | IOError -> I32 = value => 1\n",
                    "\n",
                    "def consume: () -> I32 = () => {\n",
                    "    let injected = inject (Ok (1))\n",
                    "    let widened = widen ()\n",
                    "    take injected\n",
                    "}\n",
                    "\n",
                    "let source: (I32 ^ 2) = (1, 2)\n",
                    "let shared = shared_from_array source\n",
                    "let used = consume ()\n",
                ),
                "expressions",
            ),
            &[
                "read",
                "widen",
                "inject",
                "shared_from_array",
                "take",
                "consume",
            ],
        )),
        "",
    ),
    expect_stdout(
        must_run(emits(
            inline(
                "loops_values",
                concat!(
                    "def sum_to: I32 -> I32 = limit => {\n",
                    "    let mut total: I32 = 0\n",
                    "    let mut index: I32 = 0\n",
                    "    loop {\n",
                    "        if (index > limit) { break total }\n",
                    "        total = total + index\n",
                    "        index = index + 1\n",
                    "        continue\n",
                    "    }\n",
                    "}\n",
                    "\n",
                    "def nested: () -> I32 = () => {\n",
                    "    let mut outer: I32 = 0\n",
                    "    loop {\n",
                    "        let mut inner: I32 = 0\n",
                    "        loop {\n",
                    "            inner = inner + 1\n",
                    "            if (inner == 2) { break }\n",
                    "        }\n",
                    "        outer = outer + inner\n",
                    "        if (outer > 3) { break outer }\n",
                    "    }\n",
                    "}\n",
                    "\n",
                    "let first = sum_to 4\n",
                    "let second = nested ()\n",
                ),
                "expressions",
            ),
            &["sum_to", "nested"],
        )),
        "",
    ),
    expect_stdout(
        must_run(emits(
            inline(
                "propagation",
                concat!(
                    "type Found<T> wrap T\n",
                    "type Missing wrap String\n",
                    "\n",
                    "def lookup: Bool -> Found<I32> | Missing = available => if available { Found (42) } else { Missing \"absent\" }\n",
                    "\n",
                    "def doubled = available: Bool => {\n",
                    "    let ?Found(value) = lookup available\n",
                    "    Found (value + value)\n",
                    "}\n",
                    "\n",
                    "let first = doubled True\n",
                    "let second = doubled False\n",
                ),
                "expressions",
            ),
            &["lookup", "doubled"],
        )),
        "",
    ),
    expect_stdout(
        must_run(emits(
            inline(
                "templates",
                concat!(
                    "def show: I32 -> String = value => \"display ${value}\"\n",
                    "def debug: I32 -> String = value => \"debug ${value:?}\"\n",
                    "def both: I32 -> String = value => \"a=${value} b=${value:?}\"\n",
                    "\n",
                    "let first = show 1\n",
                    "let second = debug 2\n",
                    "let third = both 3\n",
                ),
                "expressions",
            ),
            &["show", "debug", "both"],
        )),
        "",
    ),
    // Ownership cleanup, finalizers, and buffers.
    must_run(expect_stdout(
        emits(
            inline(
                "drop_order",
                concat!(
                    "use std.cinterop.(CString, c_string)\n",
                    "extern \"c\" { puts: CString -> I32 }\n",
                    "type Tag wrap CString\n",
                    "impl Drop Tag { cleanup = Tag text => { puts text; () } }\n",
                    "\n",
                    "def scoped: () -> () = () => {\n",
                    "    let a = Tag (c_string \"scope\")\n",
                    "    ()\n",
                    "}\n",
                    "\n",
                    "def early: () -> I32 = () => {\n",
                    "    let b = Tag (c_string \"early\")\n",
                    "    return 1\n",
                    "}\n",
                    "\n",
                    "type Ok wrap I32\n",
                    "type Bad wrap CString\n",
                    "impl Drop Bad { cleanup = Bad text => { puts text; () } }\n",
                    "def fails: () -> Ok | Bad = () => Bad (c_string \"failure\")\n",
                    "def propagated: () -> Ok | Bad = () => {\n",
                    "    let c = Tag (c_string \"propagate\")\n",
                    "    let ?Ok(value) = fails ()\n",
                    "    Ok value\n",
                    "}\n",
                    "\n",
                    "def looped: () -> I32 = () => {\n",
                    "    let mut index = 0\n",
                    "    loop {\n",
                    "        let d = Tag (c_string \"loop\")\n",
                    "        if (index == 1) { break 0 }\n",
                    "        let e = Tag (c_string \"continue\")\n",
                    "        index = index + 1\n",
                    "        continue\n",
                    "    }\n",
                    "}\n",
                    "\n",
                    "def matched: Bool -> I32 = condition => {\n",
                    "    let f = Tag (c_string \"match\")\n",
                    "    match condition {\n",
                    "        True => { let arm = Tag (c_string \"match arm\"); 1 },\n",
                    "        False => 0,\n",
                    "    }\n",
                    "}\n",
                    "\n",
                    "def logical: Bool -> Bool = flag => flag && { let right = Tag (c_string \"logical\"); True }\n",
                    "\n",
                    "def moved: () -> () = () => {\n",
                    "    let g = Tag (c_string \"moved\")\n",
                    "    let h = g\n",
                    "    ()\n",
                    "}\n",
                    "\n",
                    "def replaced: () -> () = () => {\n",
                    "    let mut i = Tag (c_string \"replace old\")\n",
                    "    i = Tag (c_string \"replace new\")\n",
                    "    ()\n",
                    "}\n",
                    "\n",
                    "def discarded: () -> () = () => {\n",
                    "    Tag (c_string \"discard\")\n",
                    "    ()\n",
                    "}\n",
                    "\n",
                    "def bump: mut Tag -> () = mut target => ()\n",
                    "def called: () -> () = () => {\n",
                    "    bump (Tag (c_string \"temporary\"))\n",
                    "}\n",
                    "\n",
                    "scoped ()\n",
                    "early ()\n",
                    "propagated ()\n",
                    "looped ()\n",
                    "matched True\n",
                    "logical True\n",
                    "moved ()\n",
                    "replaced ()\n",
                    "discarded ()\n",
                    "called ()\n",
                ),
                "ownership",
            ),
            &[
                "scoped",
                "early",
                "propagated",
                "fails",
                "looped",
                "matched",
                "moved",
                "replaced",
                "discarded",
                "called",
                "bump",
                "logical",
            ],
        ),
        "scope\nearly\npropagate\nfailure\ncontinue\nloop\nloop\nmatch arm\nmatch\nlogical\nmoved\nreplace old\nreplace new\ndiscard\ntemporary\n",
    )),
    expect_stdout(
        must_run(emits(
            inline(
                "drop_glue_shapes",
                concat!(
                    "use std.shared.(Shared)\n",
                    "use std.cinterop.(CString, c_string)\n",
                    "extern \"c\" { puts: CString -> I32 }\n",
                    "type Handle wrap CString\n",
                    "impl Drop Handle { cleanup = Handle text => { puts text; () } }\n",
                    "type Wrapper wrap Handle\n",
                    "type Left wrap (CString, I32)\n",
                    "type Right wrap (I32, I32)\n",
                    "type Empty wrap ()\n",
                    "type Chain wrap (I32, Shared<Empty | Chain>)\n",
                    "\n",
                    "def nested_product: () -> () = () => {\n",
                    "    let value: ((CString, I32), (I32, CString)) = ((c_string \"nested left\\n\", 1), (2, c_string \"nested right\\n\"))\n",
                    "    ()\n",
                    "}\n",
                    "\n",
                    "def sum_choice: Bool -> (Left | Right) = condition => when {\n",
                    "    condition => Left (c_string \"sum left\\n\", 1),\n",
                    "    else => Right (1, 2),\n",
                    "}\n",
                    "\n",
                    "def wrapped: () -> () = () => {\n",
                    "    let value: Wrapper = Wrapper (Handle (c_string \"wrapped\\n\"))\n",
                    "    ()\n",
                    "}\n",
                    "\n",
                    "def recursive: () -> () = () => {\n",
                    "    let value: Chain = Chain (1, Shared ((Empty | Chain) :: (Empty ())))\n",
                    "    ()\n",
                    "}\n",
                    "\n",
                    "nested_product ()\n",
                    "sum_choice True\n",
                    "sum_choice False\n",
                    "wrapped ()\n",
                    "recursive ()\n",
                ),
                "ownership",
            ),
            &["nested_product", "sum_choice", "wrapped", "recursive"],
        )),
        "wrapped\n\n",
    ),
    expect_stdout(
        must_run(emits(
            inline(
                "finalizers",
                concat!(
                    "use std.shared.(Shared)\n",
                    "use std.cinterop.(CString, c_string)\n",
                    "extern \"c\" { puts: CString -> I32 }\n",
                    "type Payload wrap CString\n",
                    "impl Drop Payload { cleanup = Payload value => () }\n",
                    "\n",
                    "def make_shared: () -> Shared<Payload> = () => Shared (Payload (c_string \"shared\"))\n",
                    "\n",
                    "def cell_finalizer: () -> (() ->{state.read} I32) = () => {\n",
                    "    let mut cell = c_string \"cell\"\n",
                    "    cell = c_string \"cell again\"\n",
                    "    () => puts cell\n",
                    "}\n",
                    "\n",
                    "def closure_environment: move CString -> (() -> I32) = move value => () => puts value\n",
                    "\n",
                    "let reference = make_shared ()\n",
                    "let celled = cell_finalizer ()\n",
                    "let closure = closure_environment (c_string \"environment\")\n",
                ),
                "ownership",
            ),
            &["make_shared", "cell_finalizer", "closure_environment"],
        )),
        "",
    ),
    expect_stdout(
        expect_trap(must_run(emits(
            inline(
                "buffers",
                concat!(
                    "use std.buffer.Buffer\n",
                    "use std.shared_buffer.SharedBuffer\n",
                    "use std.cinterop.(CString, c_string)\n",
                    "type Tag wrap CString\n",
                    "impl Drop Tag { cleanup = Tag text => () }\n",
                    "impl Clone Tag { clone = Tag text => Tag (c_string \"clone\") }\n",
                    "\n",
                    "def basics: () -> USize = () => {\n",
                    "    let mut values: Buffer<I32> = Buffer.with_capacity (USize :: 2)\n",
                    "    Buffer.push values 1\n",
                    "    Buffer.push values 2\n",
                    "    let length: USize = Buffer.length values\n",
                    "    let capacity: USize = Buffer.capacity values\n",
                    "    let first: I32 = Buffer.get_unchecked values (USize :: 0)\n",
                    "    let popped: Option<I32> = Buffer.pop values\n",
                    "    length + capacity\n",
                    "}\n",
                    "\n",
                    "def transfer: () -> USize = () => {\n",
                    "    let mut source: Buffer<I32> = Buffer.with_capacity (USize :: 2)\n",
                    "    Buffer.push source 1\n",
                    "    Buffer.push source 2\n",
                    "    let mut destination: Buffer<I32> = Buffer.with_capacity (USize :: 4)\n",
                    "    Buffer.transfer source destination\n",
                    "    Buffer.length destination\n",
                    "}\n",
                    "\n",
                    "def clone_tags: () -> USize = () => {\n",
                    "    let mut tags: Buffer<Tag> = Buffer.with_capacity (USize :: 2)\n",
                    "    Buffer.push tags (Tag (c_string \"tag one\\n\"))\n",
                    "    let cloned: Buffer<Tag> = Clone.clone tags\n",
                    "    Buffer.length cloned\n",
                    "}\n",
                    "\n",
                    "def into_shared: () -> USize = () => {\n",
                    "    let mut values: Buffer<I32> = Buffer.with_capacity (USize :: 2)\n",
                    "    Buffer.push values 1\n",
                    "    let frozen: SharedBuffer<I32> = Buffer.into_shared_buffer values\n",
                    "    SharedBuffer.length frozen\n",
                    "}\n",
                    "\n",
                    "def trapped: () -> USize = () => {\n",
                    "    let values: Buffer<I32> = Buffer.with_capacity (USize :: 1)\n",
                    "    let out: I32 = Buffer.get_unchecked values (USize :: 4)\n",
                    "    0\n",
                    "}\n",
                    "\n",
                    "let first = basics ()\n",
                    "let second = transfer ()\n",
                    "let third = clone_tags ()\n",
                    "let frozen = into_shared ()\n",
                    "let trap = trapped ()\n",
                ),
                "ownership",
            ),
            &["basics", "transfer", "clone_tags", "into_shared", "trapped"],
        ))),
        "",
    ),
    expect_stdout(
        must_run(emits(
            inline(
                "reactive_exits",
                concat!(
                    // `return`, `break`, and `continue` dispose the reactive
                    // scopes opened since their target, before the owned drops.
                    "def early: Bool -> I32 = flag => with Reactive = reactive_scope () {\n",
                    "    if (flag) { return 1 }\n",
                    "    0\n",
                    "}\n",
                    "\n",
                    "def broken: () -> I32 = () => loop {\n",
                    "    with Reactive = reactive_scope () { break 2 }\n",
                    "}\n",
                    "\n",
                    "def continued: () -> I32 = () => {\n",
                    "    let mut index = 0\n",
                    "    loop {\n",
                    "        index = index + 1\n",
                    "        if (index == 3) { break index }\n",
                    "        with Reactive = reactive_scope () { continue }\n",
                    "    }\n",
                    "}\n",
                    "\n",
                    "let first = early True\n",
                    "let second = early False\n",
                    "let third = broken ()\n",
                    "let fourth = continued ()\n",
                ),
                "ownership",
            ),
            &["early", "broken", "continued"],
        )),
        "",
    ),
    expect_stdout(
        must_run(emits(
            inline(
                "shared_replace",
                concat!(
                    "use std.shared.(Shared)\n",
                    "use std.cinterop.(CString, c_string)\n",
                    "type Payload wrap CString\n",
                    "\n",
                    "def replace: () -> () = () => {\n",
                    "    let mut reference: Shared<Payload> = Shared (Payload (c_string \"original\"))\n",
                    "    let replaced: Payload = Shared.replace (reference, Payload (c_string \"replacement\"))\n",
                    "    ()\n",
                    "}\n",
                    "\n",
                    "replace ()\n",
                ),
                "ownership",
            ),
            &["replace"],
        )),
        "",
    ),
    // Postfix `?` returns the residual of a `Try` value, in pipe chains, lambdas,
    // and mixed Option/Result functions.
    expect_stdout(
        must_run(inline(
            "postfix_try_propagation",
            concat!(
                "use std.io.println\n",
                "\n",
                "trait Step T {step: T -> Ok<I32> | String}\n",
                "\n",
                "impl Step I32 {step = n => if (n > 0) { Ok (n - 1) } else { \"bad input\" }}\n",
                "\n",
                "def parse: I32 -> Ok<I32> | String = n => n |> step\n",
                "def first_positive: I32 -> Option<I32> = n => if (n > 0) { Some n } else { None }\n",
                "\n",
                "def chain = n: I32 => {\n",
                "    let a = n |> step ? |> step ?\n",
                "    Ok (a + 100)\n",
                "}\n",
                "\n",
                "def mixed = n: I32 => {\n",
                "    let a = first_positive n ?\n",
                "    let b = parse a ?\n",
                "    Ok (a + b)\n",
                "}\n",
                "\n",
                "def in_lambda = n: I32 => {\n",
                "    let f = m: I32 => {\n",
                "        let v = parse m ?\n",
                "        Ok (v * 2)\n",
                "    }\n",
                "    f n\n",
                "}\n",
                "\n",
                "def arithmetic = n: I32 => Ok (1 + parse n ? * 2)\n",
                "\n",
                "def show = result: Ok<I32> | String | None => match result {\n",
                "    Ok value => println \"ok ${value}\",\n",
                "    None => println \"none\",\n",
                "    _ => println \"err\",\n",
                "}\n",
                "\n",
                "show (chain 5)\n",
                "show (chain 1)\n",
                "show (chain 0)\n",
                "show (mixed 3)\n",
                "show (mixed 0)\n",
                "show (in_lambda 4)\n",
                "show (arithmetic 4)\n",
                "show (arithmetic 0)\n",
            ),
            "expressions",
        )),
        "ok 103\nerr\nerr\nok 5\nnone\nok 6\nok 7\nerr\n",
    ),
    expect_stdout(
        must_run(inline(
            "dynamic_audit_forms",
            concat!(
                "use std.io.println\n",
                "def nested_generic: <T where Copy T> T -> (T, I32) = <T where Copy T> value => { def identity: <U where Copy U> U -> U = <U where Copy U> item => item; (value, identity 17) }\n",
                "let (nested_value, nested_result) = nested_generic 6; println \"${nested_value} ${nested_result}\"\n",
                "def concrete_capture: <T where Copy T> T -> I32 = <T where Copy T> value => { let callable = () => { let ignored = value; 3 }; callable () }\n",
                "def compound_capture: <T where Copy T> T -> T = <T where Copy T> value => { let pair = (value, value); let callable: T -> T = item => { let (first, second) = pair; first }; callable value }\n",
                "def function_capture: <T where Copy T> (T, T -> T) -> T = <T where Copy T> (value, callback) => { let callable: T -> T = item => callback item; callable value }\n",
                "let concrete_captured = concrete_capture 6; let compound_captured = compound_capture 7; let function_captured = function_capture.<I32> (8, item => item); println \"${concrete_captured} ${compound_captured} ${function_captured}\"\n",
                "def native_capture: <T where Copy T> T -> I32 = <T where Copy T> value => { let seed = 8; let callable = () => seed; callable () }\n",
                "def native_cell: <T where Copy T> T ->{state} I32 = <T where Copy T> value => { let mut count = 0; let increment = () => { count = count + 1; count }; let first = increment (); let second = increment (); first + second }\n",
                "let native_captured = native_capture 0; let native_mutated = native_cell 0; println \"${native_captured} ${native_mutated}\"\n",
                "use std.buffer.Buffer\n",
                "def packed_buffer: <T where Copy T> T -> USize = <T where Copy T> value => { let fields: (tag: I8, values: Buffer<T>) = (tag: I8 :: 1, values: Buffer.with_capacity.<T> 1); Buffer.capacity fields.values }\n",
                "let packed_length = packed_buffer 7; println \"${packed_length}\"\n",
                "def indexed: <T where Copy T> T -> I32 = <T where Copy T> value => { let values = (8, 9); values[1] }\n",
                "def named: <T where Copy T> T ->{state} (T, I32, I32) = <T where Copy T> value => { let mut count = 0; let make = () => { count = count + 1; (a: value, b: count) }; let expanded: (a: T, b: I32) = (...=make (), b: 7); (expanded.a, expanded.b, count) }\n",
                "type Defaulted from (a: I32, b: I32 = 5)\n",
                "def defaults: <T where Copy T> T -> I32 = <T where Copy T> value => { let inputs: Defaulted = (a: 3); let (a, b) = inputs; a + b }\n",
                "def spreads: <T where Copy T> T -> (T, T, I32) = <T where Copy T> value => { let pair = (value, value); (...pair, 9) }\n",
                "def literals: <T where Copy T> (T, String) -> I32 = <T where Copy T> (value, text) => match text { \"yes\" => 1, _ => 2 }\n",
                "type Held<T> wrap T\n",
                "type TextOrHeld<T> = String | Held<T>\n",
                "def summed_literal: <T where Copy T> (T, TextOrHeld<T>) -> I32 = <T where Copy T> (value, text) => match text { \"yes\" => 3, Held item => 4, _ => 5 }\n",
                "type Found<T> wrap T\n",
                "type Absent wrap String\n",
                "def propagate: <T where Copy T> (T, Bool) -> Found<T> | Absent = <T where Copy T> (value, flag) => { let maybe: Found<T> | Absent = if flag { Found value } else { Absent \"missing\" }; let ?Found(next) = maybe; Found next }\n",
                "let (named_value, named_tag, evaluations) = named 6\n",
                "let default_value = defaults 0\n",
                "println \"${named_value} ${named_tag} ${evaluations} ${default_value}\"\n",
                "let indexed_result = indexed 0\n",
                "println \"${indexed_result}\"\n",
                "let (first, second, tag) = spreads 6\n",
                "println \"${first} ${second} ${tag}\"\n",
                "let yes = literals (0, \"yes\")\n",
                "let no = literals (0, \"no\")\n",
                "println \"${yes} ${no}\"\n",
                "let sum_yes = summed_literal.<I32> (0, \"yes\")\n",
                "let sum_no = summed_literal.<I32> (0, \"no\")\n",
                "let sum_held = summed_literal.<I32> (0, Held 7)\n",
                "println \"${sum_yes} ${sum_no} ${sum_held}\"\n",
                "let found = propagate (11, True)\n",
                "let missing = propagate (11, False)\n",
                "let found_value = match found { Found value => value, Absent text => 0 }\n",
                "let missing_value = match missing { Found value => value, Absent text => 12 }\n",
                "println \"${found_value} ${missing_value}\"\n",
                "def phantom_argument: <T where Copy T> T -> I32 = <T where Copy T> value => { def phantom: <U where Copy U> () -> I32 = <U where Copy U> () => 4; phantom.<T> () }\n",
                "let phantom_result = phantom_argument 0\n",
                "println \"${phantom_result}\"\n",
            ),
            "expressions",
        )),
        "6 17\n3 7 8\n8 3\n1\n6 7 1 8\n9\n6 6 9\n1 2\n3 5 4\n11 12\n4\n",
    ),
    // A local generic `def` that calls itself captures its own binding's
    // initialization-state cell, which holds no function value, so its
    // dynamic implementation needs no reabstraction.
    expect_stdout(
        must_run(inline(
            "local_recursive_generic",
            concat!(
                "use std.io.println\n",
                "def outer: () -> (I32, I32, I32) = () => {\n",
                "    def recur: <T where Copy T> (T, I32) -> T = <T where Copy T> (value, count) => if (count == 0) { value } else { recur (value, count - 1) }\n",
                "    let single = recur (42, 3)\n",
                "    let (left, right) = recur ((5, 6), 2)\n",
                "    (single, left, right)\n",
                "}\n",
                "let (single, left, right) = outer ()\n",
                "println \"${single} ${left} ${right}\"\n",
            ),
            "expressions",
        )),
        "42 5 6\n",
    ),
    expect_stdout(
        must_run(inline(
            "dynamic_reabstraction_shapes",
            concat!(
                "use std.io.println\n",
                "def increment: I32 -> I32 = value => value + 1\n",
                "def transform: (I32 -> I32) -> (I32 -> I32) = callback => callback\n",
                "def nested: <T where Copy T> (((T -> T) -> (T -> T)), (T -> T), T) -> T = <T where Copy T> (transform, callback, value) => { let next = transform callback; next value }\n",
                "def product: <T where Copy T> (((T -> T), I32), T) -> ((T -> T), I32) = <T where Copy T> (pair, value) => { let (callback, tag) = pair; let checked = callback value; pair }\n",
                "pub type Box<T> wrap pub (callback: T -> T, tag: I32)\n",
                "def wrapper: <T where Copy T> Box<T> -> Box<T> = <T where Copy T> value => value\n",
                "type Missing wrap ()\n",
                "type Chosen<T> wrap ((T -> T), I32)\n",
                "type Choice<T> = Missing | Chosen<T>\n",
                "def summed: <T where Copy T> Choice<T> -> Choice<T> = <T where Copy T> value => value\n",
                "def array: <T where Copy T> ((T -> T) ^ 2) -> ((T -> T) ^ 2) = <T where Copy T> value => value\n",
                "let first: I32 = nested.<I32> (transform, increment, 41)\n",
                "println \"${first}\"\n",
                "let returned_pair: ((I32 -> I32), I32) = product.<I32> ((increment, 5), 50)\nlet (pair_callback, pair_tag) = returned_pair\n",
                "let second = pair_callback 50\n",
                "println \"${second} ${pair_tag}\"\n",
                "let mut boxed = wrapper.<I32> (Box.<I32> (callback: increment, tag: 6))\n",
                "let third = boxed.callback 60\n",
                "println \"${third} ${boxed.tag}\"\n",
                "let chosen: Choice<I32> = summed.<I32> (Chosen.<I32> (increment, 9))\n",
                "let fourth = match chosen { Chosen (callback, tag) => callback 70, Missing () => 0 }\n",
                "println \"${fourth}\"\n",
                "let empty: Choice<I32> = summed.<I32> (Missing ())\n",
                "let empty_result = match empty { Chosen (callback, tag) => callback 70, Missing () => 7 }\n",
                "println \"${empty_result}\"\n",
                "let callbacks: ((I32 -> I32) ^ 2) = array.<I32> (increment, increment)\n",
                "let fifth = callbacks.0 80\n",
                "let sixth = callbacks.1 90\n",
                "println \"${fifth} ${sixth}\"\n",
                "def pair_identity: (I32, I32) -> (I32, I32) = pair => pair\n",
                "def opaque: <T where Copy T> (T -> T) -> (T -> T) = <T where Copy T> callback => callback\n",
                "let pair_callback = opaque.<(I32, I32)> pair_identity\n",
                "let (seventh, eighth) = pair_callback (101, 102)\n",
                "println \"${seventh} ${eighth}\"\n",
                "def bump: mut I32 -> () = mut value => { value = value + 1 }\n",
                "let mut ninth = 102\n",
                "type Mutator<T> = mut T -> ()\n",
                "def mutator: <T where Copy T> Mutator<T> -> Mutator<T> = <T where Copy T> callback => callback\n",
                "let mutate_again = mutator.<I32> bump\n",
                "mutate_again ninth\n",
                "mutate_again ninth\n",
                "println \"${ninth}\"\n",
                "def reset: <T where Copy T> (mut Mutator<T>, Mutator<T>) -> () = <T where Copy T> (mut target, replacement) => { target = replacement }\n",
                "let mut callback: Mutator<I32> = bump\n",
                "let no_change: Mutator<I32> = mut value => ()\n",
                "reset.<I32> (callback, no_change)\n",
                "callback ninth\n",
                "println \"${ninth}\"\n",
                "def reset_box: <T where Copy T> mut Box<T> -> () = <T where Copy T> mut target => { target.tag = 7 }\n",
                "reset_box.<I32> boxed\n",
                "let tenth = boxed.callback 100\n",
                "println \"${tenth} ${boxed.tag}\"\n",
            ),
            "calls",
        )),
        "42\n51 5\n61 6\n71\n7\n81 91\n101 102\n104\n104\n101 7\n",
    ),
    expect_stdout(
        must_run(inline(
            "dynamic_constructor_values",
            concat!(
                "use std.shared.(Shared)\n",
                "use std.io.println\n",
                "type Pair<T> wrap (T, I32)\n",
                "def wrapped: <T where Copy T> T -> T = <T where Copy T> value => {\n",
                "    let make: (T, I32) -> Pair<T> = Pair\n",
                "    let Pair (first, second) = make (value, 5)\n",
                "    first\n",
                "}\n",
                "def maker: <T where Copy T> () -> (T -> Shared<T>) = <T where Copy T> () => Shared\n",
                "def pair_maker: <T where Copy T> () -> ((T, I32) -> Pair<T>) = <T where Copy T> () => Pair\n",
                "let make_pair: (I32, I32) -> Pair<I32> = pair_maker ()\n",
                "let Pair (pair_first, pair_second) = make_pair (11, 12)\n",
                "println \"${pair_first} ${pair_second}\"\n",
                "let first = wrapped 42\n",
                "println \"${first}\"\n",
                "let make_i32: I32 -> Shared<I32> = maker ()\n",
                "let second = Shared.get (make_i32 17)\n",
                "println \"${second}\"\n",
                "let make_u8: U8 -> Shared<U8> = maker ()\n",
                "let third = Shared.get (make_u8 (U8 :: 9))\n",
                "println \"${third}\"\n",
            ),
            "calls",
        )),
        "11 12\n42\n17\n9\n",
    ),
    expect_stdout(
        must_run(inline(
            "dynamic_shared_construction",
            concat!(
                "use std.shared.(Shared)\n",
                "use std.io.println\n",
                "def make: <T where Sized T> move T -> Shared<T> = <T where Sized T> move value => Shared value\n",
                "def replace: <T where Sized T> (mut Shared<T>; move T) -> T = <T where Sized T> (mut reference; move value) => Shared.replace (reference, value)\n",
                "let mut reference = make 21\n",
                "let first = Shared.get (reference)\n",
                "println \"${first}\"\n",
                "let previous = replace reference 42\n",
                "println \"${previous}\"\n",
                "let last = Shared.get (reference)\n",
                "println \"${last}\"\n",
            ),
            "ownership",
        )),
        "21\n21\n42\n",
    ),
    expect_stdout(
        must_run(inline(
            "dynamic_synthesized_thunks",
            concat!(
                "use std.io.println\n",
                "def evaluate: <T where Copy T> (() -> T) -> T = <T where Copy T> callback => callback ()\n",
                "def captured: <T where Copy T> T -> T = <T where Copy T> value => evaluate { value }\n",
                "def concrete: <T where Copy T> T -> I32 = <T where Copy T> value => evaluate { 17 }\n",
                "def indirect: <T where Copy T> T -> T = <T where Copy T> value => { let callback: (() -> T) -> T = evaluate; callback { value } }\n",
                "let first = captured 42\n",
                "println \"${first}\"\n",
                "let second = concrete (U8 :: 1)\n",
                "println \"${second}\"\n",
                "let third = indirect 43\n",
                "println \"${third}\"\n",
            ),
            "core",
        )),
        "42\n17\n43\n",
    ),
    expect_stdout(
        must_run(inline(
            "dynamic_concrete_dispatch",
            concat!(
                "use std.io.println\n",
                "use std.shared_buffer.SharedBuffer\n",
                "def indexed: <T where Copy T> T -> I32 = <T where Copy T> value => { let mut values = (1, 2); values[0] = 7; values.0 }\n",
                "def make_slice: () -> SharedBuffer<I32> = () => SharedBuffer.from_array (1, 2)\n",
                "def sliced: <T where Copy T> T -> I32 = <T where Copy T> value => { let mut values = make_slice (); values.0 = 8; values.0 }\n",
                "def structural: <T where Copy T> T -> I32 = <T where Copy T> value => { let mut total = 0; for element in (4, 5) { total = total + element }; total }\n",
                "let first = indexed 1\n",
                "println \"${first}\"\n",
                "let second = sliced 1\n",
                "println \"${second}\"\n",
                "let third = structural 1\n",
                "println \"${third}\"\n",
            ),
            "expressions",
        )),
        "7\n8\n9\n",
    ),
    // Every structural body, formatting delegates, and cleanup.
    must_run(expect_stdout(
        emits(
            inline(
                "structural_debug",
                r#"use std.cinterop.(CString, c_string)
extern "c" { puts: CString -> I32 }
type Held<T> wrap (T)
impl<T where Debug T> Debug Held<T> { fmt = (Held value, mut formatter) => Debug.fmt (value, formatter) }
def nested: ((I32, I32), (I32, I32)) -> String = pair => "${pair:?}"
def named: (left: I32, right: I32) -> String = pair => "${pair:?}"
def sum: (I32 | U8) -> String = value => "${value:?}"
def generic: (Held<I32>, I32) -> String = pair => "${pair:?}"
def template: I32 -> String = value => "display=${value} debug=${value:?}"
puts (CString.from_string_unchecked (nested ((1, 2), (3, 4))))
puts (CString.from_string_unchecked (named (5, 6)))
puts (CString.from_string_unchecked (sum ((I32 | U8) :: 7)))
puts (CString.from_string_unchecked (sum ((I32 | U8) :: (U8 :: 8))))
puts (CString.from_string_unchecked (generic (Held 9, 10)))
puts (CString.from_string_unchecked (template 11))
def nested_sum: ((I32, I32) | U8) -> String = value => "${value:?}"
puts (CString.from_string_unchecked (nested_sum (((I32, I32) | U8) :: (12, 13))))
puts (CString.from_string_unchecked (nested_sum (((I32, I32) | U8) :: (U8 :: 14))))
"#,
                "structural",
            ),
            &[
                "nested",
                "named",
                "sum",
                "generic",
                "template",
                "nested_sum",
            ],
        ),
        "((1, 2), (3, 4))\n(left: 5, right: 6)\n7\n8\n(9, 10)\ndisplay=11 debug=11\n(12, 13)\n14\n",
    )),
    must_run(expect_stdout(
        emits(
            inline(
                "structural_index_references",
                r#"use std.shared.(Shared)
use std.cinterop.CString
extern "c" { puts: CString -> I32 }
type Row wrap (I32, I32)
impl Index Row USize { type Output = I32; index = (row, position) => 7 }
def mixed: (U8, I32) -> (I32 | U8) = pair => pair[1]
def uniform: (I32, I32) -> I32 = pair => pair[0]
def replace: (I32, I32) -> (I32, I32) = pair => { let mut own = pair; own[0] = 3; own }
def shared_uniform: Shared<(I32, I32)> -> I32 = reference => reference[1]
def shared_mixed: Shared<(U8, I32)> -> (I32 | U8) = reference => reference[0]
def shared_row: Shared<Row> -> I32 = reference => reference[0]
def shared_replace: move (Shared<(I32, I32)>) -> Shared<(I32, I32)> = move reference => { let mut own = reference; own[0] = 8; own }
puts (CString.from_string_unchecked "mixed=${mixed ((U8 :: 1), 2):?} uniform=${uniform (4, 5)}")
puts (CString.from_string_unchecked "replace=${replace (1, 2):?}")
puts (CString.from_string_unchecked "shared=${shared_uniform (Shared (5, 6))} ${shared_mixed (Shared ((U8 :: 9), 10)):?} ${shared_row (Shared (Row (1, 2)))}")
let replaced = shared_replace (Shared (1, 2))
puts (CString.from_string_unchecked "shared_replace=${replaced[0]} ${replaced[1]}")
"#,
                "structural",
            ),
            &[
                "mixed",
                "uniform",
                "replace",
                "shared_uniform",
                "shared_mixed",
                "shared_row",
                "shared_replace",
            ],
        ),
        "mixed=2 uniform=4\nreplace=(3, 2)\nshared=6 9 7\nshared_replace=8 2\n",
    )),
    must_run(expect_stdout(
        emits(
            inline(
                "structural_iterators",
                r#"use std.cinterop.CString
extern "c" { puts: CString -> I32 }
def walk_mixed: (U8, I32) -> () = pair => { for item in pair { puts (CString.from_string_unchecked "${item:?}") }; () }
def walk_uniform: (I32, I32) -> () = pair => { for item in pair { puts (CString.from_string_unchecked "${item}") }; () }
walk_mixed ((U8 :: 1), 2)
walk_uniform (3, 4)
"#,
                "structural",
            ),
            &["walk_mixed", "walk_uniform"],
        ),
        "1\n2\n3\n4\n",
    )),
    must_run(expect_stdout(
        emits(
            inline(
                "structural_mutation_drop",
                r#"use std.cinterop.(CString, c_string)
extern "c" { puts: CString -> I32 }
type Tag wrap CString
impl Drop Tag { cleanup = Tag text => { puts text; () } }
def replace_owned: move (Tag, Tag) -> () = move pair => {
    let mut own = pair
    own[0] = Tag (c_string "replacement")
    ()
}
replace_owned (Tag (c_string "old"), Tag (c_string "second"))
"#,
                "structural",
            ),
            &["replace_owned"],
        ),
        "old\nsecond\nreplacement\n",
    )),
    // Runtime coverage for a droppable element replaced through a reference and
    // for the structural bounds traps.
    must_run(expect_stdout(
        emits(
            inline(
                "structural_shared_mutation_drop",
                r#"use std.shared.(Shared)
use std.cinterop.(CString, c_string)
extern "c" { puts: CString -> I32 }
type Tag wrap CString
impl Drop Tag { cleanup = Tag text => { puts text; () } }
def shared_mutate: move (Shared<(Tag, Tag)>) -> () = move reference => {
    let mut own = reference
    own[0] = Tag (c_string "shared replacement")
    ()
}
shared_mutate (Shared (Tag (c_string "shared old"), Tag (c_string "shared second")))
"#,
                "structural",
            ),
            &["shared_mutate"],
        ),
        "shared old\n",
    )),
    expect_stdout(
        must_run(expect_trap(emits(
            inline(
                "structural_switch_trap",
                r#"def at: ((U8, I32), USize) -> (I32 | U8) = (pair, position) => pair[position]
let value = at (((U8 :: 1), 2), (USize :: 5))
"#,
                "structural",
            ),
            &["at"],
        ))),
        "",
    ),
    expect_stdout(
        must_run(expect_trap(emits(
            inline(
                "structural_deref_trap",
                r#"use std.shared.(Shared)
def at: (Shared<(I32, I32)>, USize) -> I32 = (reference, position) => reference[position]
let value = at (Shared (1, 2), (USize :: 5))
"#,
                "structural",
            ),
            &["at"],
        ))),
        "",
    ),
    // Generic fixtures instantiate each artifact twice and print proof that
    // the second instantiation uses its own coroutine pair or runner.
    generic_artifact_fixture(
        expect_stdout(
            inline(
                "generic_coro_pair",
                concat!(
                    "use std.coroutine.*\n",
                    "use std.io.(IO, println)\n",
                    "def generic: <T where Copy T> T -> Coroutine{}<T> = <T where Copy T> value => coro { value }\n",
                    "let a: Coroutine{}<I32> = generic 7\n",
                    "let b: Coroutine{}<U8> = generic (U8 :: 1)\n",
                    "let x = block_on a\n",
                    "let y = block_on b\n",
                    "println \"a=${x:?} b=${y:?}\"\n",
                ),
                "coroutines",
            ),
            "a=7 b=1\n",
        ),
        CorpusGenericArtifacts::CoroutinePairs,
    ),
    // A concrete result type does not make generic capture layouts identical.
    // I32 and (U8, U8) captures need distinct coroutine pairs; otherwise the
    // second frame can be read through the first frame's incompatible layout.
    generic_artifact_fixture(
        expect_stdout(
            inline(
                "generic_coro_alias",
                concat!(
                    "use std.coroutine.*\n",
                    "use std.io.(IO, println)\n",
                    "def generic: <T where Copy T, Debug T> T -> Coroutine{IO}<I32> = <T where Copy T, Debug T> value => coro {\n",
                    "    println \"${value:?}\"\n",
                    "    0\n",
                    "}\n",
                    "let a = generic (I32 :: 7)\n",
                    "let b = generic ((U8 :: 1), (U8 :: 2))\n",
                    "let x = block_on a\n",
                    "let y = block_on b\n",
                ),
                "coroutines",
            ),
            "7\n(1, 2)\n",
        ),
        CorpusGenericArtifacts::CoroutinePairs,
    ),
    generic_artifact_fixture(
        expect_stdout(
            inline(
                "generic_reaction_runner",
                concat!(
                    "use std.coroutine.*\n",
                    "use std.io.(IO, println)\n",
                    "def generic_reaction: <T where Copy T, Debug T> T ->{Reactive, IO} () =\n",
                    "  <T where Copy T, Debug T> value => reaction { println \"reaction ${value:?}\"; () }\n",
                    "with Reactive = reactive_scope () {\n",
                    "  generic_reaction 7\n",
                    "  generic_reaction (U8 :: 1)\n",
                    "}\n",
                ),
                "coroutines",
            ),
            "reaction 7\nreaction 1\n",
        ),
        CorpusGenericArtifacts::ReactionRunners,
    ),
    generic_artifact_fixture(
        expect_stdout(
            inline(
                "generic_until_runner",
                concat!(
                    "use std.coroutine.*\n",
                    "use std.io.(IO, println)\n",
                    "let signal count = 0\n",
                    "def peek: <T> T -> I32 = <T> _ => 0\n",
                    "def generic_until: <T where Copy T, Debug T> T -> Coroutine{Reactive, IO}<()> =\n",
                    "  <T where Copy T, Debug T> value => coro {\n",
                    "    let _ = await (until { count + peek value > 0 })\n",
                    "    println \"until ${value:?}\"\n",
                    "  }\n",
                    "count = 1\n",
                    "with Reactive = reactive_scope () {\n",
                    "  let a: Coroutine{Reactive, IO}<()> = generic_until 7\n",
                    "  let b: Coroutine{Reactive, IO}<()> = generic_until (U8 :: 1)\n",
                    "  let _ = block_on a\n",
                    "  let _ = block_on b\n",
                    "}\n",
                ),
                "coroutines",
            ),
            "until 7\nuntil 1\n",
        ),
        CorpusGenericArtifacts::UntilRunners,
    ),
    generic_artifact_fixture(
        expect_stdout(
            inline(
                "generic_derived_runner",
                concat!(
                    "use std.coroutine.*\n",
                    "use std.io.(IO, println)\n",
                    "let signal count = 0\n",
                    "def peek: <T> T -> I32 = <T> _ => 0\n",
                    "def generic_derived: <T where Copy T, Debug T> T ->{state.read, IO} I32 =\n",
                    "  <T where Copy T, Debug T> value => {\n",
                    "    let local = count + peek value\n",
                    "    println \"derived ${value:?} ${local:?}\"\n",
                    "    local\n",
                    "  }\n",
                    "let a = generic_derived 7\n",
                    "let b = generic_derived (U8 :: 1)\n",
                    "println \"results ${a:?} ${b:?}\"\n",
                ),
                "coroutines",
            ),
            "derived 7 0\nderived 1 0\nresults 0 0\n",
        ),
        CorpusGenericArtifacts::DerivedRunners,
    ),
    // Coroutine and reactive fixtures as runnable programs, plus the
    // cancellation drop-order fixture.
    must_run(expect_stdout(
        emits(
            inline(
                "coroutine_nested_child_awaits",
                concat!(
                    "use std.coroutine.*\n",
                    "use std.io.(IO, println)\n",
                    "def leaf: () -> Coroutine{IO}<I32> = () => coro { println \"leaf\"; 1 }\n",
                    "def middle: () -> Coroutine{IO}<I32> = () => coro {\n",
                    "  let a = await (leaf ())\n",
                    "  let b = await (coro { println \"inner\"; 2 })\n",
                    "  a + b\n",
                    "}\n",
                    "let value = block_on (middle ())\n",
                    "println \"value ${value:?}\"\n",
                ),
                "coroutines",
            ),
            &["leaf", "middle"],
        ),
        "leaf\ninner\nvalue 3\n",
    )),
    must_run(expect_stdout(
        emits(
            inline(
                "coroutine_cancellation",
                concat!(
                    "use std.coroutine.*\n",
                    "use std.io.(IO, println)\n",
                    "def worker: () -> Coroutine{Tasks, IO}<()> = () => coro {\n",
                    "  println \"worker start\"\n",
                    "  let _ = await (yield_now ())\n",
                    "  println \"worker end\"\n",
                    "}\n",
                    "let sched = scheduler ()\n",
                    "with Tasks = task_scope (sched) {\n",
                    "  let doomed = spawn (worker ())\n",
                    "  let _ = pump (sched, 4)\n",
                    "  Task.cancel doomed\n",
                    "  let _ = pump (sched, 4)\n",
                    "  println \"finished ${Task.is_finished doomed:?}\"\n",
                    "}\n",
                ),
                "coroutines",
            ),
            &["worker"],
        ),
        "worker start\nfinished True\n",
    )),
    must_run(expect_stdout(
        emits(
            inline(
                "coroutine_parked_cancellation",
                concat!(
                    // Cancel coroutines parked on an unresolved `Wait` (the
                    // unwind abandons the record) and on an `until` child (the
                    // unwind runs the child's cleanup); neither body resumes.
                    "use std.coroutine.*\n",
                    "use std.io.(IO, println)\n",
                    "let signal flag = 0\n",
                    "def waiter: move Wait<I32> ->{IO} Coroutine{IO}<()> = move pending => coro {\n",
                    "  let outcome = await pending\n",
                    "  match outcome {\n",
                    "    Completed value => println \"wait ${value:?}\",\n",
                    "    Cancelled() => println \"wait cancelled\",\n",
                    "  }\n",
                    "}\n",
                    "def waiting: () -> Coroutine{Reactive, IO}<()> = () => coro {\n",
                    "  let _ = await (until { flag >= 1 })\n",
                    "  println \"until done\"\n",
                    "}\n",
                    "def make_completion: Scheduler -> (wait: Wait<I32>, resolver: Resolver<I32>) = s => completion s\n",
                    "let sched = scheduler ()\n",
                    "with Reactive = reactive_scope () {\n",
                    "  with Tasks = task_scope (sched) {\n",
                    "    let (wait, resolver) = make_completion sched\n",
                    "    let parked_wait = spawn (waiter wait)\n",
                    "    let parked_until = spawn (waiting ())\n",
                    "    let _ = pump (sched, 8)\n",
                    "    Task.cancel parked_wait\n",
                    "    Task.cancel parked_until\n",
                    "    let _ = pump (sched, 8)\n",
                    "    flag = 1\n",
                    "    let _ = pump (sched, 8)\n",
                    "    println \"wait finished ${Task.is_finished parked_wait:?}\"\n",
                    "    println \"until finished ${Task.is_finished parked_until:?}\"\n",
                    "  }\n",
                    "}\n",
                ),
                "coroutines",
            ),
            &["waiter", "waiting", "make_completion"],
        ),
        "wait finished True\nuntil finished True\n",
    )),
    must_run(expect_stdout(
        emits(
            inline(
                "coroutine_wait_and_until_states",
                concat!(
                    "use std.coroutine.*\n",
                    "use std.io.(IO, println)\n",
                    "let signal flag = 0\n",
                    "def waiter: move Wait<I32> ->{IO} Coroutine{IO}<()> = move pending => coro {\n",
                    "  let outcome = await pending\n",
                    "  match outcome {\n",
                    "    Completed value => println \"wait ${value:?}\",\n",
                    "    Cancelled() => println \"wait cancelled\",\n",
                    "  }\n",
                    "}\n",
                    "def waiting: () -> Coroutine{Reactive, IO}<()> = () => coro {\n",
                    "  let _ = await (until { flag >= 1 })\n",
                    "  println \"until done\"\n",
                    "}\n",
                    "def make_completion: Scheduler -> (wait: Wait<I32>, resolver: Resolver<I32>) = s => completion s\n",
                    "let sched = scheduler ()\n",
                    "with Reactive = reactive_scope () {\n",
                    "  with Tasks = task_scope (sched) {\n",
                    "    let (wait, resolver) = make_completion sched\n",
                    "    let _ = spawn (waiter wait)\n",
                    "    let _ = spawn (waiting ())\n",
                    "    let _ = pump (sched, 8)\n",
                    "    Resolver.complete resolver 9\n",
                    "    flag = 1\n",
                    "    let _ = pump (sched, 8)\n",
                    "    let _ = pump (sched, 8)\n",
                    "  }\n",
                    "}\n",
                ),
                "coroutines",
            ),
            &["waiter", "waiting", "make_completion"],
        ),
        "wait 9\nuntil done\n",
    )),
    must_run(expect_stdout(
        emits(
            inline(
                "reaction_resource",
                concat!(
                    "use std.coroutine.*\n",
                    "use std.io.(IO, println)\n",
                    "type Counter wrap (n: I32)\n",
                    "def read: () ->{Counter} I32 = () => (resource Counter).n\n",
                    "def subscribe: () ->{Reactive, Counter, IO} () = () => reaction { println \"count ${read ():?}\"; () }\n",
                    "with Counter = Counter (n: 5) {\n",
                    "  with Reactive = reactive_scope () {\n",
                    "    subscribe ()\n",
                    "  }\n",
                    "}\n",
                ),
                "coroutines",
            ),
            &["read", "subscribe"],
        ),
        "count 5\n",
    )),
    must_run(expect_stdout(
        emits(
            inline(
                "derived_initializer_and_instance",
                concat!(
                    "use std.io.(IO, println)\n",
                    "let signal count = 0\n",
                    "let doubled = count + count\n",
                    "def make: () ->{state.read, IO} I32 = () => {\n",
                    "  let local = count * 3\n",
                    "  println \"local ${local:?}\"\n",
                    "  local\n",
                    "}\n",
                    "count = 2\n",
                    "println \"doubled ${doubled:?}\"\n",
                    "let result = make ()\n",
                ),
                "coroutines",
            ),
            &["make"],
        ),
        "doubled 4\nlocal 6\n",
    )),
    must_run(expect_stdout(
        emits(
            inline(
                "derived_droppable_capture",
                concat!(
                    "use std.cinterop.(CString, c_string)\n",
                    "use std.io.(IO, println)\n",
                    "extern \"c\" { strlen: CString -> USize }\n",
                    "let signal base = 0\n",
                    "def render: (CString, I32) -> String = (text, extra) => \"${strlen text}+${extra}\"\n",
                    "def make: move CString ->{state.read, IO} String = move text => {\n",
                    "  let derived = render (text, base)\n",
                    "  println \"derived ${derived}\"\n",
                    "  derived\n",
                    "}\n",
                    "base = 3\n",
                    "let value = make (c_string \"len\")\n",
                    "println \"value ${value}\"\n",
                ),
                "coroutines",
            ),
            &["render", "make"],
        ),
        "derived 3+3\nvalue 3+3\n",
    )),
    // generic: the cancel unwind drops the frame bindings in plan order
    // (`first` then `second`); emission fixed the completed-coroutine
    // leak, so the completed sibling's `leaked` frame binding is dropped when
    // that coroutine completes.
    must_run(expect_stdout(
        emits(
            inline(
                "coroutine_drop_order",
                concat!(
                    "use std.coroutine.*\n",
                    "use std.cinterop.(CString, c_string)\n",
                    "use std.io.(IO, println)\n",
                    "extern \"c\" { puts: CString -> I32 }\n",
                    "type Tag wrap CString\n",
                    "impl Drop Tag { cleanup = Tag text => { puts text; () } }\n",
                    "def tag: move CString -> Tag = move text => Tag text\n",
                    "def with_tags: () -> Coroutine{Tasks, IO}<()> = () => coro {\n",
                    "  let first = tag (c_string \"first\")\n",
                    "  let second = tag (c_string \"second\")\n",
                    "  println \"tags ready\"\n",
                    "  let _ = await (yield_now ())\n",
                    "  ()\n",
                    "}\n",
                    "def completing: () -> Coroutine{IO}<()> = () => coro {\n",
                    "  let kept = tag (c_string \"leaked\")\n",
                    "  println \"completing\"\n",
                    "}\n",
                    "let sched = scheduler ()\n",
                    "with Tasks = task_scope (sched) {\n",
                    "  let doomed = spawn (with_tags ())\n",
                    "  let _ = spawn (completing ())\n",
                    "  let _ = pump (sched, 8)\n",
                    "  Task.cancel doomed\n",
                    "  let _ = pump (sched, 8)\n",
                    "  println \"cancelled ${Task.is_finished doomed:?}\"\n",
                    "}\n",
                    "println \"scope closed\"\n",
                ),
                "coroutines",
            ),
            &["tag", "with_tags", "completing"],
        ),
        "tags ready\ncompleting\nleaked\nfirst\nsecond\ncancelled True\nscope closed\n",
    )),
    must_run(expect_stdout(
        inline(
            "shared_buffer_from_array",
            "use std.shared_buffer.SharedBuffer\nlet fixed: (I32 ^ 3) = (1, 2, 3)\nlet values: SharedBuffer<I32> = SharedBuffer.from_array fixed\n",
            "emission",
        ),
        "",
    )),
    must_run(expect_stdout(
        inline(
            "local_recursive_cells",
            "def outer: () -> I32 = () => {\n def f: () -> I32 = () => g ()\n def g: () -> I32 = () => f ()\n f ()\n}\n",
            "emission",
        ),
        "",
    )),
    // Regressions for stored-closure state slots, captured mutable field
    // initialization checks, and effect-specialized await/until bodies.
    must_run(expect_stdout(
        inline(
            "local_recursive_call_state_slot",
            "def outer = value: I32 => {\n  def recurse: I32 -> I32 = n => {\n    let captured = value\n    recurse n\n  }\n  recurse 1\n}\n",
            "emission",
        ),
        "",
    )),
    must_run(expect_stdout(
        inline(
            "captured_mut_field_write",
            "def make = () => {\n  let mut point = (x: 1, y: 2)\n  let update = () => { point.x = point.x + 1; point.x }\n  update ()\n}\n",
            "emission",
        ),
        "",
    )),
    must_run(expect_stdout(
        inline(
            "await_task_effect_pair",
            "use std.coroutine.*\nuse std.io.(IO, println)\ndef leaf: () -> Coroutine{}<I32> = () => coro { 9 }\ndef waiter: () -> Coroutine{Tasks, IO}<I32> = () => coro {\n    let t = spawn (leaf ())\n    let r = await t\n    match r {\n        Completed v => v,\n        Cancelled() => 0,\n    }\n}\nlet sched = scheduler ()\nwith Tasks = task_scope (sched) {\n    let _ = spawn (waiter ())\n    let _ = pump (sched, 8)\n}\n",
            "emission",
        ),
        "",
    )),
    must_run(expect_stdout(
        inline(
            "local_generic_cells",
            "def outer: () -> I32 = () => {\n def recur: <T> T -> T = <T> value => recur value\n recur 1\n}\n",
            "emission",
        ),
        "",
    )),
    must_run(expect_stdout(
        inline(
            "natural_repeated_return",
            "def repeat: <T, N where Copy T, Natural N> T -> N -> (T ^ N) = <T, N where Copy T, Natural N> value => n => (value ^ N)\nlet repeated: (I32 ^ 3) = repeat 7 3\n",
            "emission",
        ),
        "",
    )),
    must_run(expect_stdout(
        inline(
            "effect_closure_resources",
            "use std.io.(IO, println)\ndef twice: <effect E> (() ->{E} ()) ->{E} () = <effect E> f => { f (); f () }\ndef output: () ->{IO} () = () => println \"hello\"\ntwice output\n",
            "emission",
        ),
        "hello\nhello\n",
    )),
    // Effect-generic functions, with and without type
    // parameters, over IO, user and `mut` resources, an open row, an empty row,
    // and state effects, called concretely and from generic bodies. Lambdas
    // whose effects are inferred after the call is instantiated must still
    // pass their resources through the instance.
    must_run(expect_stdout(
        inline(
            "effect_generic_rows",
            concat!(
                "use std.io.(IO, println)\n",
                "\n",
                "type Counter wrap (value: I32)\n",
                "type Label wrap (text: String)\n",
                "\n",
                "def apply: <T, effect E> (T, T ->{E} ()) ->{E} () = <T, effect E> (x, f) => f x\n",
                "def twice: <effect E> (() ->{E} ()) ->{E} () = <effect E> f => { f (); f () }\n",
                "def both: <T, effect E> (T, T ->{E, IO} ()) ->{E, IO} () = <T, effect E> (x, f) => { f x; f x }\n",
                "\n",
                "def show: I32 ->{IO} () = x => println \"${x}\"\n",
                "def silent: I32 -> () = x => ()\n",
                "def tag: I32 ->{Label, IO} () = x => println \"${(resource Label).text}${x}\"\n",
                "def bump: I32 ->{mut Counter} () = x => {\n",
                "    (resource Counter).value = (resource Counter).value + x\n",
                "}\n",
                "def hello: () ->{IO} () = () => println \"hello\"\n",
                "\n",
                "def forward: <A where Copy A> (A, A ->{IO} ()) ->{IO} () = <A where Copy A> (a, g) => apply (a, g)\n",
                "def forward_twice: <A where Copy A> (A, A ->{IO} ()) ->{IO} () = <A where Copy A> (a, g) => both (a, g)\n",
                "\n",
                "apply (1, show)\n",
                "apply (2, silent)\n",
                "twice hello\n",
                "with Label = Label (text: \"n\") {\n",
                "    apply (3, tag)\n",
                "    both (4, tag)\n",
                "}\n",
                "let mut counter = Counter (value: 10)\n",
                "with mut Counter = counter {\n",
                "    apply (5, bump)\n",
                "    twice (() => bump 1)\n",
                "}\n",
                "println \"${counter.value}\"\n",
                "forward (6, show)\n",
                "forward_twice (7, show)\n",
                "let mut hits = 0\n",
                "apply (8, (x: I32) => { hits = hits + x })\n",
                "println \"${hits}\"\n",
            ),
            "emission",
        ),
        "1\nhello\nhello\nn3\nn4\nn4\n17\n6\n7\n7\n8\n",
    )),
    // Effect-parameterized aliases as parameters of effect-generic functions.
    must_run(expect_stdout(
        inline(
            "effect_generic_alias_types",
            concat!(
                "use std.io.(IO, println)\n",
                "type Task{E} = () ->{E} ()\n",
                "type Handler{E}<T> = T ->{E} ()\n",
                "def launch: <effect E> Task{E} ->{E} () = <effect E> task => task ()\n",
                "def feed: <T, effect E> (T, Handler{E}<T>) ->{E} () = <T, effect E> (x, h) => h x\n",
                "def show: I32 ->{IO} () = x => println \"${x}\"\n",
                "launch (() => println \"task\")\n",
                "feed (5, show)\n",
                "let mut ticks = 0\n",
                "launch (() => { ticks = ticks + 1 })\n",
                "println \"${ticks}\"\n",
            ),
            "emission",
        ),
        "task\n5\n1\n",
    )),
    // An effect-polymorphic value stored and passed as a parameter, with resource and empty instantiations.
    must_run(expect_stdout(
        inline(
            "effect_polymorphic_goal",
            concat!(
                "use std.io.(IO, println)\n",
                "\n",
                "def twice: <effect E> (() ->{E} ()) ->{E} () = <effect E> f => { f (); f () }\n",
                "\n",
                "let stored: <effect E> (() ->{E} ()) ->{E} () = twice\n",
                "def run: (<effect E> (() ->{E} ()) ->{E} ()) ->{IO} () = repeat => {\n",
                "    let mut count = 0\n",
                "    repeat (() => println \"hi\")          // E := {IO}\n",
                "    repeat (() => { count = count + 1 })  // E := {} (state effects are erased)\n",
                "    println \"${count}\"\n",
                "}\n",
                "run stored\n",
            ),
            "emission",
        ),
        "hi\nhi\n2\n",
    )),
    // Effect-polymorphic values with user and `mut` resources.
    must_run(expect_stdout(
        inline(
            "effect_polymorphic_resources",
            concat!(
                "use std.io.(IO, println)\n",
                "\n",
                "type Counter wrap (value: I32)\n",
                "type Label wrap (text: String)\n",
                "\n",
                "def twice: <effect E> (() ->{E} ()) ->{E} () = <effect E> f => { f (); f () }\n",
                "def bump: () ->{mut Counter} () = () => {\n",
                "    (resource Counter).value = (resource Counter).value + 1\n",
                "}\n",
                "def tag: () ->{Label, IO} () = () => println (resource Label).text\n",
                "\n",
                "let stored: <effect E> (() ->{E} ()) ->{E} () = twice\n",
                "\n",
                "def use_label: (<effect E> (() ->{E} ()) ->{E} ()) ->{Label, IO} () = repeat => {\n",
                "    repeat tag\n",
                "}\n",
                "def use_counter: (<effect E> (() ->{E} ()) ->{E} ()) ->{mut Counter} () = repeat => {\n",
                "    repeat bump\n",
                "}\n",
                "\n",
                "with Label = Label (text: \"label\") {\n",
                "    use_label stored\n",
                "}\n",
                "let mut counter = Counter (value: 10)\n",
                "with mut Counter = counter {\n",
                "    use_counter stored\n",
                "}\n",
                "println \"${counter.value}\"\n",
            ),
            "emission",
        ),
        "label\nlabel\n12\n",
    )),
    // Values quantifying a type and an effect, with an open row.
    must_run(expect_stdout(
        inline(
            "effect_polymorphic_type_and_effect",
            concat!(
                "use std.io.(IO, println)\n",
                "\n",
                "type Label wrap (text: String)\n",
                "\n",
                "def apply: <T, effect E> (T, T ->{E} ()) ->{E} () = <T, effect E> (x, f) => f x\n",
                "def both: <T, effect E> (T, T ->{E, IO} ()) ->{E, IO} () = <T, effect E> (x, f) => { f x; f x }\n",
                "\n",
                "let applier: <T, effect E> (T, T ->{E} ()) ->{E} () = apply\n",
                "let bother: <T, effect E> (T, T ->{E, IO} ()) ->{E, IO} () = both\n",
                "\n",
                "def show: I32 ->{IO} () = x => println \"${x}\"\n",
                "def tag: I32 ->{Label, IO} () = x => println \"${(resource Label).text}${x}\"\n",
                "def silent: I32 -> () = x => ()\n",
                "\n",
                "applier (1, show)\n",
                "applier (2, silent)\n",
                "bother (3, show)\n",
                "with Label = Label (text: \"n\") {\n",
                "    applier (5, tag)\n",
                "    bother (6, tag)\n",
                "}\n",
                "let mut hits = 0\n",
                "applier (7, (x: I32) => { hits = hits + x })\n",
                "println \"${hits}\"\n",
            ),
            "emission",
        ),
        "1\n3\n3\nn5\nn6\nn6\n7\n",
    )),
    // Effect-generic functions that call one another with their own effect variable, plain and as an open row.
    must_run(expect_stdout(
        inline(
            "effect_generic_nested",
            concat!(
                "use std.io.(IO, println)\n",
                "\n",
                "type Label wrap (text: String)\n",
                "\n",
                "def twice: <effect E> (() ->{E} ()) ->{E} () = <effect E> f => { f (); f () }\n",
                "def four: <effect E> (() ->{E} ()) ->{E} () = <effect E> f => { twice f; twice f }\n",
                "def with_io: <effect E> (() ->{E, IO} ()) ->{E, IO} () = <effect E> f => { println \"before\"; f (); println \"after\" }\n",
                "def nested: <effect E> (() ->{E, IO} ()) ->{E, IO} () = <effect E> f => with_io f\n",
                "\n",
                "def hello: () ->{IO} () = () => println \"hello\"\n",
                "def tag: () ->{Label, IO} () = () => println (resource Label).text\n",
                "\n",
                "four hello\n",
                "nested hello\n",
                "with Label = Label (text: \"L\") {\n",
                "    four tag\n",
                "    nested tag\n",
                "}\n",
            ),
            "emission",
        ),
        "hello\nhello\nhello\nhello\nbefore\nhello\nafter\nL\nL\nL\nL\nbefore\nL\nafter\n",
    )),
    // A polymorphic value whose implementation calls an effect-generic function.
    must_run(expect_stdout(
        inline(
            "effect_polymorphic_nested",
            concat!(
                "use std.io.(IO, println)\n",
                "type Label wrap (text: String)\n",
                "def twice: <effect E> (() ->{E} ()) ->{E} () = <effect E> f => { f (); f () }\n",
                "def two: <effect E> (() ->{E} ()) ->{E} () = <effect E> f => { twice f; twice f; () }\n",
                "def hello: () ->{IO} () = () => println \"hello\"\n",
                "def tag: () ->{Label, IO} () = () => println (resource Label).text\n",
                "two hello\n",
                "with Label = Label (text: \"L\") { two tag }\n",
                "let stored: <effect E> (() ->{E} ()) ->{E} () = two\n",
                "def run: (<effect E> (() ->{E} ()) ->{E} ()) ->{IO} () = repeat => { repeat (() => println \"x\") }\n",
                "run stored\n",
            ),
            "emission",
        ),
        "hello\nhello\nhello\nhello\nL\nL\nL\nL\nx\nx\nx\nx\n",
    )),
    // An effect-generic function that passes its own row to a polymorphic value, with and without fixed effects beside the variable.
    must_run(expect_stdout(
        inline(
            "effect_polymorphic_forwarding",
            concat!(
                "use std.io.(IO, println)\n",
                "\n",
                "type Label wrap (text: String)\n",
                "\n",
                "def twice: <effect E> (() ->{E} ()) ->{E} () = <effect E> f => { f (); f () }\n",
                "def outer: <effect E> ((<effect F> (() ->{F} ()) ->{F} ()), () ->{E} ()) ->{E} () = <effect E> (rep, g) => rep g\n",
                "def outer_io: <effect E> ((<effect F> (() ->{F} ()) ->{F} ()), () ->{E, IO} ()) ->{E, IO} () = <effect E> (rep, g) => {\n",
                "    println \"go\"\n",
                "    rep g\n",
                "}\n",
                "\n",
                "def hello: () ->{IO} () = () => println \"hello\"\n",
                "def tag: () ->{Label, IO} () = () => println (resource Label).text\n",
                "let stored: <effect F> (() ->{F} ()) ->{F} () = twice\n",
                "\n",
                "outer (stored, hello)\n",
                "outer_io (stored, hello)\n",
                "with Label = Label (text: \"L\") {\n",
                "    outer (stored, tag)\n",
                "    outer_io (stored, tag)\n",
                "}\n",
            ),
            "emission",
        ),
        "hello\nhello\ngo\nhello\nhello\nL\nL\ngo\nL\nL\n",
    )),
    // A block argument passed to an effect-generic callee.
    must_run(expect_stdout(
        inline(
            "effect_generic_thunk_argument",
            concat!(
                "use std.io.(IO, println)\n",
                "def sum_twice: <effect F> (() ->{F} I32) ->{F} I32 = <effect F> f => f () + f ()\n",
                "def five: () ->{IO} I32 = () => { println \"five\"; 5 }\n",
                "def outer: (() ->{IO} I32) ->{IO} I32 = g => sum_twice { g () }\n",
                "println \"${outer five}\"\n",
            ),
            "emission",
        ),
        "five\nfive\n10\n",
    )),
    // Closures and synthesized thunks whose rows name a run-time effect variable
    // capture values; their environments follow the dynamic layout.
    must_run(expect_stdout(
        inline(
            "effect_polymorphic_captures",
            concat!(
                "use std.io.(IO, println)\n",
                "\n",
                "def twice: <effect E> (() ->{E} ()) ->{E} () = <effect E> f => { f (); f () }\n",
                "def sum_twice: <effect F> (() ->{F} I32) ->{F} I32 = <effect F> f => f () + f ()\n",
                "\n",
                "def through_local: <effect E> (() ->{E} ()) ->{E, IO} () = <effect E> g => {\n",
                "    let h: () ->{E, IO} () = () => { g (); println \"after\" }\n",
                "    h ()\n",
                "}\n",
                "def make: <effect E> (() ->{E} ()) -> (() ->{E} ()) = <effect E> g => () => { g (); g () }\n",
                "def thunked: <effect E> (() ->{E} I32) ->{E} I32 = <effect E> g => sum_twice { g () }\n",
                "\n",
                "def hello: () ->{IO} () = () => println \"hello\"\n",
                "def five: () ->{IO} I32 = () => { println \"five\"; 5 }\n",
                "\n",
                "let local: <effect E> (() ->{E} ()) ->{E, IO} () = through_local\n",
                "let maker: <effect E> (() ->{E} ()) -> (() ->{E} ()) = make\n",
                "let thunk: <effect E> (() ->{E} I32) ->{E} I32 = thunked\n",
                "\n",
                "local hello\n",
                "let made = maker hello\n",
                "made ()\n",
                "println \"${thunk five}\"\n",
                "let base = \"captured\"\n",
                "let repeat: <effect E> (() ->{E} ()) ->{E, IO} () = <effect E> f => { f (); println base }\n",
                "def run: (<effect E> (() ->{E} ()) ->{E, IO} ()) ->{IO} () = r => r hello\n",
                "run repeat\n",
            ),
            "emission",
        ),
        "hello\nafter\nhello\nhello\nfive\nfive\n10\nhello\ncaptured\n",
    )),
    // Effect-polymorphic values instantiated at function types with empty, one,
    // and several resources, inside a dynamic body, and adapted to schemes that
    // fix, reorder, or open their effect parameter.
    must_run(expect_stdout(
        inline(
            "effect_polymorphic_instantiation",
            concat!(
                "use std.io.(IO, println)\n",
                "\n",
                "type Label wrap (text: String)\n",
                "type Counter wrap (value: I32)\n",
                "\n",
                "def twice: <effect E> (() ->{E} ()) ->{E} () = <effect E> f => { f (); f () }\n",
                "def apply: <T, effect E> (T, T ->{E} ()) ->{E} () = <T, effect E> (x, f) => f x\n",
                "\n",
                "def hello: () ->{IO} () = () => println \"io\"\n",
                "def tag: () ->{IO, Label} () = () => println (resource Label).text\n",
                "def silent: () -> () = () => ()\n",
                "def bump: () ->{mut Counter} () = () => { (resource Counter).value = (resource Counter).value + 1 }\n",
                "def show: I32 ->{IO} () = x => println \"${x}\"\n",
                "\n",
                "let stored: <effect E> (() ->{E} ()) ->{E} () = twice\n",
                "let applier: <T, effect E> (T, T ->{E} ()) ->{E} () = apply\n",
                "\n",
                "let at_io: (() ->{IO} ()) ->{IO} () = stored\n",
                "let at_label: (() ->{IO, Label} ()) ->{IO, Label} () = stored\n",
                "let at_none: (() -> ()) -> () = stored\n",
                "let at_counter: (() ->{mut Counter} ()) ->{mut Counter} () = stored\n",
                "let fixed: <T> (T, T ->{IO} ()) ->{IO} () = applier\n",
                "let reordered: <effect G, U> (U, U ->{G} ()) ->{G} () = applier\n",
                "let opened: <effect H> (I32, I32 ->{H, IO} ()) ->{H, IO} () = applier\n",
                "\n",
                "def inside: <effect E> (() ->{E} ()) ->{E, IO, Label} () = <effect E> g => {\n",
                "    let local: (() ->{E, IO, Label} ()) ->{E, IO, Label} () = stored\n",
                "    let h: () ->{E, IO, Label} () = () => { g (); println (resource Label).text }\n",
                "    local h\n",
                "}\n",
                "let poly_inside: <effect E> (() ->{E} ()) ->{E, IO, Label} () = inside\n",
                "\n",
                "at_io hello\n",
                "at_none silent\n",
                "fixed (1, show)\n",
                "reordered (2, show)\n",
                "opened (3, show)\n",
                "let mut counter = Counter (value: 10)\n",
                "with Label = Label (text: \"L\") {\n",
                "    at_label tag\n",
                "    with mut Counter = counter {\n",
                "        at_counter bump\n",
                "        poly_inside bump\n",
                "    }\n",
                "}\n",
                "println \"${counter.value}\"\n",
            ),
            "emission",
        ),
        "io\nio\n1\n2\n3\nL\nL\nL\nL\n14\n",
    )),
    // A callee row with fixed resources beside a variable instantiated at a row
    // that has fixed resources of its own: bundles are found by key, so the
    // nested and flat spellings of one row share an ABI.
    must_run(expect_stdout(
        inline(
            "effect_polymorphic_nested_rows",
            concat!(
                "use std.io.(IO, println)\n",
                "\n",
                "type Label wrap (text: String)\n",
                "type Counter wrap (value: I32)\n",
                "\n",
                "def labelled: <effect F> (() ->{F, Label} ()) ->{F, Label} () = <effect F> f => f ()\n",
                "def plain: <effect F> (() ->{F} ()) ->{F} () = <effect F> f => f ()\n",
                "def outer: <effect E> (() ->{E, IO, Label} ()) ->{E, IO, Label} () = <effect E> h => { labelled h; plain h }\n",
                "def wrapped: <effect E> (() ->{E} ()) ->{E, IO, Label} () = <effect E> g => {\n",
                "    let h: () ->{E, IO, Label} () = () => { g (); println (resource Label).text }\n",
                "    labelled h\n",
                "}\n",
                "def work: () ->{IO, Label, mut Counter} () = () => {\n",
                "    (resource Counter).value = (resource Counter).value + 1\n",
                "    println \"${(resource Label).text} ${(resource Counter).value}\"\n",
                "}\n",
                "def bump: () ->{mut Counter} () = () => { (resource Counter).value = (resource Counter).value + 1 }\n",
                "\n",
                "let poly_outer: <effect E> (() ->{E, IO, Label} ()) ->{E, IO, Label} () = outer\n",
                "let poly_wrapped: <effect E> (() ->{E} ()) ->{E, IO, Label} () = wrapped\n",
                "\n",
                "let mut counter = Counter (value: 10)\n",
                "with Label = Label (text: \"L\") {\n",
                "    with mut Counter = counter {\n",
                "        outer work\n",
                "        poly_outer work\n",
                "        poly_wrapped bump\n",
                "    }\n",
                "}\n",
                "println \"${counter.value}\"\n",
            ),
            "emission",
        ),
        "L 11\nL 12\nL 13\nL 14\nL\n15\n",
    )),
    // Polymorphic values whose implementations read and write module-level
    // bindings.
    must_run(expect_stdout(
        inline(
            "polymorphic_module_bindings",
            concat!(
                "use std.io.(IO, println)\n",
                "let greeting = \"hello\"\n",
                "let mut total = 0\n",
                "let show: <T where Copy T> T ->{IO} T = <T where Copy T> x => { println greeting; x }\n",
                "let add: <T where Copy T> T ->{state} T = <T where Copy T> x => { total = total + 1; x }\n",
                "let a = show 1\n",
                "let b = show 2.5\n",
                "let c = add 3\n",
                "let d = add 4.5\n",
                "println \"${a} ${b} ${c} ${d} ${total}\"\n",
            ),
            "emission",
        ),
        "hello\nhello\n1 2.5 3 4.5 2\n",
    )),
    // Scheme lambdas nested in a polymorphic value's implementation, used at
    // concrete types and at the enclosing run-time type. A use at instantiated
    // types names that instantiation's closure, not the binding's polymorphic one.
    must_run(expect_stdout(
        inline(
            "polymorphic_nested_scheme_calls",
            concat!(
                "use std.io.(IO, println)\n",
                "def outer: <T where Copy T> T -> (T, T, T) = <T where Copy T> t => {\n",
                "    let inner: <U where Copy U> U -> T = <U where Copy U> u => t\n",
                "    let echo: <U where Copy U> U -> U = <U where Copy U> u => u\n",
                "    (inner 1, inner 2.5, echo t)\n",
                "}\n",
                "let stored: <T where Copy T> T -> (T, T, T) = outer\n",
                "let (a, b, c) = stored 7\n",
                "let (d, e, f) = stored 0.5\n",
                "println \"${a} ${b} ${c} ${d} ${e} ${f}\"\n",
                "let (g, h, i) = outer 3\n",
                "println \"${g} ${h} ${i}\"\n",
            ),
            "emission",
        ),
        "7 7 7 0.5 0.5 0.5\n3 3 3\n",
    )),
    // Bounded scheme lambdas nested in a bounded implementation: their own
    // bounds at concrete and run-time types, the enclosing bound through a
    // capture, and both together.
    must_run(expect_stdout(
        inline(
            "trait_dictionary_nested_lambdas",
            concat!(
                "use std.io.(IO, println)\n",
                "def outer: <T where Display T, Copy T> T -> String = <T where Display T, Copy T> t => {\n",
                "    let both: <U where Display U, Copy U> U -> String = <U where Display U, Copy U> u => \"${ToString.to_string t}/${ToString.to_string u}\"\n",
                "    let own: <U where Display U, Copy U> U -> String = <U where Display U, Copy U> u => ToString.to_string u\n",
                "    let enclosing: <U where Copy U> U -> String = <U where Copy U> u => ToString.to_string t\n",
                "    \"${both 1} ${both 2.5} ${both t} ${own t} ${own 3} ${enclosing 4} ${enclosing t}\"\n",
                "}\n",
                "let stored: <T where Display T, Copy T> T -> String = outer\n",
                "println (stored 7)\n",
                "println (stored 0.5)\n",
                "println (outer 9)\n",
            ),
            "emission",
        ),
        "7/1 7/2.5 7/7 7 3 7 7\n0.5/1 0.5/2.5 0.5/0.5 0.5 3 0.5 0.5\n9/1 9/2.5 9/9 9 3 9 9\n",
    )),
    // Concrete tuples and sums passed to a Debug-bounded function, directly and as
    // a polymorphic value, from top-level code and from a concrete function. The
    // structural dictionary has no implementation to point at; it is built at the
    // call from static descriptors and component dictionaries.
    must_run(expect_stdout(
        inline(
            "trait_dictionary_concrete_structural",
            concat!(
                "use std.io.(IO, println)\n",
                "use std.fmt.Formatter\n",
                "def show: <T where Debug T> move T ->{IO} () = <T where Debug T> move value => println (Formatter.debug value)\n",
                "let stored: <T where Debug T> move T ->{IO} () = show\n",
                "let text: String = \"x\"\n",
                "let either: I32 | String = 5\n",
                "show (1, 2)\n",
                "stored (1, text)\n",
                "stored either\n",
                "stored ((1, 2.5), 3)\n",
                "def from_def: () ->{IO} () = () => {\n",
                "    let other: I32 | String = \"y\"\n",
                "    show (3, 4)\n",
                "    stored (5, 6)\n",
                "    stored other\n",
                "}\n",
                "from_def ()\n",
            ),
            "emission",
        ),
        "(1, 2)\n(1, \"x\")\n5\n((1, 2.5), 3)\n(3, 4)\n(5, 6)\n\"y\"\n",
    )),
    // Clone, Index and iteration over List through dictionaries, at concrete and
    // run-time element types, including a nested list clone (the dynamic
    // __buffer_clone and its buffer finalizer), and a bounded def used as a closure
    // at a run-time type (its closure stores every dictionary its entry binds).
    must_run(expect_stdout(
        inline(
            "trait_dictionary_list_operations",
            concat!(
                "use std.io.(IO, println)\n",
                "use std.list.List\n",
                "def copy_one: <T where Clone T> List<T> -> List<T> = <T where Clone T> items => Clone.clone items\n",
                "let stored: <T where Clone T> List<T> -> List<T> = copy_one\n",
                "def first: <A where Copy A> List<A> -> A = <A where Copy A> items => items[USize :: 0]\n",
                "let poly_first: <A where Copy A> List<A> -> A = first\n",
                "def print_all: <A where Display A, Copy A> move List<A> ->{IO} () = <A where Display A, Copy A> move items => {\n",
                "    for item in items { println (ToString.to_string item) }\n",
                "}\n",
                "def copied_then_printed: <A where Clone A, Copy A, Display A> List<A> ->{IO} () = <A where Clone A, Copy A, Display A> items => {\n",
                "    let copied = copy_one items\n",
                "    println (ToString.to_string copied[USize :: 1])\n",
                "    print_all copied\n",
                "}\n",
                "let poly: <A where Clone A, Copy A, Display A> List<A> ->{IO} () = copied_then_printed\n",
                "def describe: <T where Display T> T -> String = <T where Display T> value => ToString.to_string value\n",
                "def apply: <A where Copy A> (A -> String, A) -> String = <A where Copy A> (f, a) => f a\n",
                "def run: <B where Display B, Copy B> B -> String = <B where Display B, Copy B> b => apply (describe.<B>, b)\n",
                "let poly_run: <B where Display B, Copy B> B -> String = run\n",
                "def main_like: () ->{IO} () = () => {\n",
                "    let items: List<I32> = List.of (4, 5)\n",
                "    let copied = stored items\n",
                "    for x in copied { println \"${x}\" }\n",
                "    println \"${poly_first items}\"\n",
                "    let more: List<F64> = List.of (1.5, 2.5)\n",
                "    poly more\n",
                "    let first_row: List<I32> = List.of (1, 2)\n",
                "    let second_row: List<I32> = List.of (3,)\n",
                "    let nested: List<List<I32>> = List.of (first_row, second_row)\n",
                "    let deep = stored nested\n",
                "    println \"nested clone\"\n",
                "    println (poly_run 4)\n",
                "    println (poly_run 2.5)\n",
                "}\n",
                "main_like ()\n",
            ),
            "emission",
        ),
        "4\n5\n4\n2.5\n1.5\n2.5\nnested clone\n4\n2.5\n",
    )),
    // String bytes: `to_bytes` returns an independent copy, `bytes` iterates
    // without copying (including empty and multi-byte strings), `from_utf8` takes a
    // moved list, a C string validates in place, and Display/Debug output is
    // unchanged when the formatter grows past its initial 16 bytes.
    must_run(expect_stdout(
        inline(
            "string_bytes_and_formatting",
            concat!(
                "use std.io.(IO, println)\n",
                "use std.cinterop.(CString, c_string)\n",
                "use std.fmt.Formatter\n",
                "use std.list.List\n",
                "use std.string.InvalidUtf8\n",
                "def sum: String -> String = text => {\n",
                "    let mut count: USize = 0\n",
                "    let mut total: USize = 0\n",
                "    for byte in (String.bytes text) {\n",
                "        count = count + 1\n",
                "        total = total + (byte as USize)\n",
                "    }\n",
                "    \"${count}/${total}\"\n",
                "}\n",
                "def invalid: () -> List<U8> = () => {\n",
                "    let mut bytes: List<U8> = List.new ()\n",
                "    List.push bytes 195\n",
                "    List.push bytes 40\n",
                "    bytes\n",
                "}\n",
                "def run: () ->{IO} () = () => {\n",
                "    let text = \"héllo\"\n",
                "    let mut copy = String.to_bytes text\n",
                "    List.set_unchecked copy 0 72\n",
                "    println \"${List.length copy} ${text == \"héllo\"}\"\n",
                "    println (sum text)\n",
                "    println (sum \"\")\n",
                "    println (sum \"日€\")\n",
                "    match (String.from_utf8 copy) { Ok s => println s, InvalidUtf8 => println \"invalid\", }\n",
                "    match (String.from_utf8 (invalid ())) { Ok s => println s, InvalidUtf8 => println \"invalid\", }\n",
                "    let converted: Ok<String> | InvalidUtf8 = TryConvert.try_convert (String.to_bytes \"abc\")\n",
                "    match converted { Ok s => println s, InvalidUtf8 => println \"invalid\", }\n",
                "    let c = c_string \"cstr\"\n",
                "    match (CString.to_string c) { Ok s => println s, InvalidUtf8 => println \"invalid\", }\n",
                "    let bad_c = CString.from_string_unchecked (String.from_utf8_unchecked (invalid ()))\n",
                "    match (CString.to_string bad_c) { Ok s => println s, InvalidUtf8 => println \"invalid\", }\n",
                "    println (Formatter.debug \"tab\\t \\\"q\\\" back\\\\ nl\\n\")\n",
                "    println (Formatter.display \"0123456789abcdef0123456789abcdef0123456789\")\n",
                "    println (Formatter.debug \"0123456789abcdef0123456789abcdef0123456789\")\n",
                "}\n",
                "run ()\n",
            ),
            "emission",
        ),
        concat!(
            "6 True\n6/795\n0/0\n6/1074\nHéllo\ninvalid\nabc\ncstr\ninvalid\n",
            "\"tab\\t \\\"q\\\" back\\\\ nl\\n\"\n",
            "0123456789abcdef0123456789abcdef0123456789\n",
            "\"0123456789abcdef0123456789abcdef0123456789\"\n",
        ),
    )),
    // Index reads of a plain `let` local inside a function: the read-only place is
    // a stack copy of the local's value.
    must_run(expect_stdout(
        inline(
            "local_index_places",
            concat!(
                "use std.io.(IO, println)\n",
                "use std.list.List\n",
                "def run: () ->{IO} () = () => {\n",
                "    let a: List<I32> = List.of (4, 5, 6)\n",
                "    let v = a[USize :: 1]\n",
                "    println \"${v} ${a[USize :: 2]}\"\n",
                "    let nested: List<I32> = List.of (a[USize :: 0], 9)\n",
                "    println \"${nested[USize :: 0]} ${nested[USize :: 1]}\"\n",
                "}\n",
                "run ()\n",
            ),
            "emission",
        ),
        "5 6\n4 9\n",
    )),
    // A `with mut` provider inside a function borrows its value through a place,
    // which the instance body must keep reachable; the provider also reaches a
    // bounded polymorphic value's effectful member.
    must_run(expect_stdout(
        inline(
            "with_mut_inside_functions",
            concat!(
                "use std.io.(IO, println)\n",
                "type Counter wrap (value: I32)\n",
                "trait Speak T { speak: T ->{IO, mut Counter} () }\n",
                "impl Speak I32 { speak = value => { (resource Counter).value = (resource Counter).value + value; println \"i32 ${value}\" } }\n",
                "def bump: () ->{mut Counter} () = () => { (resource Counter).value = (resource Counter).value + 1 }\n",
                "def talk: <T where Speak T, Copy T> T ->{IO, mut Counter} () = <T where Speak T, Copy T> value => Speak.speak value\n",
                "let stored: <T where Speak T, Copy T> T ->{IO, mut Counter} () = talk\n",
                "def run: () ->{IO} () = () => {\n",
                "    let mut counter = Counter (value: 0)\n",
                "    with mut Counter = counter {\n",
                "        bump ()\n",
                "        stored 5\n",
                "    }\n",
                "    println \"${counter.value}\"\n",
                "}\n",
                "run ()\n",
            ),
            "emission",
        ),
        "i32 5\n6\n",
    )),
    // A generic function whose result names an associated type
    // (`Iterator.Item Iter`), used at concrete types, from a generic body with
    // inferred and explicit type arguments, and through a polymorphic value: each
    // use resolves the projection through the bound's implementation.
    must_run(expect_stdout(
        inline(
            "projection_results",
            concat!(
                "use std.io.(IO, println)\n",
                "use std.list.(List, ListIntoIter)\n",
                "use std.iterator.(Iterator, IntoIterator, IterStep)\n",
                "def step: <Iter where Iterator Iter> move Iter -> IterStep<Iter, Iterator.Item Iter> = <Iter where Iterator Iter> move iter => Iterator.next iter\n",
                "def first: <A where Display A, Copy A> move List<A> ->{IO} () = <A where Display A, Copy A> move items => {\n",
                "    match step (IntoIterator.into_iterator items) {\n",
                "        IterStep.Yield (item, rest) => println (ToString.to_string item),\n",
                "        _ => println \"empty\",\n",
                "    }\n",
                "}\n",
                "def explicit: <A where Display A, Copy A> move List<A> ->{IO} () = <A where Display A, Copy A> move items => {\n",
                "    match step.<ListIntoIter<A>> (IntoIterator.into_iterator items) {\n",
                "        IterStep.Yield (item, rest) => println (ToString.to_string item),\n",
                "        _ => println \"empty\",\n",
                "    }\n",
                "}\n",
                "let poly: <A where Display A, Copy A> move List<A> ->{IO} () = first\n",
                "def main_like: () ->{IO} () = () => {\n",
                "    let numbers: List<I32> = List.of (4, 5)\n",
                "    match step (IntoIterator.into_iterator numbers) {\n",
                "        IterStep.Yield (item, rest) => println \"${item + 1}\",\n",
                "        _ => println \"empty\",\n",
                "    }\n",
                "    let more: List<F64> = List.of (1.5, 2.5)\n",
                "    poly more\n",
                "    let again: List<I32> = List.of (7, 8)\n",
                "    explicit again\n",
                "}\n",
                "main_like ()\n",
            ),
            "emission",
        ),
        "5\n1.5\n7\n",
    )),
    must_run(expect_stdout(
        inline(
            "product_trait_argument",
            "trait Merge Left Right Output { merge: (Left, Right) -> Output }\nimpl Merge I32 I32 I32 { merge = (left, right) => left + right }\ndef combine: <L, R, O where Merge L R O> (L, R) -> O = <L, R, O where Merge L R O> pair => Merge.merge pair\nlet total: I32 = combine (20, 22)\n",
            "emission",
        ),
        "",
    )),
    must_run(expect_stdout(
        inline(
            "nested_expression_return",
            "def identity = (value: I32) => value\ndef answer = () => { identity { return 42; }; 0; }\nanswer ()\n",
            "emission",
        ),
        "",
    )),
    must_run(expect_stdout(
        inline(
            "sibling_initializer_names",
            "let a: I32 = { mod foo { pub let value: I32 = 1 }; foo.value }\nlet b: I32 = { mod foo { pub let value: I32 = 2 }; foo.value }\n",
            "emission",
        ),
        "",
    )),
    expect_stdout(
        inline(
            "block_tail_coroutine",
            "use std.coroutine.*\ndef f: () -> Coroutine{}<I32> = () => { coro { 42 } }\nlet held = f ()\n",
            "emission",
        ),
        "",
    ),
    // Parenthesized product rule: a plain one-element product `(e)` is its element even
    // when `e`'s own type is a product (`()` or a pair); lowering used to read
    // that type as the parenthesized product's layout and reject the program.
    must_run(expect_stdout(
        emits(
            inline(
                "parenthesized_singletons",
                concat!(
                    "use std.io.(IO, println)\n",
                    "def nothing: () -> () = () => ()\n",
                    "def pair: () -> (I32, I32) = () => (1, 2)\n",
                    "def show: <T where Copy T, Debug T> T ->{IO} () = <T where Copy T, Debug T> value => {\n",
                    "    let same = (value)\n",
                    "    println \"${same:?}\"\n",
                    "}\n",
                    "(println \"effectful\")\n",
                    "let unit = (nothing ())\n",
                    "let empty = (())\n",
                    "let (a, b) = (pair ())\n",
                    "let p = (3, 4)\n",
                    "let (c, d) = (p)\n",
                    "println \"${a:?} ${b:?} ${c:?} ${d:?}\"\n",
                    "show (5, 6)\n",
                    "show 7\n",
                    "show ()\n",
                ),
                "emission",
            ),
            &["show"],
        ),
        "effectful\n1 2 3 4\n(5, 6)\n7\n()\n",
    )),
    // Every route that reaches an extern callable value receives closure-shaped
    // parameters, so the adapter loads a borrowed `CString` before the native
    // call; the caller releases the temporary.
    must_run(expect_stdout(
        emits(
            inline(
                "extern_adapter_abi",
                concat!(
                    "use std.cinterop.(CString, c_string)\n",
                    "extern \"c\" { puts: CString -> I32 }\n",
                    "def evaluate: (() -> I32) -> I32 = callback => callback ()\n",
                    "def call_it: (CString -> I32) -> I32 = callback => callback (c_string \"callback\")\n",
                    "def direct: CString -> I32 = value => puts value\n",
                    "def value: () -> (CString -> I32) = () => puts\n",
                    "def captured: () -> (() -> I32) = () => {\n",
                    "    let adapter = puts\n",
                    "    () => adapter (c_string \"closure\")\n",
                    "}\n",
                    "def thunk_env: move CString -> I32 = move value => evaluate { puts value }\n",
                    "def thunk_temporary: () -> I32 = () => evaluate { puts (c_string \"temporary\"); 1 }\n",
                    "let first = call_it direct\n",
                    "let adapter = value ()\n",
                    "let second = adapter (c_string \"value\")\n",
                    "let third = captured ()\n",
                    "let fourth = third ()\n",
                    "let fifth = thunk_env (c_string \"thunk\")\n",
                    "let sixth = thunk_temporary ()\n",
                ),
                "regressions",
            ),
            &[
                "evaluate",
                "call_it",
                "direct",
                "value",
                "captured",
                "thunk_env",
                "thunk_temporary",
            ],
        ),
        "callback\nvalue\nclosure\nthunk\ntemporary\n",
    )),
    // A field write resolves to its base's signal for notification, so a
    // reaction over a signal product field re-runs. A field projection never
    // writes initialization state; the base is already initialized when the
    // projection executes.
    must_run(expect_stdout(
        emits(
            inline(
                "signal_field_writes",
                concat!(
                    "use std.io.(IO, println)\n",
                    "let signal point = (x: 0, y: 0)\n",
                    "reaction {\n",
                    "    println \"seen ${point.x}\"\n",
                    "}\n",
                    "point.x = 5\n",
                    "point.x = 7\n",
                    "let signal outer = (left: (x: 0, y: 0), right: 0)\n",
                    "reaction {\n",
                    "    println \"nested ${outer.left.x}\"\n",
                    "}\n",
                    "outer.left.x = 4\n",
                    "def captured = () => {\n",
                    "    let mut local = (x: 1, y: 2)\n",
                    "    let update = () => { local.x = 9 }\n",
                    "    update ()\n",
                    "    local.x\n",
                    "}\n",
                    "println \"captured ${captured ()}\"\n",
                ),
                "regressions",
            ),
            &["captured"],
        ),
        "seen 0\nseen 5\nseen 7\nnested 0\nnested 4\ncaptured 9\n",
    )),
    // An early exit closes every task scope opened since its target, right
    // after reactive disposal and before owned drops. A `break` out of the loop
    // abandons the inner scope, cancelling its child before its next resume.
    must_run(expect_stdout(
        emits(
            inline(
                "task_scope_break_exit",
                concat!(
                    "use std.coroutine.*\n",
                    "use std.io.(IO, println)\n",
                    "def worker: () -> Coroutine{Tasks, IO}<()> = () => coro {\n",
                    "    println \"task start\"\n",
                    "    let _ = await (yield_now ())\n",
                    "    println \"task end\"\n",
                    "}\n",
                    "def abandoning: () -> Coroutine{Tasks, IO}<()> = () => coro {\n",
                    "    let sched = scheduler ()\n",
                    "    let handle = loop {\n",
                    "        with Tasks = task_scope (sched) {\n",
                    "            let child = spawn (worker ())\n",
                    "            let _ = pump (sched, 1)\n",
                    "            break child\n",
                    "        }\n",
                    "    }\n",
                    "    println \"break finished ${Task.is_finished handle:?}\"\n",
                    "    ()\n",
                    "}\n",
                    "let sched = scheduler ()\n",
                    "with Tasks = task_scope (sched) {\n",
                    "    let _ = spawn (abandoning ())\n",
                    "    let _ = pump (sched, 16)\n",
                    "}\n",
                    "println \"done\"\n",
                ),
                "regressions",
            ),
            &["worker", "abandoning"],
        ),
        "task start\nbreak finished True\ndone\n",
    )),
    // The same cancellation through `continue`: the abandoned child never
    // reaches its trailing output.
    must_run(expect_stdout(
        emits(
            inline(
                "task_scope_continue_exit",
                concat!(
                    "use std.coroutine.*\n",
                    "use std.io.(IO, println)\n",
                    "def worker: () -> Coroutine{Tasks, IO}<()> = () => coro {\n",
                    "    println \"task start\"\n",
                    "    let _ = await (yield_now ())\n",
                    "    println \"task end\"\n",
                    "}\n",
                    "def continuing: () -> Coroutine{Tasks, IO}<()> = () => coro {\n",
                    "    let sched = scheduler ()\n",
                    "    let mut index = 0\n",
                    "    loop {\n",
                    "        index = index + 1\n",
                    "        with Tasks = task_scope (sched) {\n",
                    "            let child = spawn (worker ())\n",
                    "            let _ = pump (sched, 1)\n",
                    "            if (index == 1) { continue }\n",
                    "            println \"second finished ${Task.is_finished child:?}\"\n",
                    "            break\n",
                    "        }\n",
                    "    }\n",
                    "    ()\n",
                    "}\n",
                    "let sched = scheduler ()\n",
                    "with Tasks = task_scope (sched) {\n",
                    "    let _ = spawn (continuing ())\n",
                    "    let _ = pump (sched, 16)\n",
                    "}\n",
                    "println \"done\"\n",
                ),
                "regressions",
            ),
            &["worker", "continuing"],
        ),
        "task start\nsecond finished False\ndone\n",
    )),
    // `return` closes the open scope before the owned drops, cancelling the
    // child it spawned: after the return, pumping the scheduler never reaches
    // the child's trailing output. (An ordinary function can spawn since the
    // `spawn` effect-variable fix.)
    must_run(expect_stdout(
        inline(
            "task_scope_return_exit",
            concat!(
                "use std.coroutine.*\n",
                "use std.io.(IO, println)\n",
                "def worker: () -> Coroutine{Tasks, IO}<()> = () => coro {\n",
                "    println \"task start\"\n",
                "    let _ = await (yield_now ())\n",
                "    println \"task end\"\n",
                "}\n",
                "def early: Scheduler ->{IO} I32 = sched => {\n",
                "    with Tasks = task_scope (sched) {\n",
                "        let child = spawn (worker ())\n",
                "        let _ = pump (sched, 1)\n",
                "        return 1\n",
                "    }\n",
                "    0\n",
                "}\n",
                "let sched = scheduler ()\n",
                "println \"returned ${early sched}\"\n",
                "let _ = pump (sched, 16)\n",
                "println \"done\"\n",
            ),
            "regressions",
        ),
        "task start\nreturned 1\ndone\n",
    )),
    // A coroutine that completes normally drops its live frame bindings in plan
    // order, before the result is published. The cell state skips a moved-out
    // or never-initialized binding, a cancelled coroutine still drops exactly
    // once through the unwind, and a child-awaited coroutine drops its own
    // frame bindings on completion.
    must_run(expect_stdout(
        emits(
            inline(
                "coroutine_completion_drops",
                concat!(
                    "use std.coroutine.*\n",
                    "use std.cinterop.(CString, c_string)\n",
                    "use std.io.(IO, println)\n",
                    "extern \"c\" { puts: CString -> I32 }\n",
                    "type Tag wrap CString\n",
                    "impl Drop Tag { cleanup = Tag text => { puts text; () } }\n",
                    "def tag: move CString -> Tag = move text => Tag text\n",
                    "def completes: () -> Coroutine{}<()> = () => coro {\n",
                    "    let kept = tag (c_string \"complete\")\n",
                    "    ()\n",
                    "}\n",
                    "def moved_out: () -> Coroutine{}<()> = () => coro {\n",
                    "    let first = tag (c_string \"moved\")\n",
                    "    let second = first\n",
                    "    ()\n",
                    "}\n",
                    "def never_ran: Bool -> Coroutine{}<()> = condition => coro {\n",
                    "    if (condition) {\n",
                    "        let never = tag (c_string \"never\")\n",
                    "        ()\n",
                    "    }\n",
                    "}\n",
                    "def cancelled: () -> Coroutine{Tasks}<()> = () => coro {\n",
                    "    let doomed = tag (c_string \"cancel\")\n",
                    "    let _ = await (yield_now ())\n",
                    "    ()\n",
                    "}\n",
                    "def child: () -> Coroutine{}<Tag> = () => coro {\n",
                    "    let held = tag (c_string \"child\")\n",
                    "    held\n",
                    "}\n",
                    "def parent: () -> Coroutine{}<()> = () => coro {\n",
                    "    let outer = tag (c_string \"parent\")\n",
                    "    let result = await (child ())\n",
                    "    ()\n",
                    "}\n",
                    "let first = block_on (completes ())\n",
                    "let second = block_on (moved_out ())\n",
                    "let third = block_on (never_ran False)\n",
                    "let sched = scheduler ()\n",
                    "with Tasks = task_scope (sched) {\n",
                    "    let doomed = spawn (cancelled ())\n",
                    "    let _ = pump (sched, 1)\n",
                    "    Task.cancel doomed\n",
                    "    let _ = pump (sched, 1)\n",
                    "    let _ = spawn (parent ())\n",
                    "    let _ = pump (sched, 8)\n",
                    "}\n",
                    "println \"done\"\n",
                ),
                "regressions",
            ),
            &[
                "tag",
                "completes",
                "moved_out",
                "never_ran",
                "cancelled",
                "child",
                "parent",
            ],
        ),
        "complete\nmoved\ncancel\nparent\nchild\ndone\n",
    )),
    // A generic `Drop` implementation applies by header unification plus bound
    // discharge. The conditional `Copy T` bound holds for `Box<I32>`/`Box (I32,
    // I32)` (user drop runs) and fails for `Box CString` (no user drop; the
    // `CString` is still freed), including nested products and sums.
    must_run(expect_stdout(
        emits(
            inline(
                "generic_drop_selection",
                concat!(
                    "use std.cinterop.(CString, c_string)\n",
                    "use std.io.(IO, println)\n",
                    "extern \"c\" { puts: CString -> I32 }\n",
                    "type Box<T> wrap (T)\n",
                    "impl<T where Copy T> Drop Box<T> { cleanup = Box value => { puts (c_string \"copy box\"); () } }\n",
                    "def run_i32: () -> () = () => { let b = Box 2; () }\n",
                    "def run_product: () -> () = () => { let b = Box (1, 2); () }\n",
                    "def run_cstring: () -> () = () => { let b = Box (c_string \"free me\"); () }\n",
                    "def run_nested: () -> () = () => {\n",
                    "    let b: (Box<I32>, Box<CString>) = (Box 3, Box (c_string \"x\"))\n",
                    "    ()\n",
                    "}\n",
                    "def run_sum: Bool -> () = condition => {\n",
                    "    let value: (Box<I32> | Box<CString>) = when { condition => Box 4, else => Box (c_string \"y\") }\n",
                    "    ()\n",
                    "}\n",
                    "run_i32 ()\n",
                    "run_product ()\n",
                    "run_cstring ()\n",
                    "run_nested ()\n",
                    "run_sum True\n",
                    "run_sum False\n",
                    "println \"done\"\n",
                ),
                "regressions",
            ),
            &[
                "run_i32",
                "run_product",
                "run_cstring",
                "run_nested",
                "run_sum",
            ],
        ),
        "copy box\ncopy box\ncopy box\ncopy box\ndone\n",
    )),
    // A generic `Drop` at two instantiations drops through its own instance:
    // an owned local, a moved-out local (dropped once), a returned value, a
    // closure capture, a coroutine frame binding, and a drop body whose
    // parameter is not owned by the method (no double drop of `Inner`).
    must_run(expect_stdout(
        emits(
            inline(
                "generic_drop_ownership",
                concat!(
                    "use std.coroutine.*\n",
                    "use std.cinterop.(CString, c_string)\n",
                    "use std.io.(IO, println)\n",
                    "extern \"c\" { puts: CString -> I32 }\n",
                    "type Wrapper<T> wrap (T)\n",
                    "impl<T> Drop Wrapper<T> { cleanup = Wrapper value => { puts (c_string \"wrapper\"); () } }\n",
                    "def wrap: <T> move T -> Wrapper<T> = <T> move value => Wrapper value\n",
                    "def run_i32: () -> () = () => { let w = wrap 1; () }\n",
                    "def run_cstring: () -> () = () => { let w = wrap (c_string \"x\"); () }\n",
                    "def moved_out: () -> () = () => {\n",
                    "    let first = wrap (c_string \"moved\")\n",
                    "    let second = first\n",
                    "    ()\n",
                    "}\n",
                    "def returns: () -> Wrapper<CString> = () => {\n",
                    "    let held = wrap (c_string \"returned\")\n",
                    "    held\n",
                    "}\n",
                    "def consumes: () -> () = () => {\n",
                    "    let value = returns ()\n",
                    "    ()\n",
                    "}\n",
                    "def keeper: move (Wrapper<I32>) -> (() -> I32) = move value => () => 1\n",
                    "def closure: () -> () = () => {\n",
                    "    let held = wrap 5\n",
                    "    let peek = keeper held\n",
                    "    peek ()\n",
                    "    ()\n",
                    "}\n",
                    "def coroutine: () -> Coroutine{}<()> = () => coro {\n",
                    "    let held = wrap 6\n",
                    "    ()\n",
                    "}\n",
                    "type Inner wrap CString\n",
                    "impl Drop Inner { cleanup = Inner text => { puts text; () } }\n",
                    "type Outer<T> wrap (T)\n",
                    "impl<T> Drop Outer<T> { cleanup = Outer value => { puts (c_string \"outer\"); () } }\n",
                    "def outer: <T> move T -> Outer<T> = <T> move value => Outer value\n",
                    "def owned_parameter: () -> () = () => {\n",
                    "    let value = outer (Inner (c_string \"inner\"))\n",
                    "    ()\n",
                    "}\n",
                    "run_i32 ()\n",
                    "run_cstring ()\n",
                    "moved_out ()\n",
                    "consumes ()\n",
                    "closure ()\n",
                    "let first = block_on (coroutine ())\n",
                    "owned_parameter ()\n",
                    "println \"done\"\n",
                ),
                "regressions",
            ),
            &[
                "wrap",
                "run_i32",
                "run_cstring",
                "moved_out",
                "returns",
                "consumes",
                "keeper",
                "closure",
                "coroutine",
                "outer",
                "owned_parameter",
            ],
        ),
        "wrapper\nwrapper\nwrapper\nwrapper\nwrapper\nwrapper\nouter\ninner\ndone\n",
    )),
    // A coroutine's declared row bounds its body, as a function declaration's
    // does: over-declared coroutines take the declared row and run when
    // awaited, spawned, and driven by `block_on`.
    must_run(expect_stdout(
        emits(
            inline(
                "over_declared_coroutines",
                concat!(
                    "use std.coroutine.*\n",
                    "use std.io.(IO, println)\n",
                    "def quiet: () -> Coroutine{Tasks, IO}<I32> = () => coro { 5 }\n",
                    "def outer: () -> Coroutine{Tasks, IO}<()> = () => coro {\n",
                    "    let v = await (quiet ())\n",
                    "    println \"awaited ${v:?}\"\n",
                    "}\n",
                    "def wide: () -> Coroutine{IO}<I32> = () => coro { 3 }\n",
                    "let sched = scheduler ()\n",
                    "with Tasks = task_scope (sched) {\n",
                    "    let _ = spawn (outer ())\n",
                    "    let _ = spawn (quiet ())\n",
                    "    let _ = pump (sched, 8)\n",
                    "}\n",
                    "println \"block_on ${block_on (wide ()):?}\"\n",
                ),
                "regressions",
            ),
            &["quiet", "outer", "wide"],
        ),
        "awaited 5\nblock_on 3\n",
    )),
    // A temporary passed to a borrowed parameter is owned by the call site and
    // dropped right after the call, on every route; a `move` parameter's
    // callee drops it instead. A borrowed named binding and the elements of a
    // spread named product stay with their owner until scope exit, while the
    // borrowed elements of a spread temporary are dropped after the call.
    must_run(expect_stdout(
        emits(
            inline(
                "borrowed_temporaries_drop_after_call",
                concat!(
                    "use std.cinterop.(CString, c_string)\n",
                    "extern \"c\" { puts: CString -> I32 }\n",
                    "type Tag wrap CString\n",
                    "impl Drop Tag { cleanup = Tag text => { puts text; () } }\n",
                    "trait Measure T { measure: T -> I32 }\n",
                    "impl Measure Tag { measure = tag => 1 }\n",
                    "def borrow: Tag -> I32 = tag => 1\n",
                    "def take: move Tag -> I32 = move tag => 2\n",
                    "def pair: (Tag, I32) -> I32 = (tag, count) => count\n",
                    "def both: (Tag, Tag) -> I32 = (first, second) => 2\n",
                    "def apply: (Tag -> I32) -> I32 = f => f (Tag (c_string \"drop indirect borrowed\"))\n",
                    "def apply_move: ((move Tag) -> I32) -> I32 = f => f (Tag (c_string \"drop indirect moved\"))\n",
                    "def mixed: (move Tag, Tag) -> I32 = (move first, second) => 2\n",
                    "def generic: <T> (T, T) -> I32 = <T> (left, right) => 2\n",
                    "def make: () -> (Tag, Tag) = () => (Tag (c_string \"drop spread left\"), Tag (c_string \"drop spread right\"))\n",
                    "def run: () -> () = () => {\n",
                    "    puts (c_string \"direct borrowed\");\n",
                    "    borrow (Tag (c_string \"drop direct borrowed\"));\n",
                    "    puts (c_string \"direct moved\");\n",
                    "    take (Tag (c_string \"drop direct moved\"));\n",
                    "    puts (c_string \"indirect borrowed\");\n",
                    "    apply borrow;\n",
                    "    puts (c_string \"indirect moved\");\n",
                    "    apply_move take;\n",
                    "    puts (c_string \"trait borrowed\");\n",
                    "    Measure.measure (Tag (c_string \"drop trait borrowed\"));\n",
                    "    puts (c_string \"product element\");\n",
                    "    pair (Tag (c_string \"drop product element\"), 3);\n",
                    "    puts (c_string \"named binding\");\n",
                    "    let named = Tag (c_string \"drop named at scope exit\")\n",
                    "    borrow named;\n",
                    "    let spread = (Tag (c_string \"drop spread second\"), Tag (c_string \"drop spread first\"))\n",
                    "    both (...spread);\n",
                    "    puts (c_string \"spread temporary\");\n",
                    "    both (...make ());\n",
                    "    puts (c_string \"spread temporary mixed\");\n",
                    "    mixed (...make ());\n",
                    "    puts (c_string \"spread temporary generic\");\n",
                    "    generic (...make ());\n",
                    "    puts (c_string \"extern C string\");\n",
                    "    puts (c_string \"printed by puts\");\n",
                    "    puts (c_string \"end of scope\");\n",
                    "    ()\n",
                    "}\n",
                    "let _ = run ()\n",
                ),
                "ownership",
            ),
            &[
                "run",
                "apply",
                "apply_move",
                "borrow",
                "take",
                "pair",
                "both",
                "mixed",
                "make",
            ],
        ),
        "direct borrowed\ndrop direct borrowed\ndirect moved\ndrop direct moved\nindirect borrowed\ndrop indirect borrowed\nindirect moved\ndrop indirect moved\ntrait borrowed\ndrop trait borrowed\nproduct element\ndrop product element\nnamed binding\nspread temporary\ndrop spread right\ndrop spread left\nspread temporary mixed\ndrop spread left\ndrop spread right\nspread temporary generic\ndrop spread right\ndrop spread left\nextern C string\nprinted by puts\nend of scope\ndrop spread first\ndrop spread second\ndrop named at scope exit\n",
    )),
    // A `Shared` into the middle of a managed allocation keeps the whole
    // allocation alive across collections: an array viewed as a slice and a
    // frozen buffer. No element is finalized during the churn.
    must_run(expect_stdout(
        emits(
            inline(
                "interior_shared_values_keep_their_allocation_alive",
                concat!(
                    "use std.shared.(Shared)\n",
                    "use std.cinterop.(CString, c_string)\n",
                    "use std.shared_buffer.SharedBuffer\n",
                    "use std.buffer.Buffer\n",
                    "extern \"c\" { puts: CString -> I32 }\n",
                    "type Tag wrap CString\n",
                    "impl Drop Tag { cleanup = Tag text => { puts text; () } }\n",
                    "def from_array: () -> Shared<Tag> = () => {\n",
                    "    let values: SharedBuffer<Tag> = SharedBuffer.from_array (Tag (c_string \"drop array first\"), Tag (c_string \"drop array second\"), Tag (c_string \"drop array third\"))\n",
                    "    SharedBuffer.get_shared_unchecked values 2\n",
                    "}\n",
                    "def from_frozen: () -> Shared<Tag> = () => {\n",
                    "    let mut buffer: Buffer<Tag> = Buffer.with_capacity 4\n",
                    "    Buffer.push buffer (Tag (c_string \"drop frozen first\"))\n",
                    "    Buffer.push buffer (Tag (c_string \"drop frozen second\"))\n",
                    "    let frozen = Buffer.into_shared_buffer buffer\n",
                    "    SharedBuffer.get_shared_unchecked frozen 1\n",
                    "}\n",
                    "def churn: I32 -> I32 = n => {\n",
                    "    let mut index = 0\n",
                    "    loop {\n",
                    "        if (index == n) { break index }\n",
                    "        let garbage = \"x\" + \"yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy\"\n",
                    "        index = index + 1\n",
                    "        continue\n",
                    "    }\n",
                    "}\n",
                    "let array = from_array ()\n",
                    "let frozen = from_frozen ()\n",
                    "let spins = churn 100000\n",
                    "puts (c_string \"after churn\")\n",
                    "let first = Shared.replace (array, Tag (c_string \"drop replacement\"))\n",
                    "let third = Shared.replace (frozen, Tag (c_string \"drop replacement\"))\n",
                    "puts (c_string \"replaced\")\n",
                ),
                "ownership",
            ),
            &["from_array", "from_frozen", "churn"],
        ),
        "after churn\nreplaced\n",
    )),
    // Reading a buffer element costs nothing at collection time, so a
    // loop that reads many of them while allocating stays linear.
    must_run(expect_stdout(
        emits(
            inline(
                "buffer_reads_in_a_loop_stay_linear",
                concat!(
                    "use std.io.println\n",
                    "use std.buffer.Buffer\n",
                    "def run: USize -> USize = n => {\n",
                    "    let mut buffer: Buffer<U8> = Buffer.with_capacity 16\n",
                    "    Buffer.push buffer 7;\n",
                    "    let mut index: USize = 0\n",
                    "    let mut total: USize = 0\n",
                    "    loop {\n",
                    "        if (index == n) { break total }\n",
                    "        let value = Buffer.get_unchecked buffer 0\n",
                    "        let garbage = \"x\" + \"y\"\n",
                    "        total = total + 1\n",
                    "        index = index + 1\n",
                    "        continue\n",
                    "    }\n",
                    "}\n",
                    "println \"${run 100000:?}\"\n",
                ),
                "ownership",
            ),
            &["run"],
        ),
        "100000\n",
    )),
    // A map-style higher-order generic called from concrete code: the
    // concrete closure is reabstracted into a dynamic one.
    expect_stdout(
        must_run(emits(
            inline(
                "higher_order_map",
                concat!(
                    "use std.io.println\n",
                    "def map3: <T where Copy T> (T -> T, (T ^ 3)) -> (T ^ 3) = <T where Copy T> (f, values) => (f values.0, f values.1, f values.2)\n",
                    "def inc: I32 -> I32 = value => value + 1\n",
                    "let mapped = map3.<I32> (inc, (1, 2, 3))\n",
                    "println \"${mapped.0} ${mapped.1} ${mapped.2}\"\n",
                ),
                "regressions",
            ),
            &["map3", "inc"],
        )),
        "2 3 4\n",
    ),
    // A generic that returns a function: the dynamic result is reabstracted
    // back into a concrete closure.
    expect_stdout(
        must_run(emits(
            inline(
                "returns_function",
                concat!(
                    "use std.io.println\n",
                    "def first: <T where Copy T> T -> T -> T = <T where Copy T> start => end => end\n",
                    "let f = first 7\n",
                    "let result = f 3\n",
                    "println \"${result}\"\n",
                ),
                "regressions",
            ),
            &["first"],
        )),
        "3\n",
    ),
    // A generic body with a resource effect and a resource-binding call: the
    // dynamic instance receives the provider as a pointer and passes it to the
    // concrete callee.
    expect_stdout(
        must_run(inline(
            "generic_resource_effect",
            concat!(
                "use std.io.(IO, println)\n",
                "def announce: <T where Copy T> T ->{IO} () = <T where Copy T> value => {\n",
                "    println \"announced\"\n",
                "}\n",
                "announce 7\n",
                "announce (U8 :: 1)\n",
            ),
            "core",
        )),
        "announced\nannounced\n",
    ),
    // A string template inside a generic body: the interpolations have
    // concrete types, so the dynamic body calls the concrete formatter ABI.
    expect_stdout(
        must_run(inline(
            "generic_string_template",
            concat!(
                "use std.io.println\n",
                "def describe: <T where Copy T> T -> String = <T where Copy T> value => {\n",
                "    let n = 3\n",
                "    \"n=${n}\"\n",
                "}\n",
                "println (describe 1)\n",
                "println (describe (U8 :: 2))\n",
            ),
            "core",
        )),
        "n=3\nn=3\n",
    ),
    expect_stdout(
        must_run(inline(
            "polymorphic_goal",
            concat!(
                "use std.io.println\n",
                "def identity: <T> move T -> T = <T> move value => value\n",
                "def consume: (<T> move T -> T) -> (I32, String) =\n",
                "    f => (f 42, f \"hello\")\n",
                "type Functions wrap (identity: <T> move T -> T,)\n",
                "let mut selected: <T> move T -> T = identity\n",
                "let fs = Functions (identity: selected)\n",
                "let pair = consume fs.identity\n",
                "println \"${pair.0} ${pair.1}\"\n",
            ),
            "polymorphic",
        )),
        "42 hello\n",
    ),
    expect_stdout(
        must_run(inline(
            "polymorphic_binding",
            concat!(
                "use std.io.println\n",
                "def identity: <T> move T -> T = <T> move value => value\n",
                "let id = identity\n",
                "let a = id 42\n",
                "let b: String = id \"hello\"\n",
                "let c = id (1, 2)\n",
                "println \"${a} ${b} ${c.0}${c.1}\"\n",
            ),
            "polymorphic",
        )),
        "42 hello 12\n",
    ),
    expect_stdout(
        must_run(inline(
            "polymorphic_explicit_arguments",
            concat!(
                "use std.io.println\n",
                "def identity: <T> move T -> T = <T> move value => value\n",
                "let id = identity\n",
                "let a = id.<I32> 42\n",
                "let b: String = id.<_> \"x\"\n",
                "println \"${a} ${b}\"\n",
            ),
            "polymorphic",
        )),
        "42 x\n",
    ),
    expect_stdout(
        must_run(inline(
            "polymorphic_field",
            concat!(
                "use std.io.println\n",
                "def identity: <T> move T -> T = <T> move value => value\n",
                "type Functions wrap (identity: <T> move T -> T,)\n",
                "let fs = Functions (identity: identity)\n",
                "let a = fs.identity 5\n",
                "let b: String = fs.identity \"five\"\n",
                "println \"${a} ${b}\"\n",
            ),
            "polymorphic",
        )),
        "5 five\n",
    ),
    expect_stdout(
        must_run(inline(
            "polymorphic_result",
            concat!(
                "use std.io.println\n",
                "def identity: <T> move T -> T = <T> move value => value\n",
                "def make: () -> (<U> move U -> U) = () => identity\n",
                "let m = make ()\n",
                "let a = m 7\n",
                "let b: String = m \"seven\"\n",
                "println \"${a} ${b}\"\n",
            ),
            "polymorphic",
        )),
        "7 seven\n",
    ),
    expect_stdout(
        must_run(inline(
            "polymorphic_mutable",
            concat!(
                "use std.io.println\n",
                "def identity: <T> move T -> T = <T> move value => value\n",
                "let mut s: <T> move T -> T = identity\n",
                "s = identity\n",
                "let a = s 8\n",
                "let b: String = s \"eight\"\n",
                "println \"${a} ${b}\"\n",
            ),
            "polymorphic",
        )),
        "8 eight\n",
    ),
    expect_stdout(
        must_run(inline(
            "polymorphic_parameter",
            concat!(
                "use std.io.println\n",
                "def identity: <T> move T -> T = <T> move value => value\n",
                "def call: <A> (<U> move U -> U, move A) -> A = <A> (f, move a) => f a\n",
                "def consume: (<U> move U -> U) -> (I32, String) = f => (f 1, f \"two\")\n",
                "let x = call (identity, 11)\n",
                "let y: String = call (identity, \"eleven\")\n",
                "let r: (I32, String) = consume identity\n",
                "println \"${x} ${y} ${r.0} ${r.1}\"\n",
            ),
            "polymorphic",
        )),
        "11 eleven 1 two\n",
    ),
    expect_stdout(
        must_run(inline(
            "polymorphic_inside_generic_body",
            concat!(
                "use std.io.println\n",
                "def identity: <T> move T -> T = <T> move value => value\n",
                "def apply: <A where Copy A> A -> (A, A) = <A where Copy A> a => {\n",
                "    let f: <U> move U -> U = identity\n",
                "    f (a, a)\n",
                "}\n",
                "def forward: <A> move A -> A = <A> move a => {\n",
                "    let f: <U> move U -> U = identity\n",
                "    f a\n",
                "}\n",
                "let p = apply 9\n",
                "let s: String = forward \"three\"\n",
                "println \"${p.0} ${p.1} ${s}\"\n",
            ),
            "polymorphic",
        )),
        "9 9 three\n",
    ),
    expect_stdout(
        must_run(inline(
            "polymorphic_instantiation_binding",
            concat!(
                "use std.io.println\n",
                "def identity: <T> move T -> T = <T> move value => value\n",
                "let f = identity\n",
                "let c: move I32 -> I32 = f\n",
                "let a = c 5\n",
                "let g = f.<I32>\n",
                "let b = g 6\n",
                "println \"${a} ${b}\"\n",
            ),
            "polymorphic",
        )),
        "5 6\n",
    ),
    expect_stdout(
        must_run(inline(
            "polymorphic_instantiation_parameter",
            concat!(
                "use std.io.println\n",
                "def identity: <T> move T -> T = <T> move value => value\n",
                "def consume: (<U> move U -> U) -> I32 = f => {\n",
                "    let c: move I32 -> I32 = f\n",
                "    c 6\n",
                "}\n",
                "type Functions wrap (identity: <T> move T -> T,)\n",
                "let fs = Functions (identity: identity)\n",
                "let s: move String -> String = fs.identity\n",
                "let r = consume identity\n",
                "let t: String = s \"nine\"\n",
                "println \"${r} ${t}\"\n",
            ),
            "polymorphic",
        )),
        "6 nine\n",
    ),
    expect_stdout(
        must_run(inline(
            "polymorphic_instantiation_inside_generic_body",
            concat!(
                "use std.io.println\n",
                "def identity: <T> move T -> T = <T> move value => value\n",
                "def apply: <A> (<U> move U -> U, move A) -> A = <A> (f, move a) => {\n",
                "    let c: move A -> A = f\n",
                "    c a\n",
                "}\n",
                "def pair: <A where Copy A> A -> (A, A) = <A where Copy A> a => {\n",
                "    let f: <U> move U -> U = identity\n",
                "    let c: move (A, A) -> (A, A) = f\n",
                "    c (a, a)\n",
                "}\n",
                "let x = apply (identity, 8)\n",
                "let p = pair 3\n",
                "println \"${x} ${p.0} ${p.1}\"\n",
            ),
            "polymorphic",
        )),
        "8 3 3\n",
    ),
    expect_stdout(
        must_run(inline(
            "polymorphic_function_values_across_the_boundary",
            concat!(
                "use std.io.println\n",
                "def identity: <T> move T -> T = <T> move value => value\n",
                "def twice: <T where Copy T> (T -> T, T) -> T = <T where Copy T> (f, x) => f (f x)\n",
                "def adder: <T where Copy T> T -> (T -> T) = <T where Copy T> x => y => y\n",
                "def increment: I32 -> I32 = y => y + 1\n",
                "let t = twice\n",
                "let r = t.<I32> (increment, 40)\n",
                "let a = adder\n",
                "let f = a 5\n",
                "let s = f 7\n",
                "println \"${r} ${s}\"\n",
            ),
            "polymorphic",
        )),
        "42 7\n",
    ),
    expect_stdout(
        must_run(inline(
            "polymorphic_lambda_scheme_instantiation",
            concat!(
                "use std.io.println\n",
                "def identity: <T> move T -> T = <T> move value => value\n",
                "let id: <T> move T -> T = <T> move (x: T) => x\n",
                "let c: move I32 -> I32 = id\n",
                "let a = c 5\n",
                "let b = id 6\n",
                "println \"${a} ${b}\"\n",
            ),
            "polymorphic",
        )),
        "5 6\n",
    ),
    expect_stdout(
        must_run(inline(
            "polymorphic_scheme_subsumption",
            concat!(
                "use std.io.println\n",
                "def identity: <T> move T -> T = <T> move value => value\n",
                "def first: <A, B> (move A, move B) -> A = <A, B> (move a, move b) => a\n",
                "let swapped: <Y, X> (move X, move Y) -> X = first\n",
                "let pairs: <T> move (T, T) -> (T, T) = identity\n",
                "let renamed: <V> move V -> V = identity\n",
                "def apply: (<A> move (A, A) -> (A, A)) -> I32 = f => {\n",
                "    let p = f (4, 5)\n",
                "    p.0 + p.1\n",
                "}\n",
                "let a: I32 = swapped (1, \"x\")\n",
                "let b: String = swapped (\"s\", 2)\n",
                "let c = pairs (\"x\", \"y\")\n",
                "let d = renamed 3\n",
                "let e = apply identity\n",
                "def pass: (<Y, X> (move X, move Y) -> X) -> I32 = f => f (6, 7)\n",
                "def run: () -> I32 = () => pass first\n",
                "let f = run ()\n",
                "println \"${a} ${b} ${c.0}${c.1} ${d} ${e} ${f}\"\n",
            ),
            "polymorphic",
        )),
        "1 s xy 3 9 6\n",
    ),
    // Instantiating at concrete function types converts callbacks and
    // results between the concrete and dynamic closure ABIs, including a
    // mutated callback written back. `inside` instantiates at a dynamic shape
    // when the differential run dictionary-passes it.
    expect_stdout(
        must_run(inline(
            "polymorphic_function_typed_instantiation",
            concat!(
                "use std.io.println\n",
                "def twice: <T where Copy T> (T -> T) -> (T -> T) = <T where Copy T> f => x => f (f x)\n",
                "let poly_twice: <T where Copy T> (T -> T) -> (T -> T) = twice\n",
                "let concrete_twice: (I32 -> I32) -> (I32 -> I32) = poly_twice\n",
                "let add_two = concrete_twice (x => x + 1)\n",
                "let pair_apply: <T where Copy T> (T -> T, T) -> T = <T where Copy T> (f, x) => f x\n",
                "let concrete_pair: (I32 -> I32, I32) -> I32 = pair_apply\n",
                "let nested: <T where Copy T> ((T -> T) -> T) -> T = <T where Copy T> g => g (x => x)\n",
                "let concrete_nested: ((I32 -> I32) -> I32) -> I32 = nested\n",
                "let replace: <T where Copy T> (mut (T -> T), T) -> T = <T where Copy T> (mut f, x) => { let before = f x; f = y => y; before }\n",
                "let concrete_replace: (mut (I32 -> I32), I32) -> I32 = replace\n",
                "let mut doubler: I32 -> I32 = x => x * 2\n",
                "let first = concrete_replace (doubler, 5)\n",
                "let second = doubler 5\n",
                "def inside: <A where Copy A> A -> A = <A where Copy A> a => {\n",
                "    let poly: <T, U where Copy T, Copy U> (T -> T, U) -> U = <T, U where Copy T, Copy U> (f, u) => { let ignored = f; u }\n",
                "    let mixed: (I32 -> I32, A) -> A = poly\n",
                "    mixed (x => x, a)\n",
                "}\n",
                "println \"${add_two 40} ${concrete_pair (x => x * 2, 21)} ${concrete_nested (f => f 9)} ${first} ${second} ${inside 7}\"\n",
            ),
            "polymorphic",
        )),
        "42 42 9 10 5 7\n",
    ),
    // A mutated concrete callback passed to a polymorphic value from a
    // dynamic body converts into the dynamic shape and back.
    expect_stdout(
        must_run(inline(
            "polymorphic_mutable_callback_from_dynamic_body",
            concat!(
                "use std.io.println\n",
                "let replace: <T where Copy T> (mut (T -> T), T) -> T = <T where Copy T> (mut f, x) => { let before = f x; f = y => y; before }\n",
                "let user: <A where Copy A> A -> I32 = <A where Copy A> a => {\n",
                "    let mut doubler: I32 -> I32 = x => x * 2\n",
                "    let first = replace.<I32> (doubler, 5)\n",
                "    let second = doubler 5\n",
                "    first * 100 + second\n",
                "}\n",
                "println \"${user 0}\"\n",
            ),
            "polymorphic",
        )),
        "1005\n",
    ),
    // An instantiation that the checker also coerces into a `from` wrapper or
    // a sum instantiates first, then wraps or injects the adapter closure.
    expect_stdout(
        must_run(inline(
            "polymorphic_instantiation_inside_coercion",
            concat!(
                "use std.io.println\n",
                "let poly: <T where Copy T> T -> T = <T where Copy T> value => value\n",
                "type Op from (I32 -> I32)\n",
                "let op: Op = poly\n",
                "let Op(f) = op\n",
                "type Missing wrap ()\n",
                "let maybe: (I32 -> I32) | Missing = poly\n",
                "let tag = match maybe { Missing () => 0, _ => 1 }\n",
                "println \"${f 3} ${tag}\"\n",
            ),
            "polymorphic",
        )),
        "3 1\n",
    ),
    // Calls through polymorphic values from a dynamic body whose arguments
    // and results mix the body's run-time parameter with concrete callbacks:
    // the conversions read field offsets from descriptors, including aligned
    // fields after an erased one, nested products, sums, `mut` writeback,
    // and results.
    expect_stdout(
        must_run(inline(
            "polymorphic_mixed_layout_calls",
            concat!(
                "use std.io.println\n",
                "type Call<T> wrap (T -> T)\n",
                "type Keep<U> wrap (U)\n",
                "def run_handler: <T, U where Copy T, Copy U> ((callback: T -> T, state: U), T) -> T = <T, U where Copy T, Copy U> (handler, value) => handler.callback value\n",
                "def run_flipped: <T, U where Copy T, Copy U> ((tag: I8, state: U, callback: T -> T), T) -> T = <T, U where Copy T, Copy U> (handler, value) => handler.callback value\n",
                "def run_nested: <T, U where Copy T, Copy U> ((n: U, inner: (s: U, f: T -> T)), T) -> T = <T, U where Copy T, Copy U> (outer, value) => outer.inner.f value\n",
                "def swap_callback: <T, U where Copy T, Copy U> (mut (callback: T -> T, state: U), T) -> T = <T, U where Copy T, Copy U> (mut handler, value) => { let before = handler.callback value; handler.callback = y => y; before }\n",
                "def make_handler: <T, U where Copy T, Copy U> (U, T -> T) -> (state: U, callback: T -> T) = <T, U where Copy T, Copy U> (u, f) => (state: u, callback: x => f (f x))\n",
                "def apply_maybe: <T, U where Copy T, Copy U> (Call<T> | Keep<U>, T) -> T = <T, U where Copy T, Copy U> (maybe, value) => match maybe { Call f => f value, Keep _ => value }\n",
                "def calls: <A where Copy A> (\n",
                "    <T, U where Copy T, Copy U> ((callback: T -> T, state: U), T) -> T,\n",
                "    <T, U where Copy T, Copy U> ((tag: I8, state: U, callback: T -> T), T) -> T,\n",
                "    <T, U where Copy T, Copy U> ((n: U, inner: (s: U, f: T -> T)), T) -> T,\n",
                "    <T, U where Copy T, Copy U> (mut (callback: T -> T, state: U), T) -> T,\n",
                "    <T, U where Copy T, Copy U> (U, T -> T) -> (state: U, callback: T -> T),\n",
                "    <T, U where Copy T, Copy U> (Call<T> | Keep<U>, T) -> T,\n",
                "    A,\n",
                ") -> (I32, I32, I32, I32, I32, A, I32, I32) = <A where Copy A> (run, flipped, nested, swap, make, maybe, a) => {\n",
                "    let offset = 1000\n",
                "    let first = run.<I32, A> ((callback: x => x * 3 + offset, state: a), 41)\n",
                "    let second = flipped.<I32, A> ((tag: 1, state: a, callback: x => x * 3 + offset), 41)\n",
                "    let third = nested.<I32, A> ((n: a, inner: (s: a, f: x => x + 1)), 41)\n",
                "    let mut handler: (callback: I32 -> I32, state: A) = (callback: x => x * 2, state: a)\n",
                "    let swapped = swap.<I32, A> (handler, 5)\n",
                "    let after = handler.callback 5\n",
                "    let made = make.<I32, A> (a, x => x + 10)\n",
                "    let add: I32 -> I32 = x => x + 100\n",
                "    let call: Call<I32> | Keep<A> = Call add\n",
                "    let keep: Call<I32> | Keep<A> = Keep a\n",
                "    (first, second, third, swapped * 100 + after, made.callback 1, made.state, maybe.<I32, A> (call, 5), maybe.<I32, A> (keep, 5))\n",
                "}\n",
                "let poly_calls: <A where Copy A> (\n",
                "    <T, U where Copy T, Copy U> ((callback: T -> T, state: U), T) -> T,\n",
                "    <T, U where Copy T, Copy U> ((tag: I8, state: U, callback: T -> T), T) -> T,\n",
                "    <T, U where Copy T, Copy U> ((n: U, inner: (s: U, f: T -> T)), T) -> T,\n",
                "    <T, U where Copy T, Copy U> (mut (callback: T -> T, state: U), T) -> T,\n",
                "    <T, U where Copy T, Copy U> (U, T -> T) -> (state: U, callback: T -> T),\n",
                "    <T, U where Copy T, Copy U> (Call<T> | Keep<U>, T) -> T,\n",
                "    A,\n",
                ") -> (I32, I32, I32, I32, I32, A, I32, I32) = calls\n",
                "let wide: F64 = 2.5\n",
                "let small: I8 = 3\n",
                "let (a1, b1, c1, d1, e1, f1, g1, h1) = poly_calls (run_handler, run_flipped, run_nested, swap_callback, make_handler, apply_maybe, wide)\n",
                "let (a2, b2, c2, d2, e2, f2, g2, h2) = poly_calls (run_handler, run_flipped, run_nested, swap_callback, make_handler, apply_maybe, (small, wide))\n",
                "let (x, y) = f2\n",
                "println \"${a1} ${b1} ${c1} ${d1} ${e1} ${f1} ${g1} ${h1}\"\n",
                "println \"${a2} ${b2} ${c2} ${d2} ${e2} ${x} ${y} ${g2} ${h2}\"\n",
            ),
            "polymorphic",
        )),
        "1123 1123 42 1005 21 2.5 105 5\n1123 1123 42 1005 21 3 2.5 105 5\n",
    ),
    // Instantiating polymorphic values inside a dynamic body, and adapting a
    // scheme, at types that mix run-time parameters with concrete callbacks.
    expect_stdout(
        must_run(inline(
            "polymorphic_mixed_layout_instantiation",
            concat!(
                "use std.io.println\n",
                "type Call<T> wrap (T -> T)\n",
                "type Keep<U> wrap (U)\n",
                "let run_handler: <T, U where Copy T, Copy U> ((callback: T -> T, state: U), T) -> T = <T, U where Copy T, Copy U> (handler, value) => handler.callback value\n",
                "let swap_callback: <T, U where Copy T, Copy U> (mut (callback: T -> T, state: U), T) -> T = <T, U where Copy T, Copy U> (mut handler, value) => { let before = handler.callback value; handler.callback = y => y; before }\n",
                "let make_handler: <T, U where Copy T, Copy U> (U, T -> T) -> (state: U, callback: T -> T) = <T, U where Copy T, Copy U> (u, f) => (state: u, callback: x => f (f x))\n",
                "let apply_maybe: <T, U where Copy T, Copy U> (Call<T> | Keep<U>, T) -> T = <T, U where Copy T, Copy U> (maybe, value) => match maybe { Call f => f value, Keep _ => value }\n",
                "def user: <A where Copy A> (A, Bool) -> (I32, I32, I32, I32, A) = <A where Copy A> (a, pick) => {\n",
                "    let run: ((callback: I32 -> I32, state: A), I32) -> I32 = run_handler\n",
                "    let offset = 1000\n",
                "    let first = run ((callback: x => x * 3 + offset, state: a), 41)\n",
                "    let swap: (mut (callback: I32 -> I32, state: A), I32) -> I32 = swap_callback\n",
                "    let mut handler: (callback: I32 -> I32, state: A) = (callback: x => x * 2, state: a)\n",
                "    let swapped = swap (handler, 5)\n",
                "    let after = handler.callback 5\n",
                "    let make: (A, I32 -> I32) -> (state: A, callback: I32 -> I32) = make_handler\n",
                "    let made = make (a, x => x + 10)\n",
                "    let apply: (Call<I32> | Keep<A>, I32) -> I32 = apply_maybe\n",
                "    let add: I32 -> I32 = x => x + 100\n",
                "    let chosen: Call<I32> | Keep<A> = if pick { Call add } else { Keep a }\n",
                "    (first, swapped * 100 + after, made.callback 1, apply (chosen, 5), made.state)\n",
                "}\n",
                "let poly_user: <A where Copy A> (A, Bool) -> (I32, I32, I32, I32, A) = user\n",
                "let narrowed: <A where Copy A> ((callback: I32 -> I32, state: A), I32) -> I32 = run_handler\n",
                "let wide: F64 = 2.5\n",
                "let small: I8 = 3\n",
                "let (a1, b1, c1, d1, e1) = poly_user (wide, True)\n",
                "let (a2, b2, c2, d2, e2) = poly_user ((small, wide), False)\n",
                "let (x, y) = e2\n",
                "println \"${a1} ${b1} ${c1} ${d1} ${e1}\"\n",
                "println \"${a2} ${b2} ${c2} ${d2} ${x} ${y}\"\n",
                "println \"${narrowed ((callback: x => x - 1, state: wide), 41)} ${narrowed ((callback: x => x + 1, state: (small, wide)), 41)}\"\n",
            ),
            "polymorphic",
        )),
        "1123 1005 21 105 2.5\n1123 1005 21 5 3 2.5\n40 42\n",
    ),
    expect_stdout(
        must_run(inline(
            "polymorphic_function_values_in_generic_body",
            concat!(
                "use std.io.println\n",
                "def identity: <T> move T -> T = <T> move value => value\n",
                "def twice: <T where Copy T> (T -> T, T) -> T = <T where Copy T> (f, x) => f (f x)\n",
                "def adder: <T where Copy T> T -> (T -> T) = <T where Copy T> x => y => y\n",
                "def increment: I32 -> I32 = y => y + 1\n",
                "def go: <A where Copy A> A -> (I32, A) = <A where Copy A> a => {\n",
                "    let t = twice\n",
                "    let make = adder\n",
                "    let g = make a\n",
                "    (t.<I32> (increment, 40), g a)\n",
                "}\n",
                "let r = go 7\n",
                "println \"${r.0} ${r.1}\"\n",
            ),
            "polymorphic",
        )),
        "42 7\n",
    ),
    expect_stdout(
        must_run(inline(
            "polymorphic_lambda_follows_scheme_order",
            concat!(
                "use std.io.println\n",
                "def identity: <T> move T -> T = <T> move value => value\n",
                "let pick: <A, B> (move A, move B) -> B = <A, B> (move a, move b) => b\n",
                "let x: String = pick (1, \"x\")\n",
                "let y: I32 = pick (\"s\", 2)\n",
                "println \"${x} ${y}\"\n",
            ),
            "polymorphic",
        )),
        "x 2\n",
    ),
    expect_stdout(
        must_run(inline(
            "polymorphic_adapter_outlives_its_frame",
            concat!(
                "use std.io.println\n",
                "def identity: <T> move T -> T = <T> move value => value\n",
                "def make: <A where Copy A> A -> (A -> A) = <A where Copy A> a => {\n",
                "    let f: <U> move U -> U = identity\n",
                "    let c: A -> A = f\n",
                "    c\n",
                "}\n",
                "def churn: <A where Copy A> A -> I32 = <A where Copy A> a => {\n",
                "    let tuple = (a, a, a)\n",
                "    1\n",
                "}\n",
                "let c = make 5\n",
                "let ignored = churn 1\n",
                "let r = c 9\n",
                "println \"${r}\"\n",
            ),
            "polymorphic",
        )),
        "9\n",
    ),
];

/// Extract every `define`d function body from one module's IR text, keyed by
/// the function's final symbol name.
#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::Path;

    use inkwell::context::Context;

    use crate::{LoweredModule, Lowerer, NameResolver, ProgramLoader, TypeChecker, TypedModule};

    use super::{CorpusProgram, CorpusSource, codegen_corpus};

    fn workspace_root() -> &'static Path {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("compiler crate should have a workspace parent")
    }

    /// Freeze CLI inputs for the emission IR identity gate.
    #[doc(hidden)]
    fn dump_corpus(destination: &Path) {
        fn copy_sources(source: &Path, destination: &Path) {
            std::fs::create_dir_all(destination).unwrap();
            for entry in std::fs::read_dir(source).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                let target = destination.join(entry.file_name());
                if path.is_dir() {
                    copy_sources(&path, &target);
                } else if path.extension().is_some_and(|extension| extension == "sta") {
                    std::fs::copy(path, target).unwrap();
                }
            }
        }

        // One JSON line per program: its directory name, whether it must run,
        // and the workspace path of a file entry (`null` for inline sources).
        let mut manifest = String::new();
        for program in codegen_corpus() {
            let directory = destination.join(program.name);
            std::fs::create_dir_all(&directory).unwrap();
            let file = match program.source {
                CorpusSource::Inline(source) => {
                    std::fs::write(directory.join("main.sta"), source).unwrap();
                    "null".to_owned()
                }
                CorpusSource::File(path) => {
                    let source = workspace_root().join(path);
                    copy_sources(source.parent().unwrap(), &directory);
                    std::fs::copy(source, directory.join("main.sta")).unwrap();
                    format!("{path:?}")
                }
            };
            manifest.push_str(&format!(
                "{{\"name\":{:?},\"runnable\":{},\"file\":{file}}}\n",
                program.name,
                program.expectation == super::CorpusExpectation::MustRun,
            ));
        }
        std::fs::write(destination.join("manifest.jsonl"), manifest).unwrap();
        eprintln!("dumped {} corpus programs", codegen_corpus().len());
    }

    #[test]
    #[ignore = "set STAPLE_CORPUS_DUMP to the destination directory"]
    fn dump_corpus_sources() {
        let destination = std::path::PathBuf::from(
            std::env::var_os("STAPLE_CORPUS_DUMP").expect("set STAPLE_CORPUS_DUMP"),
        );
        dump_corpus(&destination);
    }

    /// The program source and the directory its `use` paths resolve against:
    /// a file entry resolves relative to its own directory (so a directory of
    /// side modules works), an inline entry against the workspace root.
    fn program_source(program: &CorpusProgram) -> (String, std::path::PathBuf) {
        match program.source {
            CorpusSource::Inline(source) => (source.to_owned(), workspace_root().to_path_buf()),
            CorpusSource::File(path) => {
                let full = workspace_root().join(path);
                let source = std::fs::read_to_string(&full)
                    .unwrap_or_else(|error| panic!("`{path}` should read: {error}"));
                let root = full
                    .parent()
                    .expect("a corpus file has a parent directory")
                    .to_path_buf();
                (source, root)
            }
        }
    }

    fn check(source: &str, root: &Path) -> TypedModule {
        let program = ProgramLoader::new()
            .with_standard_library_root(workspace_root().join("stdlib"))
            .load_source(source, root)
            .unwrap_or_else(|diagnostics| panic!("source should load: {diagnostics:?}\n{source}"));
        let resolved = NameResolver::new()
            .resolve_program(program)
            .unwrap_or_else(|diagnostics| {
                panic!("source should resolve: {diagnostics:?}\n{source}")
            });
        TypeChecker::new()
            .check(resolved)
            .unwrap_or_else(|diagnostics| {
                panic!("source should type check: {diagnostics:?}\n{source}")
            })
    }

    fn lower(source: &str, root: &Path) -> LoweredModule {
        Lowerer::new()
            .lower(&check(source, root))
            .unwrap_or_else(|diagnostics| panic!("source should lower: {diagnostics:?}\n{source}"))
    }

    /// Runs every corpus check on one program. Checking a program costs more
    /// than any one of the corpus checks, so they share its checked module
    /// instead of each sweeping the corpus. Returns the default lowering.
    fn check_corpus_program(program: &CorpusProgram) -> LoweredModule {
        let (source, root) = program_source(program);
        let checked = check(&source, &root);
        let lowered = Lowerer::new()
            .lower(&checked)
            .unwrap_or_else(|diagnostics| {
                panic!("`{}` should lower: {diagnostics:?}", program.name)
            });
        check_default_lowering(program, &lowered);
        check_differential_lowering(program, &checked);
        lowered
    }

    /// Strictly emits the program and checks its catalog definitions, focus
    /// instances, distinct generic artifacts and descriptor layouts.
    fn check_default_lowering(program: &CorpusProgram, lowered: &LoweredModule) {
        let context = Context::create();
        let emitted =
            crate::codegen::lowered_emissions(&context, lowered).unwrap_or_else(|diagnostics| {
                panic!(
                    "strict lowered emission should succeed for `{}`: {diagnostics:?}",
                    program.name
                )
            });
        assert!(
            !emitted.defined_functions.is_empty(),
            "`{}` must define functions",
            program.name
        );
        if program.generic_artifacts.is_some() {
            assert_distinct_d5_artifacts(program, lowered);
        }
        crate::lower::census::assert_catalog_census(program.name, lowered, &emitted);
        assert_focus_emissions(program, lowered, &emitted.defined_functions);
        crate::lower::census::assert_entry_block_allocas(program.name, &emitted);
        let layouts = crate::codegen::layout::tests::check_descriptor_layouts(
            program.name,
            lowered,
            &mut |_, _| {},
        );
        assert!(layouts > 0, "`{}` has no layouts to check", program.name);
    }

    /// The hidden differential option must lower and strictly emit every
    /// corpus program. Unsupported dynamic constructs fall back to
    /// monomorphization through the transitive support analysis, so an
    /// emission failure means the analysis and the dynamic emitter disagree.
    /// No template may be rejected for an in-scope reason.
    fn check_differential_lowering(program: &CorpusProgram, checked: &TypedModule) {
        let lowered = Lowerer::new()
            .with_dictionary_pass_generic_calls(true)
            .lower(checked)
            .unwrap_or_else(|diagnostics| {
                panic!(
                    "`{}` did not lower differentially: {diagnostics:?}",
                    program.name
                )
            });
        let context = Context::create();
        if let Err(diagnostics) = crate::codegen::lowered_emissions(&context, &lowered) {
            panic!(
                "`{}` did not emit differentially: {diagnostics:?}",
                program.name
            );
        }
        let rejected = crate::lower::in_scope_rejections(&lowered);
        assert!(
            rejected.is_empty(),
            "`{}` has in-scope rejections: {rejected:?}",
            program.name
        );
    }

    /// The corpus is split into this many tests, so they run in parallel.
    const SHARDS: usize = 8;

    /// Checks one shard of the corpus. The structural programs have a test of
    /// their own.
    fn check_corpus_shard(shard: usize) {
        codegen_corpus()
            .iter()
            .filter(|program| program.topic != "structural")
            .skip(shard)
            .step_by(SHARDS)
            .for_each(|program| {
                check_corpus_program(program);
            });
    }

    macro_rules! corpus_shards {
        ($($name:ident: $shard:expr,)*) => {
            $(#[test]
            fn $name() {
                check_corpus_shard($shard);
            })*

            #[test]
            fn corpus_shards_cover_the_corpus() {
                assert_eq!([$($shard),*], std::array::from_fn::<_, SHARDS, _>(|shard| shard));
            }
        };
    }

    corpus_shards! {
        corpus_shard_0: 0,
        corpus_shard_1: 1,
        corpus_shard_2: 2,
        corpus_shard_3: 3,
        corpus_shard_4: 4,
        corpus_shard_5: 5,
        corpus_shard_6: 6,
        corpus_shard_7: 7,
    }

    #[test]
    fn catalog_census_reports_legalized_signatures() {
        // `List.of (0u8 ^ N)` takes N identical byte parameters. From 16 on,
        // aggregate legalization packs them behind one pointer, and the
        // catalog must report that signature, not the pre-legalization one.
        for count in [15, 16, 32] {
            let source = format!(
                "use std.list.List\nuse std.io.(IO, println)\n\
                 def main = () =>{{IO}} () :: {{\n\
                 \x20   let bytes: List<U8> = List.of (0u8 ^ {count})\n\
                 \x20   println \"${{List.length bytes}}\"\n\
                 }}\n"
            );
            let lowered = lower(&source, workspace_root());
            let context = inkwell::context::Context::create();
            let emitted = crate::codegen::lowered_emissions(&context, &lowered)
                .unwrap_or_else(|diagnostics| panic!("emission: {diagnostics:?}\n{source}"));
            crate::lower::census::assert_catalog_census("legalized signatures", &lowered, &emitted);
        }
    }

    /// Every runnable entry pins stdout and, for a trap, the missing exit
    /// status. These expectations detect changes in observable behavior.
    #[test]
    fn runnable_corpus_programs_pin_their_output() {
        for program in codegen_corpus() {
            if matches!(program.expectation, super::CorpusExpectation::MustRun) {
                assert!(
                    program.expected_stdout.is_some(),
                    "runnable corpus entry `{}` does not pin its output",
                    program.name
                );
            }
        }
    }

    /// Checks the structural programs, which together must reach every kind
    /// of structural method and body.
    #[test]
    fn structural_corpus_covers_every_form() {
        let mut structural_kinds = HashSet::new();
        let mut structural_bodies = HashSet::new();
        for program in codegen_corpus()
            .iter()
            .filter(|program| program.topic == "structural")
        {
            let lowered = check_corpus_program(program);
            for (_, artifact) in lowered.program().artifacts() {
                if let Some(crate::LoweredArtifactPlan::StructuralMethod(plan)) = &artifact.plan {
                    structural_kinds.insert(plan.structural);
                    use crate::StructuralBody;
                    structural_bodies.insert(match &plan.body {
                        StructuralBody::ProductEquality { .. } => "ProductEquality",
                        StructuralBody::SumEquality { .. } => "SumEquality",
                        StructuralBody::ProductHash { .. } => "ProductHash",
                        StructuralBody::SumHash { .. } => "SumHash",
                        StructuralBody::SumLift { .. } => "SumLift",
                        StructuralBody::ProductDefault { .. } => "ProductDefault",
                        StructuralBody::ProductDebug { .. } => "ProductDebug",
                        StructuralBody::SumDebug { .. } => "SumDebug",
                        StructuralBody::IndexSwitch { .. } => "IndexSwitch",
                        StructuralBody::IndexLoad { .. } => "IndexLoad",
                        StructuralBody::MutateReplace { .. } => "MutateReplace",
                        StructuralBody::DerefIndexLoad { .. } => "DerefIndexLoad",
                        StructuralBody::DerefDelegate { .. } => "DerefDelegate",
                        StructuralBody::IntoIterator { .. } => "IntoIterator",
                        StructuralBody::Next { .. } => "Next",
                        StructuralBody::Unexpanded => {
                            panic!("closed structural plan is unexpanded")
                        }
                    });
                }
            }
        }

        use crate::StructuralTraitMethod;
        for kind in [
            StructuralTraitMethod::Debug,
            StructuralTraitMethod::Index,
            StructuralTraitMethod::MutateIndex,
            StructuralTraitMethod::DerefIndex,
            StructuralTraitMethod::DerefMutateIndex,
            StructuralTraitMethod::IntoIterator,
            StructuralTraitMethod::Iterator,
        ] {
            assert!(
                structural_kinds.contains(&kind),
                "structural corpus misses {kind:?}"
            );
        }
        for body in [
            "ProductDebug",
            "SumDebug",
            "IndexSwitch",
            "IndexLoad",
            "MutateReplace",
            "DerefIndexLoad",
            "DerefDelegate",
            "IntoIterator",
            "Next",
        ] {
            assert!(
                structural_bodies.contains(body),
                "structural corpus misses {body}"
            );
        }
    }

    /// The catalog census rejects an unplanned function, a
    /// missing catalog function, and a mistyped declaration.
    #[test]
    fn catalog_census_rejects_corrupted_emissions() {
        use crate::lower::census::assert_catalog_census;
        let lowered = lower(
            "def twice: I32 -> I32 = value => value + value\nlet answer = twice 21\n",
            workspace_root(),
        );
        let context = Context::create();
        let emitted = crate::codegen::lowered_emissions(&context, &lowered).expect("strict");
        assert_catalog_census("clean", &lowered, &emitted);
        let name = lowered
            .program()
            .instances()
            .find_map(|(id, instance)| {
                (instance.body.is_some())
                    .then(|| lowered.program().planned_name(id).map(str::to_owned))
                    .flatten()
                    .filter(|name| emitted.defined_functions.contains(name))
            })
            .expect("a defined instance");
        let corrupt = |mutate: &dyn Fn(&mut crate::codegen::LoweredEmissions)| {
            let mut copy = emitted.clone();
            mutate(&mut copy);
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                assert_catalog_census("corrupt", &lowered, &copy)
            }))
            .expect_err("a corrupted module must fail the census")
        };
        let message = |payload: Box<dyn std::any::Any + Send>| {
            payload
                .downcast_ref::<String>()
                .cloned()
                .unwrap_or_default()
        };
        assert!(
            message(corrupt(&|copy| {
                copy.defined_functions.insert("unplanned".to_owned());
            }))
            .contains("no catalog entry plans")
        );
        assert!(
            message(corrupt(&|copy| {
                copy.defined_functions.remove(&name);
            }))
            .contains("neither defined nor explained")
        );
        assert!(
            message(corrupt(&|copy| {
                copy.function_types
                    .insert(name.clone(), "void ()".to_owned());
            }))
            .contains("catalog signature")
        );
    }

    /// Every instance of an entry's `emits` templates is
    /// defined with its planned catalog name. A template must exist in the module
    /// catalog and have at least one materialized instance.
    fn assert_focus_emissions(
        program: &CorpusProgram,
        lowered: &LoweredModule,
        defined: &HashSet<String>,
    ) {
        if program.emits.is_empty() {
            return;
        }
        let view = lowered.program();
        for template in program.emits {
            assert!(
                view.functions()
                    .any(|(_, function)| function.name == *template),
                "`{}` lists focus template `{template}`, which is not in the module catalog",
                program.name
            );
        }
        let mut matched = 0;
        for (id, instance) in view.instances() {
            let Some(function) = view.function(instance.template) else {
                continue;
            };
            if !program.emits.contains(&function.name.as_str()) || instance.body.is_none() {
                continue;
            }
            matched += 1;
            let name = view
                .planned_name(id)
                .expect("a materialized instance has a planned name");
            assert!(
                defined.contains(name),
                "`{}`: focus instance `{name}` ({}) was not defined",
                program.name,
                function.name
            );
        }
        assert!(
            matched > 0,
            "`{}` lists focus templates but the module has no materialized instance of them",
            program.name
        );
    }

    /// One generic fixture instantiates its pair or runner twice,
    /// with distinct owners, so the emitted module proves the second
    /// instantiation did not reuse the first artifact.
    fn assert_distinct_d5_artifacts(program: &CorpusProgram, lowered: &LoweredModule) {
        use crate::{LoweredArtifactPlan, ReactiveRunnerBody};
        let family = program
            .generic_artifacts
            .expect("a MustRun fixture names its generic family");
        let mut owners = Vec::new();
        for (_, artifact) in lowered.program().artifacts() {
            match (family, artifact.plan.as_ref()) {
                (
                    super::CorpusGenericArtifacts::CoroutinePairs,
                    Some(LoweredArtifactPlan::CoroutineCodes(plan)),
                ) => owners.push(format!("{:?}", plan.body)),
                (
                    super::CorpusGenericArtifacts::ReactionRunners,
                    Some(LoweredArtifactPlan::ReactionRunner(plan)),
                ) if matches!(plan.body, ReactiveRunnerBody::Reaction { .. }) => {
                    owners.push(format!("{:?}", plan.owner));
                }
                (
                    super::CorpusGenericArtifacts::UntilRunners,
                    Some(LoweredArtifactPlan::UntilRunner(plan)),
                ) if matches!(plan.body, ReactiveRunnerBody::Until { .. }) => {
                    owners.push(format!("{:?}", plan.owner));
                }
                (
                    super::CorpusGenericArtifacts::DerivedRunners,
                    Some(LoweredArtifactPlan::DerivedRunner(plan)),
                ) if matches!(plan.body, ReactiveRunnerBody::Derived { .. }) => {
                    owners.push(format!("{:?}", plan.owner));
                }
                _ => {}
            }
        }
        assert_eq!(
            owners.len(),
            2,
            "`{}`: the generic fixture emits two artifacts, got {owners:?}",
            program.name
        );
        assert_ne!(
            owners[0], owners[1],
            "`{}`: the two generic artifacts have distinct owners",
            program.name
        );
    }
}
