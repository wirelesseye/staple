//! Runs programs that force collections while `Unique` payloads are live,
//! raw, or part of a cycle through managed references.

mod common;

// Test binaries compile the standard library many times over; mimalloc keeps
// the compiler's small allocations from dominating the suite.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use inkwell::context::Context;
use staple_compiler::{
    CodeGenerator, LoweredModule, Lowerer, NameResolver, ProgramLoader, TypeChecker,
};
use std::{
    path::Path,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

fn lower(source: &str, dynamic: bool) -> LoweredModule {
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
    Lowerer::new()
        .with_dictionary_pass_generic_calls(dynamic)
        .lower(&typed)
        .unwrap_or_else(|errors| panic!("lower: {errors:?}"))
}

/// Builds and runs a program, returning its standard output.
#[cfg(unix)]
fn run(source: &str) -> String {
    run_mode(source, false)
}

#[cfg(unix)]
fn run_mode(source: &str, dynamic: bool) -> String {
    let lowered = lower(source, dynamic);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base =
        std::env::temp_dir().join(format!("staple-unique-gc-{}-{nonce}", std::process::id()));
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

/// Allocates well past the 1 MiB collection threshold.
const CHURN: &str = concat!(
    "def churn = () => () :: {\n",
    "    for index in (0 .. 200000) {\n",
    "        let garbage = Shared (index, index, index, index)\n",
    "        ()\n",
    "    }\n",
    "}\n",
);

#[cfg(unix)]
#[test]
fn collects_unique_payloads_in_cycles_through_managed_references() {
    // Shared Holder -> Unique Payload -> Shared (Option (Shared Holder)) -> Shared Holder.
    let source = format!(
        "{}{}",
        concat!(
            "use std.shared.(Shared)\n",
            "use std.unique.(Unique)\n",
            "use std.cinterop.*\n",
            "use std.ptr.*\n",
            "extern \"c\" {\n",
            "    printf: (RawPtr<CChar>, ...) -> I32\n",
            "}\n",
            "type Holder wrap Unique<Payload>\n",
            "type Payload wrap (tag: I32, back: Shared<Option<Shared<Holder>>>)\n",
            "impl Drop Payload {\n",
            "    cleanup = Payload (tag, back) => {\n",
            "        printf (c_string \"dropped %d\\n\", tag)\n",
            "        ()\n",
            "    }\n",
            "}\n",
            "def make_cycle = tag: I32 => () :: {\n",
            "    let empty: Option<Shared<Holder>> = None\n",
            "    let mut back: Shared<Option<Shared<Holder>>> = Shared empty\n",
            "    let holder = Shared (Holder (Unique (Payload (tag: tag, back: back))))\n",
            "    let previous = Shared.replace (back, Some holder)\n",
            "    ()\n",
            "}\n",
            "def make_cycles = () => () :: {\n",
            "    for index in (0 .. 100) { make_cycle index }\n",
            "}\n",
        ),
        CHURN,
    ) + concat!("make_cycles ()\n", "churn ()\n", "churn ()\n");
    for dynamic in [false, true] {
        assert_each_payload_dropped_once(&run_mode(&source, dynamic), 100, dynamic);
    }
}

/// Checks `dropped <tag>` lines: no payload is dropped twice, and at least 90
/// of `count` are collected. A conservative stack scan may retain a stray
/// object, so requiring every one would be flaky, but a payload that is its
/// own root retains all of them.
#[cfg(unix)]
fn assert_each_payload_dropped_once(output: &str, count: usize, dynamic: bool) {
    let mut seen = std::collections::HashSet::new();
    for tag in output
        .lines()
        .filter_map(|line| line.strip_prefix("dropped "))
    {
        assert!(
            seen.insert(tag),
            "payload {tag} was dropped twice (dynamic={dynamic})"
        );
    }
    assert!(
        seen.len() >= count - count / 10 && seen.len() <= count,
        "{} of {count} payloads were collected (dynamic={dynamic})",
        seen.len()
    );
}

#[cfg(unix)]
#[test]
fn drops_unique_payloads_newer_than_their_managed_owner_once() {
    // The Unique is allocated after the Shared that owns it, so collection
    // reaches the Unique's allocation before the owner's finalizer.
    let source = format!(
        "{}{}",
        concat!(
            "use std.shared.(Shared)\n",
            "use std.unique.(Unique)\n",
            "use std.cinterop.*\n",
            "use std.ptr.*\n",
            "extern \"c\" {\n",
            "    printf: (RawPtr<CChar>, ...) -> I32\n",
            "}\n",
            "type Payload wrap I32\n",
            "impl Drop Payload {\n",
            "    cleanup = Payload tag => {\n",
            "        printf (c_string \"dropped %d\\n\", tag)\n",
            "        ()\n",
            "    }\n",
            "}\n",
            "def make_owner = tag: I32 => () :: {\n",
            "    let empty: Option<Unique<Payload>> = None\n",
            "    let mut owner: Shared<Option<Unique<Payload>>> = Shared empty\n",
            "    let previous = Shared.replace (owner, Some (Unique (Payload tag)))\n",
            "    ()\n",
            "}\n",
            "def make_owners = () => () :: {\n",
            "    for index in (0 .. 100) { make_owner index }\n",
            "}\n",
        ),
        CHURN,
    ) + concat!("make_owners ()\n", "churn ()\n", "churn ()\n");
    for dynamic in [false, true] {
        assert_each_payload_dropped_once(&run_mode(&source, dynamic), 100, dynamic);
    }
}

#[cfg(unix)]
#[test]
fn unique_payloads_survive_collections_while_owned_or_raw() {
    let source = format!(
        "{}{}",
        concat!(
            "use std.cinterop.*\n",
            "use std.ptr.*\n",
            "extern \"c\" {\n",
            "    printf: (RawPtr<CChar>, ...) -> I32\n",
            "}\n",
        ),
        CHURN,
    ) + concat!(
        "use std.shared.(Shared)\n",
        "use std.unique.(Unique)\n",
        "def check = () => () :: {\n",
        "    let first_pair: (Shared<I32>, Shared<I32>) = (Shared 41, Shared 1)\n",
        "    let second_pair: (Shared<I32>, Shared<I32>) = (Shared 40, Shared 2)\n",
        "    let owned: Unique<(Shared<I32>, Shared<I32>)> = Unique first_pair\n",
        "    let lent: Unique<(Shared<I32>, Shared<I32>)> = Unique second_pair\n",
        "    let raw = Unique.unsafe_into_raw lent\n",
        "    churn ()\n",
        "    let restored: Unique<(Shared<I32>, Shared<I32>)> = Unique.unsafe_from_raw raw\n",
        "    churn ()\n",
        "    let (first_handle, second_handle) = owned.*\n",
        "    let first = Shared.get first_handle\n",
        "    let second = Shared.get second_handle\n",
        "    let (third_handle, fourth_handle) = restored.*\n",
        "    let third = Shared.get third_handle\n",
        "    let fourth = Shared.get fourth_handle\n",
        "    printf (c_string \"%d %d\\n\", first + second, third + fourth)\n",
        "    ()\n",
        "}\n",
        "check ()\n",
    );
    assert_eq!(run(&source), "42 42\n");
}

#[cfg(unix)]
#[test]
fn collects_list_storage_in_cycles_through_managed_references() {
    // Shared Holder -> List Payload storage -> Shared (Option closure) -> closure
    // environment -> Shared Holder. A closure closes the cycle because a type
    // cannot recurse through `List`.
    let source = format!(
        "{}{}",
        concat!(
            "use std.shared.(Shared)\n",
            "use std.cinterop.*\n",
            "use std.ptr.*\n",
            "extern \"c\" {\n",
            "    printf: (RawPtr<CChar>, ...) -> I32\n",
            "}\n",
            "type Payload wrap (tag: I32, back: Shared<Option<() -> I32>>)\n",
            "type Holder wrap (items: List<Payload>)\n",
            "impl Drop Payload {\n",
            "    cleanup = Payload (tag, back) => {\n",
            "        printf (c_string \"dropped %d\\n\", tag)\n",
            "        ()\n",
            "    }\n",
            "}\n",
            "def make_cycle = tag: I32 => () :: {\n",
            "    let empty: Option<() -> I32> = None\n",
            "    let mut back: Shared<Option<() -> I32>> = Shared empty\n",
            "    let mut items: List<Payload> = List.new ()\n",
            "    List.push items (Payload (tag: tag, back: back))\n",
            "    let holder: Shared<Holder> = Shared (Holder (items: items))\n",
            "    let closure: () -> I32 = () => { let kept = holder; tag }\n",
            "    let previous = Shared.replace (back, Some closure)\n",
            "    ()\n",
            "}\n",
            "def make_cycles = () => () :: {\n",
            "    for index in (0 .. 100) { make_cycle index }\n",
            "}\n",
        ),
        CHURN,
    ) + concat!("make_cycles ()\n", "churn ()\n", "churn ()\n");
    assert_each_payload_dropped_once(&run(&source), 100, false);
}

/// Declares a `Tag` whose drop prints its identifier.
const TAG: &str = concat!(
    "use std.cinterop.*\n",
    "use std.shared.(Shared)\n",
    "use std.ptr.*\n",
    "use std.buffer.Buffer\n",
    "use std.shared_buffer.SharedBuffer\n",
    "extern \"c\" {\n",
    "    printf: (RawPtr<CChar>, ...) -> I32\n",
    "}\n",
    "type Tag wrap I32\n",
    "impl ! Copy Tag {}\n",
    "impl Drop Tag {\n",
    "    cleanup = Tag id => {\n",
    "        printf (c_string \"dropped %d\\n\", id)\n",
    "        ()\n",
    "    }\n",
    "}\n",
);

#[cfg(unix)]
#[test]
fn buffer_from_array_owns_and_drops_non_copy_elements_once() {
    let source = format!(
        "{TAG}{}",
        concat!(
            "def scoped = () => () :: {\n",
            "    let buffer: Buffer<Tag> = Buffer.from_array (Tag 1, Tag 2, Tag 3)\n",
            "    printf (c_string \"length %d capacity %d\\n\", Buffer.length buffer, Buffer.capacity buffer)\n",
            "    ()\n",
            "}\n",
            "scoped ()\n",
            "printf (c_string \"done\\n\")\n",
        ),
    );
    let output = run(&source);
    assert_eq!(
        output,
        "length 3 capacity 3\ndropped 1\ndropped 2\ndropped 3\ndone\n"
    );
}

#[cfg(unix)]
#[test]
fn shared_buffer_set_returns_the_old_value_and_rejects_out_of_bounds() {
    let source = format!(
        "{TAG}{}",
        concat!(
            "def run = () => () :: {\n",
            "    let mut buffer: SharedBuffer<Tag> = SharedBuffer.from_array (Tag 1, Tag 2)\n",
            "    match SharedBuffer.set buffer 0 (Tag 10) {\n",
            "        Some _ => printf (c_string \"replaced\\n\"),\n",
            "        None() => printf (c_string \"missing\\n\"),\n",
            "    }\n",
            "    match SharedBuffer.set buffer 2 (Tag 20) {\n",
            "        Some _ => printf (c_string \"replaced\\n\"),\n",
            "        None() => printf (c_string \"out of bounds\\n\"),\n",
            "    }\n",
            "    printf (c_string \"length %d\\n\", SharedBuffer.length buffer)\n",
            "    ()\n",
            "}\n",
            "run ()\n",
        ),
    );
    let output = run(&source);
    // The returned old element and the rejected value are each dropped
    // immediately; the buffer's remaining elements wait for collection.
    assert_eq!(
        output,
        "dropped 1\nreplaced\ndropped 20\nout of bounds\nlength 2\n"
    );
}

#[cfg(unix)]
#[test]
fn shared_buffer_get_and_set_share_writes_between_handles() {
    let source = concat!(
        "use std.cinterop.*\n",
        "use std.ptr.*\n",
        "use std.shared_buffer.SharedBuffer\n",
        "extern \"c\" {\n",
        "    printf: (RawPtr<CChar>, ...) -> I32\n",
        "}\n",
        "def run = () => () :: {\n",
        "    let mut first: SharedBuffer<I32> = SharedBuffer.from_array (10, 20, 30)\n",
        "    let second = first\n",
        "    match SharedBuffer.get first 1 {\n",
        "        Some value => printf (c_string \"get %d\\n\", value),\n",
        "        None() => printf (c_string \"get missing\\n\"),\n",
        "    }\n",
        "    match SharedBuffer.get first 3 {\n",
        "        Some value => printf (c_string \"get %d\\n\", value),\n",
        "        None() => printf (c_string \"get out of bounds\\n\"),\n",
        "    }\n",
        "    match SharedBuffer.set first 1 21 {\n",
        "        Some old => printf (c_string \"set %d\\n\", old),\n",
        "        None() => printf (c_string \"set missing\\n\"),\n",
        "    }\n",
        "    match SharedBuffer.set first 3 99 {\n",
        "        Some _ => printf (c_string \"set\\n\"),\n",
        "        None() => printf (c_string \"set out of bounds\\n\"),\n",
        "    }\n",
        "    let overwritten: I32 = SharedBuffer.set_unchecked first 0 11\n",
        "    printf (c_string \"unchecked old %d\\n\", overwritten)\n",
        "    first[2] = 31\n",
        "    printf (c_string \"seen %d %d %d\\n\", second[0], second[1], second[2])\n",
        "    ()\n",
        "}\n",
        "run ()\n",
    );
    assert_eq!(
        run(source),
        "get 20\nget out of bounds\nset 20\nset out of bounds\nunchecked old 10\nseen 11 21 31\n"
    );
}

#[cfg(unix)]
#[test]
fn shared_buffer_from_array_collects_non_copy_elements() {
    let source = format!(
        "{TAG}{}{}",
        concat!(
            "def make = tag: I32 => () :: {\n",
            "    let buffer: SharedBuffer<Tag> = SharedBuffer.from_array (Tag tag, Tag (tag + 1000))\n",
            "    ()\n",
            "}\n",
            "def make_all = () => () :: {\n",
            "    for index in (0 .. 100) { make index }\n",
            "}\n",
        ),
        CHURN,
    ) + concat!("make_all ()\n", "churn ()\n", "churn ()\n");
    let output = run(&source);
    let mut dropped: Vec<&str> = output
        .lines()
        .filter(|line| line.starts_with("dropped "))
        .collect();
    let total = dropped.len();
    dropped.sort_unstable();
    dropped.dedup();
    assert_eq!(
        dropped.len(),
        total,
        "an element was dropped more than once"
    );
    // A conservative stack scan may retain a stray buffer.
    assert!(
        total >= 180,
        "only {total} of 200 shared buffer elements were dropped"
    );
}

/// Allocates many short strings and capturing closures, reusing any freed
/// global storage with different contents.
const REFILL: &str = concat!(
    "def refill = () => () :: {\n",
    "    for index in (0 .. 200000) {\n",
    "        let text = \"zzzz\" + \"zzzz\"\n",
    "        let other = \"yyyy\" + \"yyyy\"\n",
    "        let closure = () => other\n",
    "        ()\n",
    "    }\n",
    "}\n",
);

#[cfg(unix)]
#[test]
fn module_globals_keep_strings_closures_and_arrays_alive() {
    let source = format!(
        "{}{}{}",
        concat!(
            "use std.cinterop.*\n",
            "use std.ptr.*\n",
            "extern \"c\" {\n",
            "    printf: (RawPtr<CChar>, ...) -> I32\n",
            "}\n",
            "def make_reader = text: String => (() -> String) :: () => text\n",
        ),
        CHURN,
        REFILL,
    ) + concat!(
        "use std.shared.(Shared)\n",
        "let text = \"abcd\" + \"efgh\"\n",
        "let mut cell = \"a\"\n",
        "let set_cell = () => { cell = \"ijkl\" + \"mnop\" }\n",
        "let reader = make_reader (\"qrst\" + \"uvwx\")\n",
        "let pair: (Shared<I32> ^ 2) = (Shared 40, Shared 2)\n",
        "set_cell ()\n",
        "churn ()\n",
        "refill ()\n",
        "churn ()\n",
        "refill ()\n",
        "let (first_handle, second_handle) = pair\n",
        "let first = Shared.get first_handle\n",
        "let second = Shared.get second_handle\n",
        "printf (c_string \"%d %d %d %d\\n\",\n",
        "    if (text == \"abcdefgh\") { 1 } else { 0 },\n",
        "    if (cell == \"ijklmnop\") { 1 } else { 0 },\n",
        "    if (reader () == \"qrstuvwx\") { 1 } else { 0 },\n",
        "    first + second)\n",
    );
    assert_eq!(run(&source), "1 1 1 42\n");
}

// One recursive mark frame per cell would need far more than the process's
// stack. The list costs about 40 MiB, so the threshold is at most about 80 MiB
// when it is complete, and the churn crosses that with every cell still live.
// The walk then proves that no cell was freed.
#[cfg(unix)]
#[test]
fn long_linked_lists_survive_collections_without_deep_stack() {
    let source = format!(
        "{}{}",
        concat!(
            "use std.cinterop.*\n",
            "use std.ptr.*\n",
            "use std.shared.(Shared)\n",
            "extern \"c\" {\n",
            "    printf: (RawPtr<CChar>, ...) -> I32\n",
            "}\n",
        ),
        CHURN,
    ) + concat!(
        "type Chain wrap (head: I32, tail: Option<Shared<Chain>>)\n",
        "def next = cell: Option<Shared<Chain>> => Option<Shared<Chain>> :: match cell {\n",
        "    Some link => link.tail,\n",
        "    None => None,\n",
        "}\n",
        "def head = cell: Option<Shared<Chain>> => I32 :: match cell {\n",
        "    Some link => link.head,\n",
        "    None => -1,\n",
        "}\n",
        "def check = () => () :: {\n",
        "    let mut list: Option<Shared<Chain>> = None\n",
        "    let mut index: I32 = 0\n",
        "    while (index < 500000) {\n",
        "        list = Some (Shared (Chain (head: index, tail: list)))\n",
        "        index = index + 1\n",
        "    }\n",
        "    for round in (0 .. 5) { churn () }\n",
        "    let mut cells: I32 = 0\n",
        "    let mut intact: I32 = 0\n",
        "    while (head list >= 0) {\n",
        "        if (head list == 499999 - cells) { intact = intact + 1 }\n",
        "        cells = cells + 1\n",
        "        list = next list\n",
        "    }\n",
        "    printf (c_string \"%d %d\\n\", cells, intact)\n",
        "    ()\n",
        "}\n",
        "check ()\n",
    );
    assert_eq!(run(&source), "500000 500000\n");
}

#[cfg(unix)]
#[test]
fn trees_recursing_through_buffers_drop_every_node_once() {
    let source = concat!(
        "use std.shared.(Shared)\n",
        "use std.buffer.Buffer\n",
        "use std.shared_buffer.SharedBuffer\n",
        "use std.cinterop.*\n",
        "use std.ptr.*\n",
        "extern \"c\" {\n",
        "    printf: (RawPtr<CChar>, ...) -> I32\n",
        "}\n",
        "type Tag wrap I32\n",
        "impl Drop Tag {\n",
        "    cleanup = Tag value => {\n",
        "        printf (c_string \"drop %d\\n\", value)\n",
        "        ()\n",
        "    }\n",
        "}\n",
        "type Owned wrap (tag: Tag, children: Buffer<Owned>)\n",
        "type SharedTree wrap (value: I32, children: SharedBuffer<SharedTree>)\n",
        "def leaf = value: I32 => Owned :: Owned (tag: Tag value, children: Buffer.with_capacity 0)\n",
        "def shared_total = tree: SharedTree => I32 :: {\n",
        "    let SharedTree (value, children) = tree\n",
        "    let mut sum = value\n",
        "    let mut index: USize = 0\n",
        "    while (index < SharedBuffer.length children) {\n",
        "        let child_total = match SharedBuffer.get_shared_unchecked children index { child: SharedTree => shared_total child }\n",
        "        sum = sum + child_total\n",
        "        index = index + 1\n",
        "    }\n",
        "    sum\n",
        "}\n",
        "def run = () => () :: {\n",
        "    let mut middle: Buffer<Owned> = Buffer.with_capacity 2\n",
        "    Buffer.push middle (leaf 3)\n",
        "    Buffer.push middle (leaf 4)\n",
        "    let mut top: Buffer<Owned> = Buffer.with_capacity 2\n",
        "    Buffer.push top (leaf 2)\n",
        "    Buffer.push top (Owned (tag: Tag 5, children: middle))\n",
        "    let root = Owned (tag: Tag 1, children: top)\n",
        "    let empty: SharedBuffer<SharedTree> = SharedBuffer.from_array ()\n",
        "    let shared = SharedTree (value: 1, children: SharedBuffer.from_array (\n",
        "        SharedTree (value: 2, children: empty),\n",
        "        SharedTree (value: 3, children: empty),\n",
        "    ))\n",
        "    printf (c_string \"total %d\\n\", shared_total shared)\n",
        "    ()\n",
        "}\n",
        "run ()\n",
    );
    let output = run(source);
    let mut drops = output
        .lines()
        .filter_map(|line| line.strip_prefix("drop "))
        .collect::<Vec<_>>();
    drops.sort();
    assert_eq!(drops, ["1", "2", "3", "4", "5"], "{output}");
    assert!(output.contains("total 6\n"), "{output}");
}

#[cfg(unix)]
#[test]
fn trees_recursing_through_lists_drop_every_node_once() {
    let source = concat!(
        "use std.list.List\n",
        "use std.cinterop.*\n",
        "use std.ptr.*\n",
        "extern \"c\" {\n",
        "    printf: (RawPtr<CChar>, ...) -> I32\n",
        "}\n",
        "type Tag wrap I32\n",
        "impl Drop Tag {\n",
        "    cleanup = Tag value => {\n",
        "        printf (c_string \"drop %d\\n\", value)\n",
        "        ()\n",
        "    }\n",
        "}\n",
        "type Node wrap (tag: Tag, children: List<Node>)\n",
        "def leaf = value: I32 => Node :: Node (tag: Tag value, children: List.new ())\n",
        "def run = () => () :: {\n",
        "    let mut middle: List<Node> = List.new ()\n",
        "    List.push middle (leaf 3)\n",
        "    List.push middle (leaf 4)\n",
        "    let mut top: List<Node> = List.new ()\n",
        "    List.push top (leaf 2)\n",
        "    List.push top (Node (tag: Tag 5, children: middle))\n",
        "    let root = Node (tag: Tag 1, children: top)\n",
        "    ()\n",
        "}\n",
        "run ()\n",
    );
    let output = run(source);
    let mut drops = output
        .lines()
        .filter_map(|line| line.strip_prefix("drop "))
        .collect::<Vec<_>>();
    drops.sort();
    assert_eq!(drops, ["1", "2", "3", "4", "5"], "{output}");
}

#[cfg(unix)]
#[test]
fn raw_pointer_stores_move_non_copy_values_without_dropping_previous_contents() {
    let source = concat!(
        "use std.unique.(Unique)\n",
        "use std.ptr.*\n",
        "use std.cinterop.*\n",
        "extern \"c\" { printf: (RawPtr<CChar>, ...) -> I32 }\n",
        "type Tag wrap I32\n",
        "impl Drop Tag { cleanup = Tag id => { printf (c_string \"drop %d\\n\", id); () } }\n",
        "def write: <T where Sized T> (RawMutPtr<T>; move T) -> () = <T where Sized T> (pointer; move value) => RawMutPtr.store pointer value\n",
        "def scoped = () => () :: {\n",
        "  let pointer = Unique.unsafe_into_raw (Unique (Tag 1))\n",
        "  let value = Tag 2\n",
        "  RawMutPtr.store pointer value\n",
        "  printf (c_string \"stored\\n\")\n",
        "  drop (Unique.unsafe_from_raw pointer)\n",
        "  let pointer = Unique.unsafe_into_raw (Unique (Tag 3))\n",
        "  let stored_write = write\n",
        "  stored_write pointer (Tag 4)\n",
        "  drop (Unique.unsafe_from_raw pointer)\n",
        "  let pointer = Unique.unsafe_into_raw (Unique (Tag 5))\n",
        "  (if True { RawMutPtr.store } else { RawMutPtr.store }) pointer (Tag 6)\n",
        "  drop (Unique.unsafe_from_raw pointer)\n",
        "  ()\n",
        "}\n",
        "scoped ()\n",
    );
    // The overwritten tags intentionally receive no cleanup. Each incoming
    // value drops once, only after ownership of its storage is reconstructed.
    assert_eq!(run(source), "stored\ndrop 2\ndrop 4\ndrop 6\n");
}

#[cfg(unix)]
#[test]
fn list_and_buffer_equality_preserves_owned_elements() {
    let source = r#"
use std.buffer.Buffer
use std.list.List
use std.cmp.Eq
use std.cinterop.*
use std.ptr.RawPtr
extern "c" { printf: (RawPtr<CChar>, ...) -> I32 }

type Tag wrap I32
impl !Copy Tag {}
impl Eq Tag { eq = (Tag left; Tag right) => left == right }
impl Drop Tag {
    cleanup = Tag value => {
        printf (c_string "drop %d\n", value)
        ()
    }
}

def main = () => I32 :: {
    let mut a: Buffer<Tag> = Buffer.with_capacity 5
    Buffer.push a (Tag 1)
    Buffer.push a (Tag 2)
    let b = Buffer.from_array (Tag 1, Tag 2)
    let c = Buffer.from_array (Tag 2, Tag 1)
    let d = Buffer.from_array (Tag 1)
    let empty: Buffer<Tag> = Buffer.with_capacity 0
    let spare: Buffer<Tag> = Buffer.with_capacity 3
    if (!(a == b) || a == c || a == d || !(a == a) || !(empty == spare)) { 1 } else {
        let x = List.of (Tag 3, Tag 4)
        let y = List.of (Tag 3, Tag 4)
        let z = List.of (Tag 4, Tag 3)
        let short = List.of (Tag 3)
        let empty_list: List<Tag> = List.new ()
        let spare_list: List<Tag> = List.with_capacity 4
        if (!(x == y) || x == z || x == short || !(x == x) || !(empty_list == spare_list)) { 2 } else { 0 }
    }
}
printf (c_string "result %d\n", main ())
"#;
    for dynamic in [false, true] {
        let output = run_mode(source, dynamic);
        assert!(output.ends_with("result 0\n"), "{output}");
        assert_eq!(output.lines().count(), 15, "{output}");
        for (value, count) in [(1, 4), (2, 3), (3, 4), (4, 3)] {
            assert_eq!(
                output
                    .lines()
                    .filter(|line| *line == format!("drop {value}"))
                    .count(),
                count,
                "{output}"
            );
        }
    }
}
