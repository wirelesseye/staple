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

- `Lift` lives in `std.syntax`. The trait is an ordinary item, so user code
  can import it to write impls and derive them. The standard library's impls
  are `@compiled_only`: the interpreter can't run them, and only compiled code
  calls `lift`.
- An impl writes each literal with its type as a suffix (decision 4). The
  compiler adds an annotated constant's type around the result (decision 3).
- The literal impls build the expression's text and read it as an `Expr`
  through `syntax_from_string`. `std.syntax` gets no integer or float node, so
  the set of syntax node types stays as it is.
- An implementation of a trait with syntax in a member's signature, as
  `Lift`'s `T -> Expr`, is compile-time code, like a `def` with a syntax type
  and like a `Parse` impl: it may use `quote` and `parse_quote`, and normal
  code never calls it, so it is dropped from the program after expansion.
  Task 3 changed this, so a derived impl can quote its constructor (see
  Findings).
- A lifted constructor keeps the hygiene of the module that wrote it. Impls
  that wrap another lifted value (`Some`, `Ok`, a derived type, a product)
  splice it as syntax, never through its text.

### 3. The compiler ascribes the type, and `Lift` writes suffixes

**This changes Decision 9**, which has `Lift` write the ascription. Task 2
changed it again (see Findings): an ascription alone doesn't type a literal
everywhere.

- For an annotated `const`, the compiler wraps the lifted expression as
  `A :: lifted`, where `A` is the annotation. The ascription gives a sum its
  type (`Option<U8> :: None`, where `None` alone has type `None`).
- An ascription doesn't reach an operator's operands: `I8 :: 0 - 127 - 1`
  and `F32 :: 1.0 / 0.0` don't type-check. So `Lift` writes every integer
  and float literal with its suffix, as today's folding does for a typed
  value: `0i8 - 127 - 1`, `1.0f32 / 0.0f32`, `Some (2u8)`. (`Option<U8> ::
  Some (2)` failed too until `5caec861`; see Findings.)
- A constant has one type, fixed at its binding, under both engines: a
  defaulted `const N = 6` is an `I32` at every use. So a suffix written for a
  defaulted literal changes nothing, and the compiler ascribes only an
  annotated constant's type (task 5 dropped the `_` positions this bullet
  first planned; see Findings):
  - `const P = (1u8, 2)` becomes `(1u8, 2i32)`;
  - `const N = 5` stays `5`;
  - `const P = (x: square 3, y: 2)` becomes `(x: 9i32, y: 2i32)`: a
    product's `Lift` writes its names, read from element labels in its
    header.

### 4. How values are written

Each value is written in a form that reads back as exactly that value:

| Value | Written as |
|---|---|
| Integer, `n >= 0` | Decimal with the type's suffix: `255u8`. |
| Integer, `n < 0` | `0 - (abs n - 1) - 1`, the zero with the suffix: `0i8 - 127 - 1`. |
| Finite float | The `%.17g` (`F64`) or `%.9g` (`F32`) text the float's `Display` writes, with `.0` added when it has no `.` or exponent, and the suffix: `0.10000000000000001f64`, `2.0f64`, `1.0000000000000001e+300f64`. |
| NaN, infinity, or negative zero | `F64.from_bits (Nu64)` or `F32.from_bits (Nu32)`, which keeps a NaN's sign and payload. Task 6 moved infinities here from `1.0f64 / 0.0f64`, by the user's decision (see Findings). |
| `True`, `False`, `None` | The name. |
| `Char`, `String` | The literal. |
| `Some`, `Ok` | `Some (x)`, `Ok (x)`. |
| Products | With their names and separators, as one flat product: `(x: 1i32, y: 2i32)`, `(a; b)`, `()`. |
| Sums (`Bool`, `Option`, `Result`, ...) | The alternative the value holds. |
| A `wrap`/`from` type | Its constructor applied to its contents. |

The float text reads back exactly but isn't the shortest: `__f64_to_string`
is `snprintf` with `%.17g`. A literal is still better than `from_bits`, which
fixes the type and so can't take a defaulted type's place. Negative zero goes
by bits because `-0.0f64` is `0.0 - 0.0`, positive zero (see Findings).

### 5. The first implementations

Implementations of `Lift`:

- every integer type, `USize` and `ISize` included;
- `Char`, `F32`, `F64` and `String`;
- the singletons `True`, `False` and `None`, and `Some<T>` and `Ok<T>`, the
  alternatives of `Bool`, `Option` and `Result`;
- products, through product packs in `std.syntax`: `()`, the pair, and a
  rest impl `(A, B, C, ...T)` that lifts its first element and passes the
  rest on, each plain and slotted. A public helper trait, `LiftElements`,
  writes a product's elements without parentheses, so the text stays one
  flat product that the ascription checks element by element;
- structural impls from the compiler, as `Eq`, `Hash` and `Debug` have, for
  every sum whose alternatives are all `Lift`. So `Bool`, `Option<T>` and
  `Result<T, E>` need no impl of their own. As with the other structural
  traits, an explicit `impl Lift` on a sum is rejected;
- `@derive_lift`, for a `wrap` or `from` type, or a bodyless singleton. Every
  field must be `Lift`.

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
trapping build (decision 11) would. Types follow ordinary code: an annotation
types a bare literal but not an operator's operands, which share a type from a
suffix or a typed operand, or else have the default type. An initializer the
type checker would reject is left for the build, which reports it. This
covers all 42 of the standard library's constants, whose minimums task 6
wrote as `-127i8 - 1`, so the standard library never builds a constant
library.

Any other initializer builds. A test runs the fast-path initializers of the
standard library and the corpus through the build too, and compares the
results.

### 9. Stages, cycles and captures

- A `const` is a stage item.
  - Its closure must be ready before its library builds.
  - A macro, or another `const`, whose closure reads it waits until it has
    folded.
- A `const` that its own closure needs is reported as a cycle, with the same
  chain notes macros use: "constant `x` is needed to compute its own value",
  then "note: `b` in main is needed by `a` in main" for each link. A chain
  that closes on a macro keeps the macro wording. This replaces "rejected"
  unbounded recursion.
- A `const` whose initializer never finishes is stopped by the server's limits
  (Decision 6), and reported at the `const` in its own words: "constant `x`
  did not finish within 2 s", "constant `x` overflowed its stack".
- A block-level `const` moves to compiled code too. It tries the literal fast
  path, and otherwise builds a library of its own when expansion reaches it,
  since it can't be collected ahead of the walk.
- An initializer may use items, and an earlier block-level `const` of an
  enclosing block, read through its folded value. It may not use parameters,
  `let`s, pattern bindings or any other local: naming one is "a `const`
  initializer cannot use the local binding `n`", at that name. A local that
  shadows an item is still that error.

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

- While a constant is computed, integer `+`, `-`, `*` and unary `-` check
  for overflow with the `with.overflow` intrinsics and panic when it happens.
  - This holds for all code the constant runs, the standard library's
    included, by the user's decision.
  - The explicit `wrapping_*` and `overflowing_*` members keep their meaning.
    Standard-library code that relies on wrapping (`std.hash`'s SipHash,
    `std.rand`'s SplitMix, the division guards) says so with them or with
    the wrapping intrinsics.
- The operator's location comes from `@track_caller`, by the user's
  decision. `Add.add`, `Subtract.subtract`, `Multiply.multiply` and
  `Neg.negate` become `@track_caller`, as `Divide.divide` already is, so the
  panic names the user's operator.
- Polymorphic values, by the user's decision, accept `@track_caller` calls
  instead of rejecting them. Dictionary-passing code compiles a polymorphic
  value's implementation; a direct call there passes its own position, and a
  trait call through a run-time dictionary passes an unknown location, so
  the panic still happens but names no place. This also lifts the existing
  rejection of `/` and `%` there. Carrying the location through a
  dictionary is later work.
- The wording, by the user's decision: the error "arithmetic overflow while
  computing constant `X`", at the `const`, and the note "the overflow
  happened at main.sta:3:20", at the operator. The fast path (decision 8)
  uses the same wording, so the two paths agree.
- This replaces "constant value `256` does not fit in `U8`", since the check
  doesn't know the exact result.
- Macros and ordinary programs keep wrapping arithmetic.

### 12. Layout queries and target width

**This narrows Decision 9**, which rejects any closure that reaches a layout
query. That rule would reject every `String`, because `std.buffer` allocates
through `MemLayout`.

- The error applies to a layout query called from outside the standard
  library: `__size_of`, `__align_of`, or the `MemLayout` functions built on
  them. The standard library's own calls only size host allocations, and
  can't reach the lifted value except as a `USize`.
- A lifted `USize` or `ISize` is range-checked against the target's pointer
  width when it is written back. It is written back as a suffixed literal,
  so the check is lowering's literal check, which now uses the target's
  pointer width for every `USize` and `ISize` literal, not only lifted ones.

### 13. NaN bits

- Constant libraries are built so that float operations give the reference's
  NaNs. The checks sit behind the constant switch, so macros running the same
  object code keep the host's NaNs.
  - After `+`, `-`, `*`, `/`, `%`, `sqrt`, rounding, `mul_add` and the
    conversions, a NaN produced from non-NaN operands becomes the positive
    quiet NaN.
  - A NaN operand propagates quieted, with its sign and payload, and the
    leftmost NaN operand wins.
  - `min` and `max` ignore a NaN operand; two NaNs give the left one,
    quieted.
  - Converting a NaN between `F32` and `F64` keeps its sign and the leading
    bits of its payload, quieted.
  - `abs` and `copysign` only touch the sign bit and aren't checked.
- This keeps both of the reference's promises on any compiler host. The cost
  falls only on code computing constants: about 10% on a float-only loop,
  with the replacement in a cold branch.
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
  (Products later moved to product-pack impls in `std.syntax`; see
  Findings.)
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
  - a sum of derived types, which lifts through the structural impl;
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

- Decision 10's default: an untyped computed constant is an `I32`.
- Check that a constant keeps one type, so a use at another type is an
  error.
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
| 2. `Lift` and its implementations | done | `77c2052c`, `eb734a37` | Quick tier, `--only` the constant inventory's inputs and `tests/lift.rs`: workspace 2409 passed, 0 failed; macro-library tests 29 passed, 0 failed; closure check clean (232 inputs). The expansion gate first showed 44 timeouts: the changed standard library rebuilt its macros cold under every parallel capture. Captured again with the cache warm, it matched 231/232, and the one difference is `std/syntax.sta` gaining `Lift`. Engines: 39/45; the 6 differences are `tests/lift.rs`'s programs, which the interpreter rejects ("does not implement `Lift`"), as decision 1 expects. ``could not be run as compiled code``: 0 inputs. See Findings. |
| 3. `@derive_lift` and the impl rule | done | `924400d1` | Quick tier, unscoped, since compile-time impls and closures change for every input: workspace 2414 passed, 0 failed; macro-library tests 29 passed, 0 failed; closure check clean (232 inputs). The gate's own capture timed out on 25 inputs, the changed standard library rebuilding its macros cold under parallel captures; captured again with the cache warm, it matched 231/232, the difference `std/syntax.sta` (`@derive_lift`, the syntax-joining helpers). A first run failed `if_and_when_work_in_parse_members`: `Parse`'s members mention syntax, so `Parse` impls had stopped being expanded for check programs; fixed before this run. Engines not run (no `--only`). See Findings. |
| 4. Constant entries and libraries | done | `61984cf5` | Full tier: workspace 2405 passed, 9 failed; macro-library tests 33 passed, 0 failed; engines: the standard library 45/45, the rest 2037/2080; ``could not be run as compiled code``: 0 inputs. The 43 engine differences: about 10 folded constants spelled `A :: lifted` with suffixes, one pointer-width constant that now folds, one function-valued constant that is now a type error, two that the fixes below cover, and the rest programs the interpreter rejects (`Lift`, splices, step limit against timeout, spans), as decision 1 expects. The expansion gate (188/232) and the closure check (1 input) timed out cold. The 9 failures, all fixed: six tests reading the evaluator's spelling, imports of re-exported names dropped from closures, `coro`/`await` not reaching `std.coroutine`'s types, and two float tests with untyped operands at `F32`, now suffixed by the user's decision. Then the quick tier, unscoped: workspace 2414 passed, 0 failed; macro-library tests 33 passed, 0 failed; closure check clean (232 inputs); the gate timed out on 32 inputs cold, and captured again warm matched 231/232, the difference `std/syntax.sta` (`Lift`, `@derive_lift`). See Findings. |
| 5. Types | done | `367dd3e3` | Targeted: `tests/number_literals.rs` 13 passed, 0 failed. No quick tier: the task changed only a test and this plan. No compiler change: constants already had one type, so decision 3's `_` positions were dropped, and Phase 10 of the product-packs plan (`11200a69`) gave products their names. See Findings. |
| 6. The literal fast path | done | `0a04e46c` | Quick tier: workspace 2453 passed; macro-library 35 passed; closure check clean. Expansion (re-captured warm): 226/232, differing in `std/number/types.sta` and `std/syntax.sta` (this task), `std/string.sta` (labeled implementation headers, newer than the baseline), and `std/rand.sta`, `closures_captures`, `finalizers` (older baseline differences). See Findings. |
| 7. Stages, cycles and captures | done | eaf6487a | Quick tier: workspace 2457 passed, macro-library 38 passed, closure check clean; expansion gate 226/232 warm (182 cold, 46 timeouts), the six differences are the expected baseline. See Findings. |
| 8. Overflow | done | fc0d9d4a | Quick tier: workspace 2457 passed (one test updated afterward and rerun), macro-library 42 passed, closure check clean; expansion gate 223/232 warm (200 cold, 27 timeouts). The differences are the six baseline ones plus `std/hash.sta`, `std/number.sta` and `std/ops.sta`, whose sources changed. See Findings. |
| 9. Floats | done | a4e83d9d | Quick tier: workspace 2457 passed, macro-library 43 passed; expansion gate 223/232 warm (199 cold, 28 timeouts). The differences are the nine Task 8 ones. See Findings. |
| 10. Layout, target width and the language server | done | 403773f9 | Quick tier: workspace 2458 passed, macro-library 46 passed, closure check clean; expansion gate 223/232 warm (195 cold, 32 timeouts), with the nine Task 8 differences. See Findings. |
| 11. Comparison | done | 163344cc | Full tier: workspace 2459 passed, 0 failed; macro-library tests 46 passed, 0 failed; expansion gate 223/232, the nine Task 8 differences; closure check clean (232 inputs); engines: the standard library 45/45, the rest 2087/2134. Of the 47 differences, 18 are the constant inputs listed in Findings; the other 29 are programs the interpreter rejects or words differently (`Lift` and `@derive_lift`, splices, `parse_quote` contexts, the step limit against the timeout, panic messages), as decision 1 expects. ``could not be run as compiled code``: 0 inputs. See Findings. |
| 12. Language reference | done | 81c26d75 | Documentation only, so no verification run. Every example in the new sections, and each diagnostic they quote, was run with the Task 11 build. See Findings. |
| 13. Close out | done | 35b97f6b | No code changed after Task 11, so its full run is the close-out run. The umbrella's Phase 5a status paragraph is written, and Phase 6 and Decision 9 are updated. The Measurements section's library build and call times and B1–B3 were not measured; only Task 9's float cost was. See Findings. |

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

### Task 2: `Lift`

- **An ascription doesn't type a literal everywhere.** These fail to
  type-check: `I8 :: 0 - 127 - 1` and `F32 :: -1.0 / 0.0` ("could not infer
  all trait method arguments"), `I64 :: 0 - 9223372036854775807 - 1` (the
  literal defaults to `I32`), and `Option<U8> :: Some (2)` ("generic function
  conflicts with the expected type"), although `Option<I64> :: Some 7`
  works. With suffixed literals every form checks, and the outer ascription
  still turns `(1i32, (2i32; 3i32))` into `(x: I32, y: (a: I32; b: I32))`.
  Decisions 3 and 4 now have `Lift` write suffixes and the compiler drop them
  where a type was defaulted. Whether the checker should push an ascription
  into operator operands, and why the parenthesized `Some (2)` differs from
  `Some 2`, is not this phase's question.
- **Float text.** `__f64_to_string` and `__f32_to_string` are `snprintf`
  with `%.17g` and `%.9g` (`codegen/ir.rs:1616`). The text reads back to the
  same bits but isn't the shortest (`0.1` prints as `0.10000000000000001`),
  and an integral value has no `.` (`2`), which would read as an integer.
  `Lift` adds `.0` where needed. The standard library can't parse a float, so
  a shortest-text search isn't possible in Staple.
- **Negating a float zero gives positive zero.** `impl Neg F64` is
  `0.0 - value` (`std/number.sta:1046`), and `F32`'s likewise, so `-0.0f64`
  and `-zero` are `+0.0` at run time. IEEE negation flips the sign. `Lift`
  writes negative zero by its bits. The impl is unchanged here.
- **Typed patterns on a generic sum alternative miscompile.** In
  `impl<T, E ...> ... Result<T, E>`, the arm `error: E => f error` passes the
  whole sum's representation where `E`'s belongs: "Call parameter type does
  not match function signature" from LLVM, reproduced without `Lift` by a
  `Describe` trait in a plain program. This is what ruled out a hand-written
  `Result` impl; the structural impl avoids it.
- **Sums are structural; products were, until product packs.** A first version had explicit impls
  for products of two to eight elements, as `Parse` has, and wrote them
  positionally for the ascription to rename. That left longer products out
  and `Result` without an impl, so `Lift` became a structural trait like
  `Eq`, `Hash` and `Debug`: `StructuralTraitMethod::Lift`, available on a
  product when every element is `Lift` and on a sum when every alternative
  is. A product's body writes its text from literal steps (`(`, each name
  with `: `, `, ` or `; `, `)`) and each element's lifted expression, through
  two `@compiled_only` functions in `std.syntax`, `__lift_append` and
  `__lift_finish`. A sum's body switches on the tag and calls the
  alternative's `lift`. One ABI detail: a unary trait method's product
  parameter arrives as its elements, so the product body reads the
  parameters directly and an element that is itself a product is passed to
  its delegate as its elements.
- **Products moved to product-pack impls** (`eb734a37`). Once product packs
  existed on this branch, products got explicit impls again, one per
  header rather than one per arity: `()`, `(A, B)` and `(A, B, C, ...T)`,
  plain and slotted. The structural product body and the `__lift_begin`,
  `__lift_append` and `__lift_finish` helpers are gone; structural `Lift`
  covers sums only. The impls build their text with `quote`, which an
  impl member in `std.syntax` may now use. Two points shaped them:
  - The text must stay one flat product. Writing the rest as a value
    spread, `($first, ...$others)`, broke the ascription: it doesn't pass
    element types through a spread, so a `False` kept type `False` instead
    of `Bool`. `LiftElements` writes the elements without parentheses
    instead, and `Lift` adds them once.
  - Two product-pack fixes were needed. A parameter whose product spreads a
    pack passes as one value in generic lowering, since it has no slot
    layout until an instance binds the pack. An empty pack spread into a
    slotted product binds as `()`, since there is no zero-slot product.
- **Products as sum payloads.** `Option<(U16, Bool)> :: Some (9u16, False)`
  and `Option<U8> :: Some (2)` failed with "generic function conflicts with
  the expected type" until `5caec861`, a fix on `main` that checks a written
  product or parenthesized argument against the parameter the expected
  result fixes. Merged here, it made six `__with_origin` calls in
  `std.syntax` take the enclosing sum (`TypeBody`, `Syntax`) as their `T`, so
  the compiled build of the standard library's macros failed ("syntax node
  operand is not a boxed node"). Main doesn't build those macros, so only
  this branch saw it. The six calls now ascribe their node type, as the
  other `__with_origin` calls already pin theirs. The fix also broke
  `Sequence (first: x, rest: ...)` in a macro body: it passed `Sequence`'s
  sum `() | (first: T, rest: Sequence<T>)` as the product's expected type,
  which gave the elements none, so `1` defaulted to `I32` and a
  `ModifierCall` didn't widen to `Modifier`. Main checks macro bodies with
  `Sequence<SyntaxNode>`, so its tests passed. A written product checked
  against a sum now takes the sum's one product alternative with as many
  elements, and the coercion reaches the sum afterward.
  The same change lets a bare product be a sum's alternative:
  `Result<I64, (U8, Bool)> :: (3u8, True)` type-checks and runs, which
  `5caec861` alone didn't allow. Matching it with a bare product pattern,
  `(code, flag) => ...`, is still rejected ("product pattern cannot match
  `Ok<I64> | (U8, Bool)`"); a typed pattern, `error: (U8, Bool) => ...`,
  works. After the repair, the unscoped quick tier: workspace 2412
  passed, 0 failed; macro-library tests 29 passed, 0 failed; closure check
  clean (232 inputs). Captured with the cache warm, the expansion gate
  matched 231/232, the difference again `std/syntax.sta` gaining `Lift`.
- **Literal types.** `True`, `False` and `None` have their own singleton types,
  so `(True, False)` or `const n = None` needs impls for those, not just for
  `Bool` and `Option`. `Some<T>` and `Ok<T>` have one too.
- **Where the code can go.** `quote` and `parse_quote` are refused in an impl
  member ("only available in a macro body or compile-time helper") and in a
  `@compiled_only` helper ("only available during macro expansion"), so the
  impls build text: `Splice.splice` and `string_from_syntax` give a lifted
  `Expr`'s text. A `@compiled_only` trait can't be imported by user code, so
  `Lift` itself is ordinary.
- **Untyped arguments.** `Lift.lift 0.1` and `Lift.lift (1, "two")` in a macro
  are "could not infer all trait method arguments". The generated entries
  need decision 10's defaulting before they call `Lift.lift` (task 5).
- Tests: `tests/lift.rs`, six programs that lift values in a macro, run, and
  print them. They cover every integer type's bounds, the special floats and
  NaN payloads by bits, escapes in `Char` and `String`, nested, named and
  slotted products, a twelve-element product, `Bool`, `Option` and `Result`
  values of each alternative, `Option` of a product, and `()`.

### Task 3: `@derive_lift` and the impl rule

- **A derived constructor resolves where the value is spliced.** `lift`
  returns syntax that the macro's caller reads, so a constructor written as
  text, `UserId (42i32)`, resolved in the caller's module: "unknown name
  `UserId`" for a private constructor of another module. Only a quotation
  gives a name the hygiene of the module that holds it, and `quote` was
  refused in an impl member. The user chose to make an implementation of a
  trait with syntax in a member's signature compile-time code (decision 2).
  The expander treats it as it treats a `Parse` impl: its members are
  expanded during the module walk with quotations allowed, it is dropped from
  the normal program, and macro libraries lower its quotations. A trait's
  parameters and associated types shadow syntax type names, so `Iterator`'s
  `Item` doesn't count.
- **The derived impl.** `@derive_lift` writes
  `lift = Name inner => __lift_wrap (quote { Name }, Lift.lift inner)`. The
  inner quotation has no splices of its own, so the derive's quotation passes
  it through with the user's `Name` spliced in, and when it runs it stamps
  `Name` with the hygiene of the module the impl is in. A singleton's impl is
  `lift = _ => parse_quote { Name }`.
- **Text also lost a nested constructor's hygiene.** `Some (x)`, `Ok (x)` and
  a product joined their parts' text, so `Option<UserId>` and
  `(UserId, UserId)` failed the same way. `Some` and `Ok` now quote, and a
  product's structural body builds `Syntax`: a third helper,
  `__lift_begin`, starts it, and `__lift_append` and `__lift_finish` join
  syntax with the `__join_*` intrinsics.
- **A quotation's template belongs to the library that compiled it.**
  Generic code from the standard library is compiled again into each closure
  library, with that library's templates, but a non-generic standard-library
  function is called from the standard library's own package library. A
  quotation in one, as a first `__lift_append` had, ran against the calling
  library's table: "there is no quotation template 49". The non-generic
  helpers (`__lift_append`, `__lift_finish`, `__lift_wrap`) therefore join
  syntax instead of quoting. Template ids that name their library would lift
  this limit.
- **`@compiled_only` items were added after quotations were lowered.** A
  closure library appends the `@compiled_only` items to its check program
  after building it, so their quotations reached the resolver unlowered.
  They are lowered as they are added.
- **Compile-time impls must be expanded during the walk.** Skipping them as
  `Parse` impls are skipped left the macros in their bodies (`if`, `when`)
  first readied after the closure index was released, which panicked in
  `ClosureIndex::impls_of`.
- **Where the rule is checked.** The impl rule is in the type checker, after
  the structural-impl check. A compile-time impl is not in the normal
  program, so the rule runs where the impl is type-checked: in a macro
  library whose closure reaches it, or in a package library, which checks its
  whole package. An impl no macro reaches is not checked by `staple check` on
  a single file, as with a `Parse` impl or a compile-time helper.
- **`Drop` joins a closure that holds a `Lift` impl.** Closures didn't
  include `Drop` impls, so the rule couldn't see one. A `Lift` impl now
  refers to `std.drop.Drop`, and a type's `Drop` impl joins once the trait
  and the type are in the closure.
- **Standard types by id.** Type names aren't uniformly qualified (`Gc` is
  `Gc`, `Char` is `std.char.Char`), so the resolver records the types
  `std.syntax` declares and the ids of `Unique`, `Shared`, `Gc` and `Buffer`.
  `SharedBuffer`, and anything else that wraps a raw pointer, is caught by
  its field.
- **Only the standard library's syntax types count.** Whether a signature
  mentions syntax is decided by a fixed list of `std.syntax` type names
  (`type_contains_syntax`). A user type that holds syntax and implements
  `Parse` or `Splice`, such as `Tagged wrap pub (name: Ident<String>)`, isn't
  on it, so a trait whose members mention only `Tagged` is not a syntax
  trait and its impls stay run-time code. That can't work today in any form:
  an impl that quotes is refused ("`parse_quote` is only available in a
  macro body or compile-time helper"), one that builds `Ident "x"` is
  refused ("`Ident` syntax values are compile-time-only"), and a `def` whose
  signature mentions only `Tagged` is not a compile-time helper either and
  is refused the same way. Impls follow the rule helpers already had.
  Classifying by resolved type, a type that holds a syntax type, would
  cover helpers and impls together; that belongs in the resolver or type
  checker rather than in the expander's name check. It is future work in the
  umbrella plan ("Syntax types by resolved type").
- **Diagnostics in a derived impl have no position.** The impl's syntax comes
  from the derive's quotation, so a rejected derived type is reported "at
  byte 0", as other derived impls' errors are.
- Tests: `tests/lift.rs` adds two. One lifts derived `wrap`, `from`, generic
  and singleton types with private constructors from another module, whose
  caller declares a `UserId` of its own, directly, in an `Option`, in a
  product, and a sum of derived types. The other checks each rejected kind:
  a `Drop` impl, a field with one, a raw pointer, `Unique`, `Gc`, a function
  and a syntax type.

### Task 4: constant entries and libraries

- **The entry.** `const#<name>#<id>` takes a match and ignores it, as a macro
  entry would, so the server calls both the same way:
  `(arguments: MatchNode) => Syntax :: { let result = Lift.lift (A :: e); Splice.splice result }`.
  `Lift`, `Splice`, `MatchNode` and `Syntax` resolve in `std.syntax` whatever
  the module imports. The closure of the entry, not of `e` alone, is what the
  library holds, so it reaches `Lift` and the impls of the value's type.
- **Manifest keys.** An entry key says whether it is a `const`. A `const` is
  named by package, module path and name (`app:main.sta#const#Area`), with no
  overload index. The manifest format is 3. The backend's entries, its
  library names and its fingerprints are otherwise those of closure
  libraries, so caching and pruning are the same. A library is named after
  its first `const`.
- **Collecting a module's constants.** The first computed `const` the walk
  reaches opens a batch for its module and expands every other computed
  `const` of the module ahead of the walk. Each of those is made ready and
  added to the batch instead of folding, and its expansion is recorded with
  the initializer still in place. Once all are in, the batch builds one
  library for every `const` whose closure reaches no other `const` of the
  batch, runs the entries, and writes each value into the recorded expansion,
  where the walk picks it up. The rest go into the next library. The `const`
  that opened the batch is still expanding, so its folded form is recorded
  for the next library to read, and settling that library's closure is soft:
  reaching it is not a cycle. A `const` of another module reached on the way
  opens a batch of its own.
- **A failed library is built again one `const` at a time,** so each error is
  reported at its own `const` and the others still fold.
- **Which constants are computed.** Until task 6, an initializer of decision
  8's shapes still folds through the evaluator: a literal, `-` on one, a
  float's `from_bits` of an integer literal, a name or a dotted name, a
  product of these, and integer `+`, `-` and `*` over these. With no type
  information the check is syntactic: arithmetic with a float literal in it
  is computed, and a name is taken to be a folded constant. All of the
  standard library's constants are of these shapes, so it builds no constant
  library. Only top-level constants are computed; a block-level `const`
  still uses the evaluator (task 7).
- **The value is written back as `A :: lifted`** when the `const` is
  annotated, and as `lifted` otherwise; `_` and the dropped suffixes are task
  5. Under the interpreter nothing changes.
- **Initializers are now type-checked as code,** which the evaluator never
  did. Untyped literals in an operator don't take their type from an
  annotation or a parameter: `I16.checked_add (0 - 5) 0`,
  `const narrow: F32 = 0.0 / 0.0` and `(F32, F32) :: (0.0 / 0.0, 1.0)` fail
  with "could not infer all trait method arguments", as `let y: I16 = 0 - 5`
  does in ordinary code. **The user chose to follow ordinary code**: this is
  decision 10 carried over to floats, a breaking change, and such
  initializers need suffixes (`0.0f32 / 0.0f32`). Task 1's count looked only
  at ranges and missed these three. Their tests
  (`folded_options_check_negative_payloads_at_the_annotated_type`,
  `folded_float_constants_keep_their_float_type`,
  `folded_nans_have_the_same_bits_on_every_host`) now write the suffixes.
  Untyped float arithmetic at `F64` infers.
- **Closure-only check programs dropped imports of re-exported names.** A
  module only "defined" the items it held, so `use std.number.(F64 as Real)`
  was dropped, since `std.number` re-exports the number types with
  `pub use package.number.types.*`, and the library reported "unknown type
  `Real`". A module now also defines what its public imports bring in, to a
  fixpoint. This applied to macro closures as well.
- **`coro` and `await` reached no closure items.** The type checker needs
  `std.coroutine`'s `Coroutine`, `Task` and `Wait` types, which nothing named,
  so a library holding a `coro` reported "`coro` requires
  `use std.coroutine`" though the source imported it. The scan now refers to
  them, as operators refer to their traits. `const bad: I32 = await (coro { 1 })`
  is now the type checker's "`await` is only allowed directly inside a `coro`
  body", in place of the evaluator's "not available during compile-time
  macro evaluation".
- **A value with no `Lift` implementation** fails on the entry's generated
  `Lift.lift` call with the type checker's "no trait implementation or
  matching bound is available". Such a failure is reported instead as "the
  value of `f` cannot be written back as an expression: its type does not
  implement `Lift`", at the initializer. `const f = () => 1` gets it, in
  place of the evaluator's "cannot be represented as a compile-time
  constant".
- **Pointer-width operations fold.** The evaluator refused
  `USize.count_ones 255` ("cannot fold a pointer-width integer operation");
  compiled code computes `8`. Only a lifted `USize` or `ISize` depends on the
  target (decision 12, task 10). The test now runs it.
- **The language server** gets no constant library while it analyses: the
  backend's analysis answer, the newest library or "is being compiled",
  leaves the initializer as written, with no diagnostic yet (task 10).
- **`staple expand` still shows most initializers as written.** The renderer
  prints an item's source text unless part of it carries an expansion mark,
  and the evaluator's folded nodes carry none, so it never showed a folded
  value. A lifted value carries marks only where a `Lift` impl quoted
  (`Some`, `Ok`, a derived constructor), so only those constants now render
  folded.
- **Tests that read the folded syntax** now see `A :: lifted` with
  suffixed literals, a negated literal for a negative float, `1.0f64 / 0.0f64`
  for an infinity and `F64.from_bits (Nu64)` for a NaN. Until task 6 an
  initializer of decision 8's shapes keeps the evaluator's spelling, so
  `compiler.rs`'s float, NaN and slotted-product tests accept both, through
  `folded_text` and `unascribed` helpers. `tests/integer_operations.rs`
  looks through the ascription.
- Tests: `staple-cli/tests/compiled_macros.rs` adds four, run by
  `scripts/test-macro-libraries.sh`: a computed constant; a module's
  constants built as one library (`Area, Sum`, though `Sum` is written after
  `Total`); a constant reading another computed constant, built in the next
  library (`Total`); and a warm rebuild that builds nothing and runs the
  entries from the cached libraries. The manifest round-trip test covers a
  `const` key.

### Task 5: types

- **The `_` positions are dropped, by the user's decision.** A constant
  already has one type, fixed at its binding, under both engines:
  `const N = 6` used as an `I16` is "expected `I16`, found `I32`". So the
  `2` of `const P = (1u8, 2)` is an `I32` at every use, and `2i32` means the
  same. The `_` positions would only have changed spelling. Decision 3 now
  says so.
- **Products write their names.** Without an ascription, an unannotated
  computed product like `(x: square 3, y: 2)` lost its names: `Lift`'s
  product impls are generic over the elements and couldn't read them. Element
  labels in implementation headers (`[N]: A`, read with
  `std.string.__label_text`) let the impls write `(x: 9i32, y: 2i32)`. That
  work was done first as Phase 10 of the product-packs plan, in `11200a69`,
  with its own tests in `tests/lift.rs` and `tests/product_packs.rs`.
- **Decision 10 needed nothing new.** An initializer is type-checked as code
  (task 4), so an untyped computed integer is an `I32`. A defaulted NaN would
  be `F64.from_bits`, an `F64`; no constant of task 1's inventory has one
  (every NaN there is annotated).
- **An annotation mismatch** is the type checker's ordinary error at the
  initializer: `const Narrow: I16 = square 3` reports "expected
  `I32 -> I16`, found `I32 -> I32`" at `square`, as `let` does. The
  diagnostic's byte range starts one character early, at the space before
  `square`, and a `let` gives the same range, so that predates this work.
- **`tests/number_literals.rs` and `tests/integer_operations.rs`** needed no
  change: no spelling changes in this task, and task 4 already updated them
  for `A :: lifted`. `number_literals.rs` adds
  `computed_constants_have_one_type_fixed_at_the_binding`: an untyped
  computed constant is an `I32` at its uses, a use at `I16` is an error, and
  the annotation mismatch above, with its line and column.

### Task 6: the literal fast path

- **The fold.** `macro_expand/fast_constants.rs` folds a top-level `const`
  of decision 8's shapes under the compiled engine, with no evaluator and no
  library, and writes the value back as `Lift` writes it, ascribed the
  annotation as a built value is. A name or dotted name is followed to the
  one `const` it names, whose value is folded in turn. An untyped result has
  its default type, so `const Mode = 0o755` is now written `493i32`. Anything
  else, including what the type checker should report, is declined and
  built; only an overflow is reported here, as "constant value `N` does not
  fit in `T`". `fold_constant` tries the fold first, so every top-level
  `const` under the compiled engine now goes through it.
- **Typing follows ordinary code, by the user's decision.** The cross-check
  found that the first version typed an operator's untyped operands from the
  annotation, which ordinary code doesn't: `const m: I8 = -127 - 1`,
  `const m: I64 = -9223372036854775807 - 1` and `const h: F32 = -0.5`
  folded but failed to build. The fold now declines them, so they get the
  type checker's error, and folding only ever saves time. The standard
  library's minimums are written `-127i8 - 1`, `-32767i16 - 1`,
  `-2147483647i32 - 1` and `-9223372036854775807i64 - 1`.
  `const Annotated: U8 = 0 - 1` is now "could not infer all trait method
  arguments" instead of "constant value `-1` does not fit in `U8`".
- **Infinities go by bits, by the user's decision.** Written as
  `1.0f32 / 0.0f32`, `F32.Infinity` reached F32's own `/` impl, whose closure
  needs `Infinity`, a cycle in the standard library. `Lift` and the fold both
  write an infinity as `F32.from_bits (2139095040u32)`, and `lift_float` lost
  its `infinite` and `negative` parameters. Decision 4 says so.
- **`from_bits` moved above the float constants.** `F32.Infinity` is read
  while `std` initializes (`is_infinite` uses it), and its written
  `F32.from_bits (…)` came before the `from_bits` def: "binding is read
  before it is initialized". The evaluator wrote the intrinsic
  `__f32_from_bits`, which had no such order.
- **Negation is `0.0 - x`.** The cross-check also caught `-0.0`: ordinary code
  subtracts from zero, so it is positive zero, and the fold now does the
  same.
- **The standard library's constants can't be built.** Their libraries would
  need the companions that define them: `Infinity`'s needs `is_infinite`,
  which reads `Infinity`, and `I8`'s `-` isn't available to `I8.Min`'s
  library. So `STAPLE_CONSTANT_FAST_PATH=off`, which sends constants through
  the build for the cross-check, leaves the standard library on the fast
  path, and the cross-check writes its initializers in a user module. With
  the fast path off, a module's literal constants build as one library.
- **Cycles still go to the evaluator.** A fold that reaches its own `const`
  falls back to the evaluator, which reports "recursed too deeply", until
  task 7 makes it a stage error. With the fast path off, `const x = x + 1`
  builds and reports "unknown name `x`".
- **Some type errors move earlier.** A declined initializer builds, so the
  type checker reports it while the library compiles, during expansion:
  `F32.Pi + F64.Pi` is "expected `F32`, found `F64`" in place of the
  evaluator's "operator `+` cannot combine", and `const x: F64 = 1e999` is
  rejected before the program's own type check.
- Tests: `staple-cli/tests/compiled_macros.rs` adds
  `constants_folded_by_the_compiler_have_the_values_their_build_gives`, which
  runs a program of 64 constants (the standard library's 42 initializers and
  the corpus's shapes, each float printed as its bits) folded and with the
  fast path off, and compares the output, and
  `the_standard_library_builds_no_constant_library`, which checks with an
  empty cache that no constant entry runs. `fast_constants.rs` has a unit
  test of the `%g` text. `compiler.rs` and `number_literals.rs` read the new
  spellings and messages.

### Task 7: stages, cycles and captures

- **A computed `const`'s readiness is a hard stage step.** Under the compiled
  engine, `ensure_expression_ready` no longer counts as soft for a `const`,
  so an item still expanding that the initializer needs is a cycle. Before
  settling, it looks for the innermost such item on the stage stack and
  finds the shortest chain of references to it from the initializer, so the
  notes go through what links the cycle: `a`, `b` and `c` that need each
  other read "`b` is needed by `a`", "`c` … by `b`", "`a` … by `c`". The
  closure is transitive, so without that search the first item reached was
  `a` itself, and the note was "`a` is needed by `a`".
- **Each cycle is reported once.** Every member of a cycle finds it again
  when the walk reaches it, and a cycle through a macro was reported once in
  the macro's words and once in the constant's. The expander now remembers
  the members of each cycle it reported and skips one with the same members.
  This applies to macro cycles too.
- **A `const` waiting in its module's batch is no cycle.** The `const` that
  opens a batch is still on the stage stack while the others of its module
  are expanded ahead, and one of those may read it. Such a `const` is
  recorded as collected, and reaching it is not a cycle: the later library
  reads its value, as before.
- **The fast path's own cycle** (`const x = x + 1`) is now found by the stage
  check first. If the `const` was made ready where cycles are only recorded,
  the fold reports it with the same message instead of calling the evaluator.
- **A cycle through a macro keeps the macro wording.** In
  `macro m = … A …` with `const A: I32 = m 1`, expanding `A`'s initializer
  reaches `m` first, so the chain closes on `m`.
- **The server's messages take a subject.** `MacroClient::call` takes
  "macro `m`" or "constant `x`" rather than a bare name, so a timeout, a
  stack overflow, a panic, a crash or forwarded output names a constant as a
  constant.
- **Block-level constants are compiled.** Expansion now keeps the local
  scopes it is in: a function's and a match arm's pattern names, and a
  block's bindings, with each local `def` and `const` hoisted as name
  resolution does, but without a value. A block-level `const` is checked
  against them: a name bound to a folded local `const` is read through its
  value, and any other local is "a `const` initializer cannot use the local
  binding `n`", at the name. The scan that finds the names is the closure
  scanner's, so a lambda inside the initializer still binds its own
  parameters. A name a macro wrote is not checked, as it resolves where the
  macro is.
  - For the fast path, the names of local constants are replaced by their
    values (without the annotation's ascription, since a folded number
    carries its suffix). For a build, the initializer becomes
    `{ let a = value_of_a; …; e }`, so the library sees them without the
    block.
  - Each block-level `const` the fast path declines builds a library of its
    own. In the evaluator a block-level `const` couldn't read another, so
    reading an earlier one is new.
- **Block-level constants in manifests.** A manifest found a `const` only
  among its module's top-level items, so building a block-level one failed
  with "no macro declaration or `const`". A block-level `const` is now named
  `item.name` after the item it is written in (`total.c`), numbered among
  constants of the same name in the order they are written, as macro
  overloads are. Its stable key adds the number when it is not 0. Libraries
  are labelled with that name in the stats.
- **What happened before.** `const x: I32 = id x` built and failed with
  "unknown name `x`", `id b`/`id a` likewise; `const x = x + 1` gave the
  evaluator's "recursed too deeply"; a non-terminating initializer gave
  "macro `x` did not finish within 2 s"; and `const k: I32 = n + 1` in a
  function gave "compile-time name `n` is not available", or silently read
  an item `n` that the parameter shadows. A macro that reads a computed
  `const` already worked.
- Tests:
  - `compiler.rs`: `rejects_self_referential_const_bindings` now expects the
    cycle for the fast path's `x + 1` and for a computed `id x`;
    `constants_that_need_each_other_are_reported_as_one_cycle`;
    `a_block_level_constant_that_needs_its_own_function_is_a_cycle`;
    `a_block_level_constant_cannot_name_a_local` (a parameter shadowing an
    item, and a local `const` written later, with their lines and columns);
    `a_block_level_constant_reads_an_earlier_one`.
  - `compiled_macros.rs`: `a_macro_reads_a_computed_constant`;
    `a_constant_that_never_finishes_is_stopped_at_the_constant` (with
    `STAPLE_MACRO_TIMEOUT=1s`); and
    `block_level_constants_build_libraries_of_their_own`, which also checks
    that a warm rebuild loads the block-level libraries by their keys.
  - `macro_server.rs` and the client's unit tests pass the subject.


### Task 8: overflow

- **A switch per call, not a build mode.** Every closure library links the
  standard library's prebuilt macro-mode object, so a separate build of it
  for constants would have meant a second object and fingerprint. Instead
  `std.number` reads `__overflow_checks ()`:
  - in a library and the objects linked into it, a hidden byte,
    `__staple_overflow_checks`, defined in the library's own object;
  - each entry shim sets the byte before calling its entry, to 1 for a
    constant's entry and to 0 for a macro's, so the byte is never stale
    after a panic;
  - in a program it is `false`, so programs and their run time are
    unchanged apart from the location argument below.
- **The operators.** Each integer `Add`, `Subtract` and `Multiply`
  implementation calls the `__T_overflowing_*` intrinsic when the switch is
  on, and `check_overflow`, a `@track_caller` helper, panics with
  "arithmetic overflow". Prefix `-` on a signed integer is `0 - value`, so it
  checks too. `std.number` declares the overflowing intrinsics at module
  level for this, beside the companions' copies.
- **`@track_caller` on the operator traits.** Locations chain through
  `@track_caller` callers, so the panic names the user's operator: a `-n` in
  a function named the `-`, not `Neg`'s `0 - value`. The cost in programs is
  one constant location pointer per operator call. `String`'s `Add`
  inherits it too.
- **Polymorphic values.** The dictionary-passing emitter, which compiles a
  polymorphic value's implementation, rejected every `@track_caller` call,
  so the trait change broke polymorphic values that use `+`, `-`, `*` or
  prefix `-` (the quick tier's corpus and differential tests found it). By
  the user's decision it now accepts them: a direct call passes its own
  position, a forwarded location is unknown, and each trait dictionary's
  method pair holds the unknown location (`<unknown>:0:0`) for a
  `@track_caller` member, where it held null. A constant whose overflow
  has that location gets the error without the note.
  `an_overflow_through_a_polymorphic_value_names_no_place` checks both
  this and that a program still wraps. The hidden dictionary-passing
  lowering option, used only by the differential tests, used to keep a
  bounded generic static when it made a tracked call; it now runs it with
  dictionaries, so `dictionary_passing_tracked_trait_calls_name_no_place`
  expects the unknown location where a dictionary dispatches.
- **Wording.** The client's "constant `X` panicked: arithmetic overflow at
  F:L:C" becomes the two diagnostics of decision 11 at the initializer. The
  fast path stops at the operator and writes its location the same way, with
  `source_position_text`. A literal out of range with no operator, such as
  `const Big = 3_000_000_000`, is now declined by the fast path and left to
  the type checker, since it isn't an overflow.
- **What relied on wrapping.** An audit built ordinary programs with the
  switch forced on and ran the standard library's suites (`hash`, `rand`,
  `dict`, `string_operations`, `string_builder`, `iterator_operations`,
  `char`, `conversions`, `allocation`, `integer_operations`, `io`,
  `unique_gc`, `track_caller`, `large_arrays`). Fixed:
  - `wrapping_add`, `wrapping_subtract`, `wrapping_multiply` and
    `wrapping_negate` were written with the operators; they now use the
    overflowing intrinsics.
  - SipHash's rounds and length, SplitMix's steps, Lemire's threshold and
    the full-range span in `std.rand` now use `wrapping_*`.
  - The signed division and remainder guards' `right + 1 == 0` overflowed
    for `right == Max`, and the `MIN` test negated by wrapping; they use the
    wrapping intrinsics.
  - `unsigned_abs` negated `Min` by wrapping; it uses `wrapping_negate`.
  - The only hits left are `I8.pow 2 7` and `U8`'s, which the edge tests
    expect to wrap. `pow` and `abs` now say they overflow as `*` and prefix
    `-` do.
- **Macros still wrap.** A macro's entry turns the switch off, and
  `macro_arithmetic_still_wraps` checks it.
- Tests: `number_literals.rs` rewrites the four range errors to the new
  error and note, with the operator's column. `compiled_macros.rs` adds
  `an_overflow_while_computing_a_constant_is_reported_at_the_operator`
  (`+` in a function, and `-` on `I8.Min`), `macro_arithmetic_still_wraps`,
  and `constants_run_standard_library_code_that_wraps` (a string's SipHash,
  `Rng.seeded`'s first draw, `I32.Min / I32.Max` and `U8.wrapping_add` in
  constants, compared with their run-time values).
- `Staple.md` still says the operators wrap; task 12 updates it.

### Task 9: floats

- **The NaN mode follows the constant switch.** Task 8's switch now governs
  both checks, so it is renamed `__staple_constant_mode` (and
  `with_constant_switch`, `reads_constant_switch`). Code that reads it, the
  constant libraries and the standard library's prebuilt macro-mode object,
  checks each float operation's result while a constant is computed. Macros
  and programs keep the host's NaNs, and code that can't be a library
  doesn't check at all.
- **What each operation does** (`codegen/nans.rs`):
  - `+`, `-`, `*`, `/`, `%`, `sqrt`, `floor`, `ceil`, `trunc`, `round`,
    `round_even` and `mul_add`: a NaN result becomes the leftmost NaN
    operand, quieted, with its sign and payload, or the positive quiet NaN
    when no operand is a NaN. Decision 13 listed only `+`, `-`, `*`, `/`,
    `sqrt` and the conversions. The others follow the reference's general
    wording ("an operation on non-NaN operands … a NaN operand
    propagates").
  - `min` and `max` ignore a NaN operand, as the reference says, and give
    the left NaN, quieted, when both are. arm64's instruction gives a quiet
    NaN for a signaling operand instead: at run time `F64.min` of a
    signaling NaN and `1.0` is a NaN on this host, while the constant is
    `1.0`.
  - `abs` and `copysign` change only the sign, so they aren't checked.
  - `F32` to `F64` and back: a NaN keeps its sign and its payload's leading
    bits, quieted, built bit by bit. Both arm64 and x86-64 convert this way,
    but LLVM promises neither. The reference promises nothing for `F64` to
    `F32`; this just makes it the same everywhere.
- **The replacement is a cold branch.** The first version computed the
  replacement with selects on every operation, and it cost 58% on a
  float-only loop. A branch to a cold block, weighted as unlikely, leaves
  one compare and a branch on the common path.
- **Cost** (macOS arm64, release compiler): a constant that runs 50 million
  iterations of five float operations (`*`, `+`, `/`, `sqrt`, `floor`)
  takes about 918 ms with the checks and 837 ms without them, measured with
  a temporary switch since removed. That is about 10%, or 0.3 ns per
  operation. Building the library takes the same 2.0 s either way.
- **Tests.** `constants_give_the_reference_s_nans` (`compiled_macros.rs`)
  checks the reference's examples (`signaling + 1.0`, a negative NaN times
  `2.0`, `F64.sqrt (-1.0)`, `F64.abs` of a NaN, `0.0f32 / 0.0f32`, an
  `F32` signaling NaN times `2.0`) plus two NaN operands each way round,
  `min` with a signaling NaN, and a NaN converted each way, all by their
  bits.
- **Other hosts.** Only macOS arm64 was tested. Docker is installed here,
  but its daemon wasn't running, and there was no Linux or x86-64 machine.
  On arm64 the hardware already gives the reference's NaNs for everything
  but `min` and `max`, so this host checks the mode's logic more than its
  need. x86-64, whose generated NaN is negative, is the host that needs it.
- **Settled.** The build mode stays, and decision 13 now lists every
  operation above. An x86-64 run is still owed, once a host is available.

### Task 10: layout, target width and the language server

- **Layout queries.** `lower/macro_effects.rs` checks a constant's entry
  for calls of `MemLayout.of`, `array`, `stride` and `alignment` from code
  outside the standard library: "constant `Word` reaches `…word_size` ->
  `std.alloc.MemLayout.of`, a layout query, which a constant can't use: the
  compiler host's layouts need not be the target's". `__size_of` and
  `__align_of` are `pub(package)`, so user code can only reach them through
  those four. `extend` only combines layouts it is given, so it isn't one.
  Macros may still query layouts. A constant that reaches a forbidden
  function now says "constant" where it said "macro".
- **The target's pointer width reaches lowering.** `Lowerer::with_pointer_width`
  takes it from the target triple (`target_pointer_width`, from LLVM's data
  layout), and `staple compile` and `staple build` pass it. Lowering checked
  every `USize` and `ISize` literal at 64 bits before, so for
  `--target i686-unknown-linux-gnu`, `let x: USize = 5000000000` compiled
  silently to 705032704. The user chose to check every literal against the
  target, so this is now "does not fit in `USize`". A lifted constant is a
  suffixed literal and gets the same check. `check` and `run` take no
  `--target`, so they check at the host's width.
- **A lifted value is reported at its `const`.** The text a `Lift` impl
  reads back has no source file, so an error in it said "line 1, column 1".
  Freshening a constant's value now gives such nodes the initializer's span.
- **The language server** reports "constant `Area` is being compiled" as
  information at the initializer when its library isn't built, and leaves
  the initializer as written. The standard library's own macro library
  (`if`, used by its `Lift` impls) can be what is still building. That
  failure surfaced as "macro `if` is being compiled" at the initializer, so
  it is reported as the constant's too. Until the new library is built, an
  edited constant computes with the newest library for its key, as a macro
  does.
- **Tests.**
  - `compiled_macros.rs`: `a_constant_string_built_by_concatenation_folds`;
    `a_constant_cannot_query_a_layout`;
    `a_pointer_width_constant_is_checked_against_the_target`, which builds
    for the host and for `i686-unknown-linux-gnu` (LLVM IR only, so no
    32-bit linker or runtime is needed), a constant and a plain literal.
  - `lsp/mod.rs`: `a_constant_is_left_as_written_until_its_library_is_built`.
    It checks the information diagnostic, the build, an overflowing edit
    computed with the old library, and the overflow error once the new
    library is built.

### Task 11: comparison

- **Constants compare by value.** `staple expand --tree-dump` writes each
  folded `const`, at the top level, in submodules and in function bodies'
  blocks, as one name that says its value
  (`macro_runtime/canonical/constants.rs`): `const value I32 49`,
  `F32 0x40200000 (2.5)`, `Some(U8 9)`, `(U8 1, F64 …)`. Integers carry their
  type, from the suffix, the ascription or the annotation, or `I32` when
  untyped; floats carry their type and bits. The evaluator's
  `__f32_from_bits N`, a lifted `F32.from_bits (Nu32)`, `0 - 5`, `-5i32` and
  `1.0f64 / 0.0f64` all reduce to the same value. An initializer of any
  other shape is left as written and still compared by spelling.
  `canonical.rs` tests both engines' spellings of five values.
- **The inputs.** The integration tests' sources were dumped again (1947
  programs, since tasks 8 to 10 changed test files). 47 inputs have a
  `const`: `stdlib/number/types.sta` and 46 test programs. The examples,
  the fixtures and the corpus have none.
- **Every constant both engines fold has the same value.** 29 of the 47
  inputs match outright. The other 18 differ only where at least one engine
  reports an error, and each is a difference recorded earlier:
  - overflow at the operator instead of "constant value `N` does not fit"
    (decision 11): `034ed66b`, `74350d92`, `7ebd6d3e`, `dc4e4e1f`;
  - the cycle error instead of "recursed too deeply" (decision 9):
    `2d50cfe1`, `46c6ffd5`, `4857c508`, `ad481ce8`;
  - `USize.count_ones 255` folds instead of "cannot fold a pointer-width
    integer operation" (decision 12): `63f976c5`;
  - the type checker's errors from a built initializer (task 6):
    `F32.Pi + F64.Pi` (`6ff6b73b`), `const x: F64 = 1e999` (`8180b0fa`,
    which the evaluator folded to an infinity), `const Annotated: U8 = 0 - 1`
    (`7ee42155`), and `1u8 + 1u16` (`e1130598`, the same message at the
    `U16` operand rather than the operator);
  - an annotation mismatch, `const Narrow: I16 = square 3`, an error the
    evaluator didn't report (task 5): `d5c4091b`;
  - block-level constants (task 7): one that reads an enclosing block's
    `const` now folds (`0156d68f`), and a parameter used in an initializer
    is "cannot use the local binding" (`a0756154`);
  - a function value is the `Lift` error (task 4): `b36a481a`;
  - `await` is the type checker's error (task 4): `ebe4c859`.
- No input reports "could not be run as compiled code".

### Task 12: language reference

- `Staple.md`'s `const` section is rewritten in four parts: what a constant
  can hold (`Lift`, the ascription), integer types and overflow (the default
  `I32`, the overflow error and note, the target-width check), floats (the NaN
  promise), and order, cycles and limits (the cycle error, the server's
  limits, effects, layout queries, block-level constants, the language
  server).
- A new "Lifting values with `Lift`" subsection, after `Parse` in the macro
  section, gives the trait, the table of spellings, the standard library's
  implementations, `@derive_lift` and the impl rule.
- Each example and quoted diagnostic was run. Some initializers didn't work
  as first written:
  - `const Under: U8 = 0 - 1` reports the type checker's "could not infer
    all trait method arguments", the `7ee42155` difference Task 11 recorded.
    The reference uses `const Next = 255u8 + 1u8` instead.
  - `-128i8` is rejected as in ordinary code, so negative examples are
    written `-127i8 - 1`.
- **The impl rule is checked when compile-time code reaches the impl.** An
  `impl Lift` for a type with a `Drop` impl that no macro or constant uses is
  dropped with the other compile-time code and never reported. A constant of
  that type reports it. The reference says so.
- **`staple expand` prints a lifted slotted product with commas.**
  `Lift.lift` of `(1u8; 2u8)` prints as `(1u8, 2u8)`, but its type is still
  slotted: a `(U8, U8)` target rejects it with "expected `(U8 ^ 2)`, found
  `(U8 ^ 2;)`". Only the printing is off; values and types are unaffected.
- `fibonacci` in the `const` section now branches with `if`, not a `Bool`
  `match`.

### Task 13: close out

- No code changed after Task 11, so its full run is the close-out run.
- **One evaluator path is left with compiled code.** `evaluate_constants` is
  the fallback when no backend is active or `std.syntax` isn't loaded. Under
  the compiled engine that is only a program without the standard library,
  which has no `Lift` to build against. It goes with the interpreter.
- **Measurements not taken.** The library build and call times for one and
  for 20 constants, and B1–B3, were not measured. The standard library builds
  no constant library (`the_standard_library_builds_no_constant_library`),
  so macros' warm costs have no new constant work.
