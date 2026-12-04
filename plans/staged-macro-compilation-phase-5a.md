# Staged macro compilation, Phase 5a: compile-time evaluation

Breakdown of Phase 5a in [`staged-macro-compilation.md`](staged-macro-compilation.md).
Line references are against `docs/staged-macro-plan` at `60ff57a9`
(2026-12-04), the end of Phase 5.

Phase 5 made compiled code the default for macros, but every `const`
initializer is still folded by the interpreter's evaluator. Phase 5a moves
`const` onto the path Umbrella Decision 9 describes:

- the compiler writes an entry whose body is `Lift.lift (e)` for each
  initializer `e`;
- it builds a module's entries into one library and runs them on the macro
  server;
- it writes the returned syntax back as the constant's value.

After this phase the evaluator only instantiates templates. Phase 6 removes
that use and then deletes the interpreter. Until then the interpreter engine
keeps folding with the evaluator, so `--macro-engine=interp` is the
comparison for every `const` this phase moves.

## Rules for the implementor

- **Keep the status section of this file up to date.** Each time you finish a
  task, find a blocker or measure something, update
  [Implementation status](#implementation-status) in the same commit. Mark the
  task done, partly done or blocked, add the commit, and write down what you
  found. Anything that changes the plan goes in [Findings](#findings). When the
  phase ends, update the Phase 5a section of the umbrella plan with a short
  status paragraph, and change Phase 6 where the findings disagree with it.
- Commit everything to `docs/staged-macro-plan`, with no pull requests. A task
  can take several commits, but the tests pass after each one.
- Don't refer to the plan files or phase numbers in the code and
  documentation, except from the plan files themselves.
- Don't run `staple fmt` (see `AGENTS.md`), and don't use its output in tests.
- Each language decision below is a proposal for the user to confirm before it
  is implemented. If the user changes one, update the decision here first.
- Only the compiled engine changes how `const` folds. The interpreter engine
  keeps `eval_expression` and `value_to_expression` exactly as they are, so it
  stays the reference until task 11 has compared every constant.
- A folded constant's new spelling is an expected expansion difference once
  task 11 normalizes it; until then, list the inputs it changes in Findings.
- **Verify in three sizes.** A full tier takes about two hours, and only 39
  inputs have a constant, so most of it re-checks code this phase doesn't
  touch.
  - *While working on a task:* run only the tests the change touches, for
    example `cargo test --release -p staple-compiler --test number_literals`.
    No `verify.sh`.
  - *When a task that changes code is done:* `verify.sh quick --only REGEX`,
    with `REGEX` matching the inputs in `plans/const-baseline/constants.jsonl`
    (regenerate it if the tests' sources changed) plus any input the task
    adds. That runs the tests, the expansion comparison, the closure check
    when the expander or the standard library changed, and the engine
    comparison on the inputs with a constant. Record its results in the
    status table.
  - *`verify.sh full` twice:* when task 4 is done, since that is when the
    compiled path starts folding constants, and when task 11 is done. Task
    11's run is also the close-out run if only documentation changes after
    it. Run it at another task's end only if that task changes code every
    macro build shares (task 8's or task 9's build modes, if they can't be
    kept to constant libraries), and say why in the status table.
  - Tasks that change only documentation or the plan run nothing.
- Work on macOS and Linux, as Phase 5 did.

## What already exists

- **Folding.** `expand_block_item_contents` (`macro_expand.rs:6329`) expands
  the initializer, makes what it calls ready (`ensure_expression_ready`,
  `macro_expand/staged.rs:449`), then:
  - evaluates it (`eval_expression`);
  - gives an untyped float or integer the annotation's type
    (`assign_float_type`, `assign_integer_type`);
  - writes the value back as syntax (`value_to_expression`, `:9593`).
- **What folds today.**
  - Values that fold:
    - integers, typed or untyped;
    - floats, typed or untyped, including non-finite ones;
    - `Char`;
    - `String`;
    - products, named or positional, nested;
    - `Some x` and `None`.
  - `Bool` doesn't fold: `const Flag = 1 < 2` is "a nominal value cannot be
    represented as a compile-time constant". Nor does any other nominal value.
  - How a value is written:
    - A non-negative integer is a decimal literal with the suffix of its type.
    - A negative integer is `0 - (|n| - 1) - 1`. An untyped zero takes the
      annotation as an ascription.
    - A finite untyped float, or one of the annotation's type, is a literal.
    - An untyped non-finite float is `1.0 / 0.0`, `-1.0 / 0.0` or `0.0 / 0.0`.
    - Any other typed float is `__f64_from_bits N` or `__f32_from_bits N`,
      resolved in the float's companion.
- **Range errors.** A typed integer outside its range is "constant value `256`
  does not fit in `U8`", whether it came from a suffix or the annotation.
  Mixing two integer types or two float types while folding is an error.
- **Stages.** `ensure_expression_ready` records a `const` that reaches itself
  but doesn't report it ("is the evaluator's to reject"). The evaluator's step
  budget then rejects unbounded recursion.
- **Contextual types.** `prepare_compile_time_evaluation` (`:3540`) runs the
  interpreter's static check on the written syntax, partly to record the types
  that `const` folding and templates read. Phase 6 removes it with templates;
  this phase only stops `const` folding from reading it.
- **The standard library's constants.** All 42 are in
  `stdlib/std/number/types.sta`, and none calls a function:
  - integer `Min`, `Max` and `Bits` are literals, or `-127 - 1` style for a
    signed minimum;
  - float constants are literals, or `from_bits N` for the ones no finite
    literal spells.
- **Tests that read the folded syntax.** `tests/number_literals.rs`
  (`folded_value`, `:91`) and `tests/integer_operations.rs` assert on the
  expression a constant folds to, and on the range errors' wording.
- **Entries.** `entry_function` (`macro_expand/check_program.rs:797`) writes a
  macro overload's entry: it decodes each parameter from the call's match,
  calls the macro's function and splices the result. Its name is
  `entry#<macro>#<id>` (`entry_function_name`, `:610`). Manifests key a macro
  by `(package, path, macro, overload)`.
- **Builds.**
  - Closure libraries build at `O0` and package libraries at `O1`
    (`macro_build/backend.rs:31`, `:35`).
  - They are cached by fingerprint and pruned by recent use.
  - The language server never builds during analysis. It uses the newest
    library for a stable key, and builds in the background.
- **Effects.** `lower/macro_effects.rs` checks what an entry can reach.
  Decision 7's effect rules apply to compile-time code through it.
- **Layout queries.** `std.alloc` has `__size_of` and `__align_of`, and
  `MemLayout.of`, `array`, `stride`, `alignment` and `extend` built on them
  (`stdlib/std/alloc.sta:23`, `:44`). `std.buffer` uses them to allocate. That
  means every `String` or `List` built at compile time reaches a layout query.
- **Overflow intrinsics.** Codegen already emits `llvm.*.with.overflow` for
  the integer companions' `overflowing_*` members (`codegen/ir.rs:814`). The
  operators `+`, `-` and `*` wrap.
- **Syntax construction.** `std.syntax` has `StringExpr` and `CharExpr`, which
  build literals from compile-time values, and `syntax_from_string`, which
  reads text as syntax. It has no integer or float literal node.

## Decisions for this phase

Each is a proposal for the user to confirm. Where it changes Decision 9, it
says so.

### 1. Only the compiled engine moves

The compiled engine folds through the macro server. `--macro-engine=interp`
keeps the evaluator, unchanged. This makes `compare-engines.py` the check
that the two paths agree. Phase 6 removes the old path with the interpreter.

### 2. `Lift`

```staple
pub trait Lift T {
    /// Writes `value` as the syntax of an expression that evaluates to it.
    lift: T -> Expr
}
```

- `Lift` lives in `std.syntax` and is compile-time only, like the syntax
  types.
- An impl writes the value without its type. The compiler adds the type
  (decision 3).
- The numeric impls write the literal's text and read it as an `Expr` through
  `syntax_from_string`. `std.syntax` gets no integer or float node, so the set
  of syntax node types stays as it is.

### 3. The compiler writes the type, not `Lift`

**This changes Decision 9**, which has `Lift` write the ascription.

- `Lift` can't see whether a type was defaulted. A generic impl such as
  `Option<T>` would also have to spell `T`, which a macro can't do in general.
- Instead, the compiler wraps the lifted expression as `T :: lifted`, where
  `T` is the initializer's type with every defaulted integer or float written
  as `_`:
  - `const P = (1u8, 2)` becomes `(U8, _) :: (1, 2)`;
  - `const N = 5` stays `5`;
  - `const S = "a"` becomes `String :: "a"`.
- A defaulted position keeps taking its type from where the constant is used,
  as today.

### 4. How values are written

Each value is written in the form that reads back as exactly that value:

| Value | Written as |
|---|---|
| Integer, `n >= 0` | Decimal, no suffix (the ascription types it). |
| Integer, `n < 0` | `0 - (abs n - 1) - 1`, as today. |
| Finite float whose shortest decimal reads back to the same bits | That literal. |
| Any other float | `F32.from_bits N` or `F64.from_bits N`, resolved in the float's companion. |
| Defaulted non-finite float | `1.0 / 0.0`, `-1.0 / 0.0` or `0.0 / 0.0`, as today. |
| `Bool` | `True` or `False`. |
| `Char`, `String` | The literal. |
| `Option`, `Result` | `Some x`, `None`, `Ok x`, `Err x`. |
| Products | `(a, b)` or `(x: a, y: b)`. |
| A `wrap`/`from` type or a sum | Its constructor applied to its contents. |

The float row depends on `__f64_to_string` and `__f32_to_string` giving the
shortest text that reads back to the same value. Task 2 checks this. If they
don't, every typed non-integral float uses `from_bits`.

### 5. The first implementations

Implementations of `Lift`:

- every integer type, `USize` and `ISize` included;
- `Bool`, `Char`, `F32`, `F64` and `String`;
- `Option<T>` and `Result<T, E>` where the payloads are `Lift`;
- structural products whose fields are all `Lift`, provided the same way
  structural products get `Eq` today (task 2 finds out how);
- `@derive_lift`, for a `wrap` or `from` type, a sum, or a bodyless
  singleton. Every field must be `Lift`.

The standard library writes its own impls by hand, as it does for its other
derives. `List<T>` and the other collections are out of scope.

### 6. Which types may implement `Lift`

The compiler rejects an `impl Lift` for:

- a type with a `Drop` impl;
- `Unique`, `Shared`, `Gc` or `Buffer`;
- a raw pointer;
- a function type;
- any syntax type.

It also rejects a type that has one of these as a field. The rule is checked
on the impl, wherever it is written. `@derive_lift` only adds the
field-is-`Lift` requirement.

### 7. One entry per `const`, one library per module

- Each `const` with a non-literal initializer (decision 8) gets an entry:
  - It takes no arguments, and its body is `Lift.lift (e)`, or
    `Lift.lift (A :: e)` when the binding has annotation `A`.
  - It is named `const#<name>#<id>`.
  - Its manifest key is `(package, path, const, name)`, which is stable
    across edits, like a macro's key.
- When expansion reaches a module's first non-literal `const`, it builds
  every non-literal `const` of the module whose closure is ready into one
  library. It runs every entry and writes back every result.
- A `const` that reads another unfolded `const` of the same module goes into a
  later library, after that `const` has folded. In the usual case each module
  needs one library.
- These libraries are cached by fingerprint and pruned like closure libraries.

### 8. Literal initializers need no build

An initializer folds in the compiler, with no library, when it is made only
of:

- a literal;
- `-` applied to a literal;
- a float companion's `from_bits` applied to a literal;
- a reference to a `const` that has already folded;
- a product of these;
- integer `+`, `-` and `*` over these.

The arithmetic is checked at the operands' type at each step, exactly as the
trapping build (decision 11) would. This covers all 42 of the standard
library's constants, including the `-127 - 1` minimums, so the standard
library never builds a constant library.

Any other initializer builds. A test runs the fast-path initializers of the
standard library and the corpus through the build too, and compares the
results.

### 9. Stages, cycles and captures

- A `const` is a stage item.
  - Its closure must be ready before its library builds.
  - A macro, or another `const`, whose closure reads it waits until it has
    folded.
- A `const` that its own closure needs is reported as a cycle, with the same
  chain diagnostic macros use. This replaces "rejected" unbounded recursion.
- A `const` whose initializer never finishes is stopped by the server's limits
  (Decision 6), and reported at the `const`.
- An initializer may use items but not the local bindings or parameters
  around it. A block-level `const` that names a local is an error at that
  name.

### 10. Untyped integers compute at `I32`

**This is a breaking change.**

- An initializer with no type from a suffix, an annotation or a typed operand
  computes at the default integer type, `I32`.
- A value outside `I32`'s range is an overflow error (decision 11), even if
  every use would have given it a wider type. Today
  `const Big = 3_000_000_000` folds exactly and fits wherever it is used as an
  `I64`; it now needs `: I64`.
- Task 1 counts how many constants in the corpus this affects.

### 11. Overflow traps in compile-time libraries

- Constant libraries are built in a mode where:
  - integer `+`, `-`, `*` and unary `-` use the `with.overflow` intrinsics
    and trap on overflow;
  - the explicit `wrapping_*` and `overflowing_*` members keep their
    meaning.
- The server reports the trap like a panic, with the operator's location. The
  parent reports it at the `const`, with a note at the operator:
  "arithmetic overflow while computing this constant".
- This replaces "constant value `256` does not fit in `U8`", since the trap
  doesn't know the exact result. The fast path (decision 8) uses the new
  wording too, so the two paths agree.
- Macro libraries keep wrapping arithmetic.

### 12. Layout queries and target width

**This narrows Decision 9**, which rejects any closure that reaches a layout
query. That rule would reject every `String`, because `std.buffer` allocates
through `MemLayout`.

- The error applies to a layout query called from outside the standard
  library: `__size_of`, `__align_of`, or the `MemLayout` functions built on
  them. The standard library's own calls only size host allocations, and
  can't reach the lifted value except as a `USize`.
- A lifted `USize` or `ISize` is range-checked against the target's pointer
  width when it is written back.

### 13. NaN bits

- Constant libraries are built so that float operations give the reference's
  NaNs:
  - after `+`, `-`, `*`, `/`, `sqrt` and the conversions, a NaN produced from
    non-NaN operands becomes the positive quiet NaN;
  - a NaN operand propagates quieted, with its sign and payload, and the left
    operand wins when both are NaN.
- This keeps both of the reference's promises on any compiler host, at a cost
  only in these libraries.
- The fallback, if the build mode turns out too intrusive, is to narrow the
  promise to an operation on non-NaN operands and let a NaN operand's payload
  be the host's. Task 9 decides between the two with the user.
- Library functions such as `sin` give the compiler host's libm results, as
  the evaluator's do today. The reference says so.

### 14. The language server

- The language server doesn't build a constant library during analysis.
- A `const` without a current library uses the newest one for its stable key.
- With no library at all, the initializer is left as written. Uses still
  type-check, since an initializer is ordinary code. The `const` gets the same
  information diagnostic a macro being compiled gets.
- The background builder builds constant libraries as it does closure
  libraries.

## Tasks

### 1. A clean baseline

- Run `verify.sh full` at `60ff57a9` and record it.
- Count the constants in:
  - the standard library;
  - the examples;
  - the fixtures;
  - the expansion corpus;
  - the programs the compiler's tests load from strings (`--dump-tests`).
- Classify each constant: literal under decision 8, computed, or failing
  today.
- List the ones decision 10 breaks, and any that use `Bool` or a nominal value.

### 2. `Lift` and its implementations

- Add the trait and decision 5's hand-written impls to `std.syntax`.
- Find how structural products get `Eq`, and give them `Lift` the same way.
- Check that `__f32_to_string` and `__f64_to_string` give the shortest text
  that reads back (decision 4), and record what was found.
- Test each impl from a macro that lifts a value and splices it. Cover:
  - every integer type's minimum and maximum;
  - each special float;
  - a NaN with a payload;
  - escapes in `Char` and `String`;
  - nested products;
  - `Option` of a product.

### 3. `@derive_lift` and the impl rule

- Add `@derive_lift` and decision 6's check on impls.
- Test:
  - a derived `wrap` type with a private constructor, lifted from another
    module (definition hygiene resolves the constructor);
  - a derived sum;
  - each rejected kind of type, including one that only has a rejected field.

### 4. Constant entries and libraries

- Generate decision 7's entries and libraries under the compiled engine.
- Run the entries and write the results back with decision 3's ascription.
  The language server is task 10.
- Manifest keys, fingerprints and pruning work as for closure libraries.
- Test:
  - a computed constant;
  - two constants in one module, built as one library;
  - a constant reading another computed constant;
  - a warm rebuild that builds nothing.

### 5. Types

- Decision 3's `_` positions and decision 10's default.
- Check that a defaulted constant still takes the type of each use.
- Test that an annotation mismatch is the type checker's error at the
  initializer.
- Update `tests/number_literals.rs` and `tests/integer_operations.rs` to
  assert on the new spelling, or on the value a program prints.

### 6. The literal fast path

- Decision 8, with the cross-check test.
- The standard library builds no constant library. Check this with an empty
  macro cache.

### 7. Stages, cycles and captures

- Decision 9. Remove the "evaluator's to reject" path in
  `ensure_expression_ready` for the compiled engine.
- Test:
  - a self-referential `const`;
  - two constants that need each other;
  - a macro that reads a computed `const`;
  - a non-terminating initializer, stopped by the timeout;
  - a block-level `const` naming a local.

### 8. Overflow

- Decision 11's build mode, for constant libraries only.
- Rewrite the range-error tests for the new wording.
- Check that a macro library's `+` still wraps.

### 9. Floats

- Decision 13. Measure the build mode's cost on a float-heavy constant.
- Settle the choice with the user before committing.
- Test the reference's NaN examples on macOS and Linux (arm64 and x86-64
  where available).

### 10. Layout, target width and the language server

- Decision 12.
- Test:
  - a `String` built by concatenation folds;
  - `MemLayout.of.<I64> ()` from user code is an error;
  - an out-of-range `USize` for a 32-bit target is an error, if the compiler
    can target one. Otherwise note that it can't.
- Then decision 14, with a language server test for a constant whose library
  isn't built yet.

### 11. Comparison

- Make `compare-engines.py` compare folded constants by value instead of by
  spelling. For example, `--tree-dump` could write each folded constant as
  its type and canonical value under both engines.
- Every constant in task 1's inputs folds to the same value under both
  engines, apart from decision 10's and decision 11's differences, which are
  listed in Findings with each input.
- Run `verify.sh full`.

### 12. Language reference

Rewrite `Staple.md`'s `const` section for:

- what can be a constant (`Lift`);
- the ascription;
- the default integer type;
- overflow wording;
- cycles and limits instead of "rejected" recursion;
- layout queries;
- the NaN promise as decided.

Document `Lift` and `@derive_lift` where `std.syntax` is described. Check every
example against the compiler.

### 13. Close out

- Use task 11's full run if only documentation changed since; otherwise run
  `verify.sh full`.
- Write the umbrella's Phase 5a status paragraph.
- Change Phase 6 where the findings disagree with it. In particular, remove
  `const` from the list of what still reaches the evaluator with compiled code.

## Out of scope

- The inline form (`comptime e`).
- `Lift` for `List` and other collections.
- Placing large constants in static data.
- Compile-time parameters on `const`.
- Template instantiation without the evaluator, and deleting the interpreter
  (Phase 6).

## Done when

- With compiled code, no `const` reaches `eval_expression`.
- Every `const` in the standard library, the examples, the fixtures, the
  corpus and the compiler's test programs folds to the same value under both
  engines, or its difference is one decision 10 or 11 accepts and is listed.
- The standard library builds no constant library.
- `verify.sh full` passes, and `Staple.md`'s `const` section matches the
  compiler.

## Implementation status

| Task | Status | Commits | Notes |
|---|---|---|---|
| 1. A clean baseline | done | `c657eb21` | Full tier at `ebf815e0` (no compiler change since `60ff57a9`): workspace 2403 passed, 0 failed; macro-library tests 29 passed, 0 failed; expansion 232/232 against the compiled baseline; closure check clean (232 inputs); engines: the standard library 45/45, the rest 2045/2061 with the same 16 differences; ``could not be run as compiled code``: 0 inputs. 131 constants in 39 inputs: the standard library's 42 (all in `std/number/types.sta`) and 89 in 38 test programs; the examples, the fixtures and the expansion corpus have none. Decision 8's fast path covers all 42 of the standard library's and 33 of the test programs' (23 fold, 10 are expected errors); 56 are computed (52 fold, 4 are expected errors). No constant breaks under decision 10, none uses `Bool`, and 8 fold to an `Option`. Inventory, with each constant's folded value today, in `plans/const-baseline/`. See Findings. |
| 2. `Lift` and its implementations | not started | | |
| 3. `@derive_lift` and the impl rule | not started | | |
| 4. Constant entries and libraries | not started | | |
| 5. Types | not started | | |
| 6. The literal fast path | not started | | |
| 7. Stages, cycles and captures | not started | | |
| 8. Overflow | not started | | |
| 9. Floats | not started | | |
| 10. Layout, target width and the language server | not started | | |
| 11. Comparison | not started | | |
| 12. Language reference | not started | | |
| 13. Close out | not started | | |

## Measurements

- A module with one computed constant: cold library build, warm build, and
  call time.
- A module with 20 computed constants: one library, cold and warm.
- Task 9's float build mode against a plain `O0` build.
- B1–B3 from Phase 5, to confirm that nothing changed for macros.

## Findings

### Task 1: the constants there are

`plans/const-baseline/constants.jsonl` has one record per constant: where it
is, its initializer, decision 8's classification, and what it folds to today
(read from `staple expand --tree-dump`; plain `staple expand` prints the
initializer unfolded, which task 11 needs to know). `consts.py` finds and
classifies the constants and `fold.py` adds the folded values; both take the
inputs as `name<TAB>path` lines. The test programs are
`target/verify/test-sources`, which `verify.sh` dumps; the corpus comes from
`dump_corpus_sources`.

Where they are:

- The standard library: 42, all in `std/number/types.sta`, all on the fast
  path: integer `Min`, `Max` and `Bits`, and the float constants (literals, or
  `from_bits N`).
- The test programs: 89 in 38 programs, from `compiler.rs`,
  `number_literals.rs`, `integer_operations.rs` and a few others. One is
  block-level (`later`, `compiler.rs:13736`).
- Outside the dumps: `staple-cli/src/compile.rs:1919` repeats the
  reference's `fibonacci` example, and `lower.rs:17916` and `:27352` use
  `const answer: I32 = 42`.
- The examples, the fixtures and the expansion corpus: none.

What changes for them:

- **Decision 10 breaks nothing.** Only two computed or folded constants are
  untyped: `fibonacci 10` (55) and `0o755` (493). Every other constant gets
  its type from an annotation, a suffix or a function's result.
- **Decision 11 changes wording only.** The five range errors stay errors:
  `255u8 + 1u8`, `0u8 - 1u8`, `const Annotated: U8 = 0 - 1`, `0x7F_i8 + 1`
  and `I8.Min - 1`. `number_literals.rs` asserts their "does not fit"
  wording. No folding constant overflows at an intermediate step.
- **`Bool` and nominal values.** No constant folds to `Bool`. Eight fold to an
  `Option` (the `checked_*` members), so `Option`'s `Lift` impl is needed from
  the start.
- **Pointer width (decision 12) flips one test.** `USize.count_ones 255` is
  rejected today ("cannot fold a pointer-width integer operation", asserted at
  `integer_operations.rs:630`). Under decision 12 it folds to `8u32`, so that
  test changes to expect the value.
- **Other errors whose wording changes.** These come from the evaluator today:
  - `const x = x + 1` ("recursed too deeply", `compiler.rs:13717`) becomes
    decision 9's cycle error;
  - `const bad: I32 = await (coro { 1 })` ("not available during
    compile-time macro evaluation", `compiler.rs:1396`) becomes whatever the
    compiled path reports;
  - `const f = () => 1` ("cannot be represented as a compile-time constant",
    `compiler.rs:13692`) becomes a missing `Lift` impl for a function type.
- **Mixed types.** `1u8 + 1u16`, `F32.Pi + F64.Pi` and
  `const narrowed: F32 = F64.Pi` are already reported in the type checker's
  words. Expect the same errors from type-checking the initializer.
- **NaN bits.** `compiler.rs:13627` asserts the folded bits of the
  reference's NaN examples, which are decision 13's test. On this host
  (macOS arm64) today:
  - `F64.sqrt (-1.0)` and `0.0 / 0.0` give the positive quiet NaN;
  - `signaling + 1.0` keeps the payload, quieted (`…0561`);
  - `F64.from_bits 18444492273895866368 * 2.0` keeps the sign.
- **Typed floats are written as bits.** Today every typed float, `F32.Pi`
  included, folds to `__f32_from_bits N` or `__f64_from_bits N`; only untyped
  ones are written as literals. Decision 4 writes a literal where its text
  reads back exactly, so the spelling changes for most typed floats.

The classification is the script's, not the compiler's: decision 8's grammar
over the initializer's tokens, with arithmetic that has a float operand
counted as computed. `F32.Pi + F64.Pi` was corrected by hand.
