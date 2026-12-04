# Staged macro compilation, Phase 5: switch over

Breakdown of Phase 5 in [`staged-macro-compilation.md`](staged-macro-compilation.md).
Line references are against `docs/staged-macro-plan` at `3534a88f`
(2026-11-25), the end of Phase 4.

Phase 4 made compiled macros work end to end behind a hidden
`--macro-engine=compiled`, and the engines agree on 1902 of 2034 inputs. Phase 5
makes compiled the default everywhere `staple` expands macros:

- the command line;
- the language server;
- the compiler's own test suite.

The interpreter stays reachable through `--macro-engine=interp` until Phase 6
deletes it.

Before the switch:

- every difference between the engines is either fixed or written down as an
  intended language change;
- the compiled engine is about as fast as the interpreter on a warm cache;
- the language server can build libraries without blocking analysis.

## Rules for the implementor

- **Keep the status section of this file up to date.** Each time you finish a
  task, find a blocker or measure something, update
  [Implementation status](#implementation-status) in the same commit. Mark the
  task done, partly done or blocked, add the commit, and write down what you
  found. Anything that changes the plan goes in [Findings](#findings). When the
  phase ends, update the Phase 5 section of the umbrella plan with a short
  status paragraph, and change Phase 6 where the findings disagree with it.
- Commit everything to `docs/staged-macro-plan`, with no pull requests. A task
  can take several commits, but the tests pass after each one.
- Don't refer to the plan files or phase numbers in the code and
  documentation, except from the plan files themselves.
- Don't run `staple fmt` (see `AGENTS.md`), and don't use its output in tests.
- Until task 12 switches the default, interpreter expansion must not change.
  Run `scripts/compare-expansion.py` against the start of the phase after every
  task that touches the expander or the standard library, and explain every
  difference in Findings.
- `scripts/check-macro-closures.py --mode all` stays clean after every commit
  that touches the expander or the standard library.
- Run `scripts/compare-engines.py` after every task that touches either engine,
  the standard library or test sources, and keep its count in the status
  table. Run the standard library's entries one at a time until task 10 fixes
  concurrent builds.
- Check with `scripts/verify.sh`, which runs the tests alongside the
  comparisons:
  - `verify.sh quick --only REGEX` for a fix within a task or after a review:
    the tests, the expansion comparison, the closure check when the expander
    or the standard library changed, and the engine comparison on the inputs
    the change touches.
  - `verify.sh full` when a task is done: everything, with the engine
    comparison on every input. The status table records its results.
- Each language decision below is a proposal for the user to confirm before it
  is implemented. If the user changes one, update the decision here first.
- Don't add `when` to code in `when`'s own closure: such a use is a stage cycle,
  which expansion reports. Write it as an `if … else if` chain. `if`, `for` and
  `while` are templates and can go anywhere.
- Work on macOS and Linux. Other hosts keep the interpreter as their default,
  and `staple` says so when `--macro-engine=compiled` is given there.

## What already exists

All of these were read from the source at `3534a88f`.

- **The engine flag.** `--macro-engine=interp|compiled` is parsed in
  `staple-cli/src/compile.rs` and `package.rs`, and defaults to `Interp`
  (`package.rs:142`, `compile.rs:624`). `run_with_macro_engine`
  (`compile.rs:1019`) installs `CliMacroBackend` (`staple-cli/src/macro_backend.rs`)
  for the duration of a command.
- **The backend lives in the CLI.** The `MacroBackend` trait is in
  `macro_expand/compiled_call.rs:111`. Its only real implementation, with the
  cache (`staple-cli/src/cache.rs`), the linker and the server client, is in
  `staple-cli`. Code that calls `NameResolver` directly installs no backend, so
  it expands with the interpreter. That includes the compiler's own tests and
  the language server (`staple-cli/src/lsp/mod.rs:686`).
- **Strict mode.** With the compiled engine, a call the compiled code couldn't
  take reports ``internal error: macro `m` could not be run as compiled code``
  (`refuse_interpreter`, `macro_expand.rs:5858`). A macro with an omitted
  parameter type gets no entry function (`check_program.rs:1259`), so it
  always falls back to the interpreter. `Staple.md` says an omitted parameter
  type means `SyntaxNode`, and its `choose` example (`Staple.md:93`) omits
  them. About 13 of the integration tests' sources do too.
- **The comparison.** `scripts/compare-engines.py` expands and checks each input
  with both engines (`staple expand --tree-dump`, `staple check`). With
  `--dump-tests` it also covers every source the compiler's integration tests
  load. The standard library, examples, fixtures and corpus match (232/232).
  1857 of 1989 test sources match.
- **The remaining differences (Phase 4, task 12).** None is an engine bug:
  - 25 macros with a `parse_quote` that nothing gives a type, such as an
    unannotated binding. The interpreter takes the type from the call, and
    compiled code can't.
  - 11 ownership errors, which compiled builds enforce by design.
  - Macro code that is only valid dynamically: refutable `let Ok x = …`, `move`
    markers that don't match the annotation, `std.syntax` types used without an
    import, match arms with different result types, a juxtaposed `error_at`.
  - Different wording: a missing trait reads `no trait implementation …`, a
    panic adds the macro's source position, and stage cycles can be reached in
    another order.
  - Four that only the interpreter rejects: a bare `Sequence` or `Separated`
    splice, and `Syntax` as a `parse_quote` context.
- **Cost.** Phase 4's measurements, macOS on an Apple M2:

  | | Interpreter | Compiled |
  |---|---|---|
  | B1, warm | 0.33 s | 0.56 s |
  | B2, warm | 0.34 s | 0.61 s |
  | B3, warm | 0.81 s | 1.27 s |
  | One `if` call (561 calls) | 110 µs | 383 µs |
  | One closure library | – | 3.6–4.3 s (type check about 1.2 s, lower about 1.7 s) |
  | Cold standard library | – | about 57 s |

  About a third of an `if` call is the server's work, and half of that is
  rebuilding the fragment's position: `stream_prefix` (`wire.rs:780`) pads the
  slice with filler tokens, and the parser intrinsics then rebuild text and
  line tables from the start of the file.
- **Known faults.**
  - An `O1` package library lost a `Sequence`'s elements in a later call,
    probably through derived pointers the conservative stack scan misses.
    Libraries are built at `O0`.
  - Two builds of one package prune each other's libraries
    (`prune_stale`, `cache.rs:460`).
  - A crashing macro's report ends in an empty forwarded line.
  - A cycle between two type definitions names either type from run to run.
  - `derive_eq::derives_compose_in_every_order_and_preserve_docs` fails under the
    interpreter with a `when` stage cycle in `std.string`.
- **What the language server needs (Phase 4, task 14).**
  - Closure libraries are built synchronously inside expansion.
  - A server never unloads a library.
  - Manifests key entries by package, module path, macro and overload, so an
    older library can still be found by key.
  - A failed build leaves that macro's invocations unexpanded, and the rest of
    the file is still analyzed.
- **`if` and `when` are not templates.** Phase 1 kept them as ordinary macros
  because the self-calling template form needed sequence splices in expression
  position. Plain `$rest` now splices a sequence anywhere in compiled code, and
  in the interpreter outside item and type-parameter lists only through raw
  quotations.

## Decisions for this phase

1. **The backend moves into `staple-compiler`.** Phase 6 needs every
   `NameResolver` user to expand without the interpreter, including the
   compiler's tests and the language server. So the library build, its cache
   and the server client move from `staple-cli` into a compiler module
   (`macro_build`), and the engine becomes an option of `NameResolver`.
   - The CLI only configures it: cache roots, the server executable and the
     engine.
   - The server stays `staple __macro-server`. The compiler's tests find it
     through a small binary target in `staple-compiler` that calls the same
     `macro_runtime::server` code, or through `STAPLE_MACRO_SERVER`.
   - The fingerprint code in `cache.rs` moves with the backend. The object
     cache that normal incremental builds use moves too, rather than being
     split across two crates.
2. **A macro's result type is inferred from its body, as a function's is, and
   every `parse_quote` needs a contextual type** (language decision). An
   unannotated macro is valid exactly where an unannotated function would be. A
   `parse_quote`, `Parse.parse` or `Parse.parse_all` whose target type nothing
   outside it determines is rejected, including when it is the macro's whole
   body. The interpreter's fallback that takes the type from the call site goes,
   and so does the rule, in both engines, that a whole-body `parse_quote` gives
   the macro the type its template parses as.
   - Valid:
     - `macro identity = expr: Expr => expr`, whose result is `Expr`, as for the
       same function;
     - `macro bare: Expr -> Expr = expr => parse_quote { $expr + 1 }` and
       `macro bare = expr: Expr => Expr :: parse_quote { $expr + 1 }`, where
       the declared result or the ascription gives the type.
   - Rejected:
     - `macro bare = expr: Expr => parse_quote { $expr + 1 }`. Both engines
       accept it at `3534a88f`, by reading the template's shape: an expression
       gives `Expr`, one item `Item`, several `Sequence<Item>`. That guess is
       wrong without warning for a bare splice (`x: Item => parse_quote { $x }`
       gives `Expr`), for types and patterns (`parse_quote { Some(value) }` is
       never a pattern), and when an item is added (`Item` becomes
       `Sequence<Item>` at every call site). It also stops applying as soon as
       the quote moves into a block. The same body in an unannotated function
       is already rejected.
     - `let result = parse_quote { $expr + 1 }; result`. Nothing gives the
       binding a type. The compiled engine rejects it at `3534a88f`, and the
       interpreter accepts it.
     - `Parse.parse_all (quote { … })` with no target. Both engines reject it
       today, with different wording.
   - `Staple.md` already says this for helpers ("a `parse_quote` reached with
     no contextual type at all … is rejected"); it now holds for macros too.
     The interpreter's call-site fallback made 25 sources work, and the shape
     rule more; all of them change.
   - The diagnostic names the fixes it already lists for `parse_quote`: annotate
     the binding, use `T :: expression`, or declare the macro's result type. It
     reads the same under both engines.

3. **Macro code follows the ordinary rules, and the sources that relied on the
   interpreter are fixed.** Refutable `let`, `move` markers that disagree with
   the annotation, unimported `std.syntax` types and arms with different types
   are errors in run-time code, and they become errors in macro code too. This
   isn't a new decision: Phase 2 already held closures to the ordinary rules,
   behind an opt-in check. Fix each affected test source. A test that exists
   to show the interpreter accepting such code changes to expect the error.
4. **A macro parameter must have a type** (language change). The type comes
   from the macro's annotation or from the parameter itself:
   - `macro identity: Expr -> Expr = expr => expr` and
     `macro identity = expr: Expr => expr` are valid;
   - `macro identity = expr => expr` is rejected under both engines.

   This replaces `Staple.md`'s rule that an omitted parameter type means
   `SyntaxNode`. Every macro then has an entry function, so strict mode's
   ``could not be run as compiled code`` is a compiler bug wherever it
   appears, and the comparison checks that no input produces it.
5. **The compiled engine's wording is the wording** (language decision). Macro
   code is checked by the ordinary type checker, so its diagnostics read like
   any other code's.
   - Tests that assert the interpreter's wording change to the compiled
     wording.
   - A panic keeps the macro's source position, since it locates the panic in
     the macro.
   - Stage-cycle diagnostics must be deterministic. Which item a cycle names
     follows a fixed order, such as source order, not hash order.
6. **Performance gates the switch.** Before task 12 changes the default, warm
   B1–B3 with the compiled engine must be within 25% of the interpreter, and a
   closure library must build in under 2 s on the development machine.
   - If a target can't be reached, record why in Findings and ask the user
     whether to switch anyway. Don't loosen the target silently.
   - Cold standard-library builds are not gated, because the install script
     prebuilds them. A build without prebuilt objects
     (`STAPLE_INSTALL_OBJECTS=0`) prints one line saying it is building the
     standard library's macros.
7. **`if` and `when` become templates if the interpreter can expand them the same
   way.** They are 561 and 119 of the calls in Phase 4's measurements, and a
   template expands in the parent with no server call. Phase 1's preferred form
   is an overloaded template that expands to a call of itself on the remaining
   arguments.
   - Try it first. If the interpreter can't splice the remaining arguments in
     expression position, extend its raw-quotation path to do so (Phase 3,
     task 7, did the same for item lists). If that isn't small, keep them
     compiled and record why.
   - Their diagnostics, such as a missing branch after `else`, must not
     change.
   - **Decided in task 6:** `if` becomes a template, and `when` stays an
     ordinary macro.
     - A macro may expand to a call of itself. The undocumented guard that
       reported this as "recursive macro expansion" is removed for
       function-style macros, and the nesting limit of 128 stops a macro that
       never finishes. The modifier guard stays.
     - `when` can't split off its first clause: a delimiter's contents can't
       be fixed slots followed by a trailing `Separated`. Extending the
       parameter grammar for it was considered and not chosen.
8. **Pruning keeps libraries another process may be using.** A build deletes a
   library only if it is neither one of the current fingerprints nor used in
   the last 24 hours. Loading a library updates its modification time.
   - This avoids lock files, which the command line and an editor would both
     have to honor.
   - Replacing a library is already an atomic rename, so a reader never sees a
     half-written file.
9. **The language server never builds a library during analysis.**
   - When a macro's library is missing or stale, analysis uses the newest
     library for that macro's stable key, if there is one. Otherwise the macro's
     invocations stay unexpanded, with an information diagnostic saying the
     macro is being compiled.
   - A background worker builds the missing libraries one at a time. It starts
     500 ms after the last edit and drops builds a newer edit has made stale.
     When a build finishes, the open documents are analyzed again.
   - A build failure is reported as a diagnostic at the macro, and its
     invocations stay unexpanded, as on the command line.
   - The server process is restarted after 64 library loads, instead of adding
     an unload message. A restart costs 10–13 ms, plus about 1 ms per library
     reloaded.
10. **`--macro-engine=interp` stays, hidden, until Phase 6.** The umbrella plan
    keeps the interpreter for one release cycle as an escape hatch. The flag
    is mentioned in the release notes, not in `staple --help`. The language
    server takes the same choice from its initialization options.
11. **The `O1` fault is investigated but doesn't block the switch.** No
    optimization level made calls faster (Phase 4, task 11). So libraries stay
    at `O0` until the fault is found. The fault may be a collector bug that
    optimized run-time code would hit too, so it gets a bounded
    investigation of its own (task 14), with stop conditions instead of a
    fixed time.

12. **The standard library uses `if` and `when` again, and its derives stay
    hand-written** (decided). This branch removed both to break stage cycles:
    - Phase 1 hand-wrote the `Eq`, `Hash` and `Debug` impls of `True`, `False`,
      `None`, `Some`, `Ok` and `Ordering`, and wrote `Ordering` and
      `ConversionError` out without `typegroup`.
    - Phase 4 rewrote `if` and `when`, and `for` and `while` next to them, with
      `match` and `loop` in 15 files. These include `std.syntax`, `char`,
      `number` and `string`.

    **`if`, `when`, `for` and `while` come back once `if` and `when` are
    templates** (Decision 7). A template has no closure and is never compiled,
    so a use of it can't close a cycle, wherever it is. Then every rewritten
    use is restored, and the rule against flow macros in the syntax runtime
    goes. If `if` and `when` stay compiled, a use inside their own closure is a
    real cycle. Only uses outside it come back, and the rule stays.

    Task 6 made `if` a template and kept `when` an ordinary macro (Decision
    7). So every rewritten `if`, `for` and `while` comes back, a `when` comes
    back only outside `when`'s closure, and the rule stays for `when` alone.

    **The derives and `typegroup` stay off the types Phase 1 wrote by hand.**
    - A derive can't go on a type in its own closure, since the macro can't run
      before the item it modifies exists. The derive code uses `True`, `False`,
      `None`, `Some` and `Ok`.
    - `Ordering` and `ConversionError` aren't used by the derive code, but a
      closure takes every impl of a trait it holds for every type it holds. So
      restoring `@all(@derive_eq, @derive_hash) typegroup Ordering` still makes
      `Ordering` part of `@derive_eq`'s closure, and expansion reports a cycle.
    - Leaving such generated impls out of a closure optimistically was
      considered and dropped. It would make closures stop being a safe
      over-approximation, and it needs a cycle diagnostic mapped from a type
      error in both engines, for the sake of two types. Computing closures from
      checked code, with only the impls the type checker selects, would remove
      the over-reach properly. It is left for later (umbrella plan, open
      questions).

13. **A modifier's explicit argument is the whole parenthesized group**
    (language decision). A modifier declared `(Parenthesized<X>; Item) -> …`
    receives a `Parenthesized<X>`, as any macro's `Parenthesized<X>` parameter
    does, and its body takes the contents out with `Parenthesized (x)`:

    ```staple
    macro @typed: (Parenthesized<Type>; Item) -> Item = (argument; _) => {
        let Parenthesized (ty) = Clone.clone argument
        parse_quote { let typed: $ty = 1 }
    }
    ```

    The argument is borrowed, as every parameter not declared `move` is, so
    the body clones it to take the contents out.

    - At `3534a88f` the engines disagree. The interpreter binds the contents
      (`ty` is the `Type` `I32` for `@typed(I32)`), while the closure check and
      compiled calls type the parameter as the group. Task 4 first made both
      bind the contents; that is reverted.
    - `Staple.md` declares the argument `Parenthesized` "matching how every
      other delimited macro argument is declared", so the parameter's type is
      the annotation's, with no modifier-only exception.
    - An unannotated modifier types its argument on the parameter, as
      `(value: Parenthesized<Expr>; item: Item)`. The interpreter no longer
      wraps a bare `value: Expr` in `Parenthesized` for it.
    - Every modifier with an argument and a body unwraps it: the test sources,
      the `examples` and harness modifiers, and `Staple.md`'s `@replace`
      example. `std.annotation`'s `@doc` and `@feature` have no body, so they
      don't change.

## Tasks

Tasks 1 to 6 close the differences between the engines. Task 7 gives the
standard library `if` and `when` back. Tasks 8 to 10 make the compiled engine
fast and safe to share. Task 11 moves the backend into the compiler. Task 12
switches the default. Task 13 is the language server, and tasks 14 to 16 finish
the phase.

### 1. A clean baseline

- Fix `derive_eq::derives_compose_in_every_order_and_preserve_docs`, which fails
  under the interpreter with a `when` stage cycle in `std.string`. Find which
  change caused it (Phase 4 rewrote `std` modules without `if` in task 6) and
  record it in Findings.
- Make the cycle between two type definitions name the same type on every run.
- Drop the empty forwarded line from a crashing macro's report.
- Done when `cargo test --release --workspace` passes with no failures, and
  `compare-engines.py` gives the same result on two runs.

### 2. Every macro has an entry function

- Implement Decision 4. A macro parameter with no type, from neither the
  macro's annotation nor the parameter, is an error under both engines, at the
  parameter. The diagnostic names both fixes: annotate the macro, or give the
  parameter a type.
- Update every source the error finds: `Staple.md`'s `choose` example, the
  integration tests' sources, and any standard-library or example macro. Use
  the type the parameter actually reads, usually `Expr`, not `SyntaxNode` by
  rote. A test that exists to show an untyped parameter changes to expect the
  error. Record the count in Findings.
- Remove the interpreter's `SyntaxNode` default for untyped parameters, and the
  entry-function exception for them (`check_program.rs:1259`).
- Make `compare-engines.py` count ``could not be run as compiled code`` and fail
  when it is non-zero. Fix every case it finds.
- Tests: `identity` with an annotation and with a typed parameter runs compiled;
  an untyped parameter, alone or mixed with typed ones, is rejected by both
  engines with the same diagnostic.

### 3. `parse_quote` without a contextual type

- Implement Decision 2. Remove the interpreter's call-site fallback, so the
  interpreter rejects what the compiled engine rejects, and remove the
  whole-body `parse_quote` shape rule from both engines. Use one diagnostic for
  both engines, worded as `parse_quote`'s existing one.
- Update the 25 test sources, the sources the shape rule made work, and any
  standard-library or example macro the error finds, by annotating the
  binding, adding `T ::` or declaring the macro's result type.
  Record which fix each needed in Findings.
- Tests:
  - an unannotated macro returning a parameter (`identity`) is accepted by
    both engines;
  - an unannotated macro whose whole body is a `parse_quote` (`bare`), a bare
    splice (`x: Item => parse_quote { $x }`), an unannotated binding of
    `parse_quote`, and `Parse.parse_all` with no target are rejected by both
    engines with the same diagnostic;
  - each of the three fixes the diagnostic names makes the macro valid.

### 4. Macro code under the ordinary rules

- Under the interpreter, run the closure check by default, as an error. This
  removes the last place where an invalid macro is accepted, and makes the
  engines agree before the switch. If the check makes interpreter builds
  noticeably slower, record the cost and run it only with the compiled engine
  instead.
- Fix the test sources that relied on the interpreter (Decision 3). Group the
  changes by kind in Findings.
- Enforce syntax ownership under both engines. Phase 3 made it part of the
  check.
- Change test expectations to the compiled wording (Decision 5), and make stage
  cycles deterministic.
- Bind a modifier's explicit argument as the whole group under both engines
  (Decision 13), and unwrap it in every modifier that takes one.
- Done when `compare-engines.py` reports only differences that Findings lists
  as intended (the interpreter alone rejecting an input, different wording
  for an input both engines reject, or each engine's own loop limit) or hands
  to task 5 as compiled-engine faults. The plan first expected only the four
  inputs that only the interpreter rejects (a bare `Sequence` or `Separated`
  splice, and `Syntax` as a `parse_quote` context); the comparison found 17
  intended differences and 7 faults.

### 5. Compiled-engine faults the comparison found

Task 4's comparison left seven inputs where compiled code gets a macro wrong
and the interpreter gets it right. Each would reach users once task 12 makes
compiled code the default, so they are fixed before the switch:

- A documented declaration that a compiled macro rebuilds, with
  `Clone.clone` or through a `typegroup`, loses its docs (four inputs). The
  argument carries the docs; the rebuilt `Item` drops them. Make a rebuilt item
  keep the docs its parts carry, as the interpreter does.
- An `Ident` whose spelling isn't a valid identifier panics in the macro
  server's Rust code (`intrinsics.rs`, `ident_syntax`). It must report a
  diagnostic at the macro call, worded as the interpreter's.
- `macro refuse = value: Expr => compile_error "…"` fails to lower, with
  internal errors. A macro whose body is a `compile_error` must compile and
  report its message when called.
- Splicing a `TypeParameters` header before `wrap pub $argument` loses the
  `wrap`. The spliced declaration must keep every part.

For each fault, add a test that fails before the fix, under both engines
where the interpreter can run it (the ignored compiled-engine tests in
`staple-cli/tests/compiled_macros.rs`, run by `test-macro-libraries.sh`).
Done when `compare-engines.py` reports none of the seven, and only the
17 differences task 4's Findings list as intended remain, plus the location of
an invalid `Ident`'s error, which task 5's Findings record as intended.

### 6. `if` and `when` as templates

- Follow Decision 7. Write each as overloads that expand to a call of themselves
  on the remaining arguments. Keep `compile_error` for the missing-branch cases.
- Check that every diagnostic the two macros give is unchanged, and that the
  standard library still has no stage cycles.
- Measure B1 and B3 under both engines before and after.

### 7. `if` and `when` back in the standard library

- This needs task 6. If `if` and `when` became templates, restore every use this
  branch rewrote.
  - Take the old text from `main`, as it was before the rewrite (`git diff
    $(git merge-base HEAD main) HEAD -- stdlib`), and keep any later change to
    the same lines.
  - Then drop the implementor rule about flow macros in the syntax runtime,
    in this plan and in any code comment that states it.
- If they stayed compiled, restore only the uses outside their closures. Record
  which uses stayed rewritten and why.
- Task 6 made only `if` a template. Restore every `if`, `for` and `while`, and
  each `when` outside `when`'s closure. Narrow the implementor rule to `when`
  instead of dropping it.
- Check three things:
  - the standard library has no stage cycles under either engine;
  - its expansion is the same under both engines;
  - B1 and B3 don't get slower.

  The expansion comparison against the start of the phase will show the
  restored files. Explain them in Findings.

### 8. Call cost

- Let the parser start at a given offset, line and column, instead of padding a
  fragment with `stream_prefix`. Make the parser intrinsics keep the fragment's
  own line table, rather than rebuilding text from the start of the file.
- Profile what is left of a warm call on both sides, and remove the largest
  costs: argument trees, encoding, result reading.
- Profile the fixed cost of a warm run. B1 builds nothing and still takes 0.56 s
  against 0.33 s.
- Record per-call and B1–B3 figures after each change, against Decision 6's
  target.

### 9. Closure-library build cost

- A closure library spends about 1.2 s type-checking and 1.7 s lowering, most of
  it on code the closure doesn't own. Find what lowering seeds beyond the closure
  (Phase 0 found it seeds every non-generic template), and lower only what the
  entry functions reach.
- Check whether the type check repeats work its dependencies' macro-mode objects
  already did, and record what could be cached.
- Target: under 2 s per closure library (Decision 6). Record each step's time
  before and after, using `STAPLE_MACRO_STATS`.

### 10. Pruning and concurrent builds

- Implement Decision 8. A build doesn't delete a library that is current, or that
  was loaded in the last 24 hours. Loading a library updates its modification
  time.
- Tests:
  - two processes build and load the same package at once;
  - a library loaded by one process survives another process's prune;
  - a stale library older than the limit is removed.
- Then run `compare-engines.py` on the standard library's entries in parallel.

### 11. The backend in the compiler

- Move `CliMacroBackend`, the cache, the linker invocation and the server client
  into `staple-compiler`, as Decision 1 says. Give `NameResolver` an engine option.
  The CLI keeps argument parsing and passes its configuration.
- Make the server reachable from the compiler's tests (Decision 1). Tests share
  one cache directory per run, under `target/`, so the standard library's
  package library is built once per test run, or taken from the prebuilt
  installation.
- Measure the compiler's test suite with the compiled engine. If it takes more
  than twice as long as with the interpreter, find which tests build libraries
  and why, and record it. Many tests may share one macro, and a library is
  cached by its closure.

### 11a. Closure-library build time

Added after task 12's check found a closure library still takes 2.77 s, over
Decision 6's 2 s (the user's decision: work on it before switching).

- Each library type-checks about 850 to 1,150 standard library items, mostly
  numeric `Convert`, `TryConvert` and `Parse` implementations that the closure
  scan, which has no types, can't prune. There is no checked interface of the
  standard library to check against instead, so reduce the work that scales
  with those items:
  - The fingerprint (0.40 s) hashes the whole check program. Hash only the
    closure items of the program's own packages; a dependency's items are
    covered by its own fingerprint.
  - Ownership (0.22 s) and effects (0.23 s) check standard library bodies that
    passed both when their package was built. Skip them for prebuilt
    dependency packages if lowering doesn't need their results; find out
    first, and drop this step if it does.
  - Lowering's snapshot of the typed program (0.27 s) covers the whole check
    program. Snapshot only what the entry functions reach.
- Record each step's time with `STAPLE_MACRO_STATS`, on the scratch input task
  9 used. If the library is still over 2 s, record why and ask the user before
  task 12 switches the default.

### 12. Switch the default

- Check Decision 6's targets, and that tasks 1 to 11a are done. If a target isn't
  met, stop and ask the user (Decision 6).
- Make `compiled` the default for every command, for `NameResolver` and for the
  compiler's tests. Keep `--macro-engine=interp` hidden (Decision 10).
- `scripts/compare-expansion.py` and `scripts/check-macro-closures.py` now run
  with the compiled engine. Record a new baseline for the comparison, and keep a
  way to run it with the interpreter until Phase 6.
- Run the full comparison, the closure check and the workspace tests with the
  new default, and record the results.

### 12a. Language server profile

The language server is slow with the interpreter already. Measure where an
edit's time goes before task 13 changes the macro path.

- Time each phase of one analysis (loading, macro expansion, name resolution,
  the type check, and building the hover, completion, definition and semantic
  indexes) for an edit to a few representative files: a small example, a
  large example, a file that uses many macros, and a standard library file.
  Time a hover and a completion request too.
- Use release builds, warm, best of 5, with the interpreter as the language
  server uses it now.
- Record the results in Measurements as task 13's baseline.
- If one phase that doesn't depend on the macro engine takes most of the time
  (for example, checking the whole standard library again on every edit), ask
  the user whether to fix it before task 13. Otherwise go on to task 13.

### 12b. Language server: contained fixes

The user chose to fix the costs task 12a found that don't depend on the macro
engine before task 13. This task takes the ones that need no design change.

- Make storing results linear in the file's size: compute the text change once
  per edit instead of once per reference, and find token positions with a
  line index instead of scanning from the start of the file.
- Make the completion index's per-pipe checker cheap: don't clone the checker's
  state for each pipe expression.
- Cut the copies of the resolved and typed program kept for the next edit, and
  the recovery clone in `resolve_program_recovering`, where they aren't needed.
- Debounce analysis: an edit followed by another within a short delay is not
  analyzed; requests are answered from the last analysis meanwhile, and a
  request that needs the current text waits for it.
- Behavior stays the same: the language server's tests pass unchanged, except
  ones that assume one analysis per edit.
- Measure again with task 12a's method and record the results.

### 12c. Language server: the checked standard library

Every edit type-checks the standard library again (about 730 ms). Design how
analysis reuses the standard library's checked state between edits, and ask
the user before implementing it.

**Where the time goes.** After task 12b, a 3-line file's edit spends nearly
all its 1.33 s on the standard library: loading 100 ms, macro expansion
270 ms, the rest of resolution 100 ms, the type check 715 ms. The type check's
phases (`hello_world.sta`, release, ms):

| Phase | Time |
| --- | ---: |
| Collecting types, traits and implementations | 19 |
| Seeding bindings and function types | 42 |
| Checking items, module by module | 168 |
| Checking the remaining functions | 57 |
| Effect inference (`infer_effects`) | 298 |
| Other inference and validation | 26 |
| Building the typed module (`erase_aliases`) | 39 |
| Ownership | 54 |
| Coroutine plans | 1 |

`infer_effects` walks every function body in the program four times: two
passes for effect sets, two for state-cell identities. Each pass clones every
function and takes about 70 ms, even when nothing changes.

**Why a dependency can be checked once.** The rules are per package, and the
standard library is one package among others:
- an implementation must be in the package of its trait or its type (the
  orphan rule);
- a companion block for a nominal type must be in the type's package, a
  blanket companion's package must declare one of its traits, and a
  structural companion needs a component declared in its package
  (`validate_companion_targets`, `validate_blanket_companions`);
- a package never imports a package that depends on it.

So checking a package gives the same result whatever is built on top of it.
That holds for the standard library and for every other dependency.

**What stands in the way.** Ids aren't stable between analyses. The loader
inserts the entry module first and the standard library after it, as imports
reach it. `ModuleId`s and `SyntaxId`s therefore depend on the user's files.
The resolver numbers `TypeId`, `FunctionId` and the other ids in the same
order. The checker is one whole-program pass, so its tables can't be resumed.
Task 9 found the same thing when it tried to cache closure libraries' checks.

**Part A: effect inference without repeated passes** (contained; helps every
command, not only the language server).
- Walk functions in dependency order (strongly connected components of the call
  graph). Revisit a component only when a function it calls changed. Fuse the
  effect and state-cell passes where their results allow.
- Don't clone the function list on each pass.
- Expected: effect inference 298 → about 100 ms. The diagnostics, effect sets
  and state accesses stay exactly the same. The workspace tests and the
  corpus are the check.

**Part B: checked dependency snapshots** (structural).
1. *Packages in dependency order.* The loader loads packages in the package
   graph's dependency order, each package's modules together: the standard
   library, then each dependency, then the edited package. A package loads as
   a whole, or as its root module and everything it imports, so which of its
   modules load doesn't depend on its dependents. (Today an import such as
   `std.fs` from user code decides whether that module loads.) Every package
   before the edited one then has `ModuleId`s and `SyntaxId`s that don't
   depend on what comes after it.
2. *Expansion and resolution in stages.* Each package is expanded and resolved
   in that order, so the ids it allocates (syntax ids from expansion,
   `TypeId`, `FunctionId`, symbol and trait ids) are a prefix too. A later
   stage continues from the snapshot of the earlier ones.
3. *The type check in stages.* `check_inner`'s phases take the set of modules
   they add, so the checker can stop after any package and continue later
   with the next. Effect inference covers only the added functions, because a
   package never calls its dependents directly; dispatch and higher-order
   calls use declared effect sets. Coherence and blanket-companion overlap
   checks compare the added implementations against all of them. Ownership
   and coroutine planning run per added function.
4. *Snapshots in the language server.* The server keeps the checked prefix of
   every package before the edited file's package. It is keyed by those
   packages' fingerprints, which already hash open editor buffers (task 12),
   and the active features. An edit clones the snapshot and runs only the
   edited package and the packages after it. Editing a file in a dependency
   makes the snapshot stop before that package; a workspace with several
   local packages works the same way. A first version keeps one snapshot,
   the longest valid prefix; one per level of the package graph can come
   later. The CLI keeps the one-stage path.
5. *Proving the two paths agree.* A debug switch runs both paths and compares
   their diagnostics and typed tables, over the workspace tests' inputs and
   the corpus.
- Expected: about 1.1 s of a small file's 1.33 s goes. What stays is the user
  modules' own work, plus cloning the snapshot (likely 50–100 ms, judging by
  the 32 ms it takes to drop a typed program now).
- Risks: the checker is about 28,000 lines with many whole-program tables, so
  the stage split may change behavior subtly; step 5 is there to catch that.
  A blanket or structural companion in a later package applies to types from
  earlier ones by identity, so the later stage has to add it without changing
  the earlier stages' results.
- Size: four steps, each committed and verified on its own (loader;
  expansion and resolution; the checker; the server and the comparison
  switch).

**Decision (the user's).** This task does Part A. Part B becomes its own
plan, after task 13: it restructures loading, resolution and checking, and it
has nothing to do with macros. Task 12b already put a small file under task
13's limit (1.33 s against 1.65 s); Part A gives task 13 more room.

**Part A's criteria.**
- Effect inference takes at most half its current time on `hello_world.sta`
  (298 ms).
- Every function's effect set and state accesses, and every diagnostic, stay
  the same: a debug check compares the new inference against the old one on
  the workspace tests' inputs and the corpus, and is removed before the
  commit.
- The full tier passes as before.

### 13. The language server

- Implement Decision 9:
  - analysis uses the newest library for each macro's stable key;
  - the background worker is debounced and drops stale builds;
  - open documents are analyzed again when a build finishes;
  - the server process restarts after 64 loads.
- The expander needs a way to ask the backend for "the newest library for this
  key" instead of "the library for this fingerprint". Add it to `MacroBackend`.
- Tests:
  - an edit to a macro shows its old expansion, then the new one after the
    build;
  - a macro that fails to build shows its diagnostic and leaves the rest of
    the document analyzed;
  - a stale build is dropped;
  - the server restarts after its load limit.
- An edit's analysis takes no longer than task 12a's baseline plus 10%, for the
  same files.

### 14. The `O1` fault

The investigation runs in checkpoints, each ending in a report to the user
with a stop condition, not a fixed number of days.

- **Reproduce.** Reproduce Phase 4's case: two top-level `if`s, then a later
  `if` in `std.number.types` whose `Sequence` argument loses its elements, with
  the standard library's package library at `O1`. If it isn't deterministic,
  force a collection at every allocation. Stop if it doesn't reproduce at `O1`
  with forced collections, and record the configurations tried.
- **Test the derived-pointer theory.** Let the collector's stack scan accept
  interior pointers, temporarily, and run the case again. If the fault goes,
  find the call where optimized code keeps only an interior pointer to the
  `Sequence` across a collection. If it stays, record what was ruled out and
  stop; the user decides whether to go on.
- **Fix it, if the theory holds.** Normal optimized builds need the same fix, so
  it is its own change, with a run-time test: a program built at `O1` that holds
  only an interior pointer to a live object across a collection. Then measure
  `O1` libraries again, and choose the levels from those measurements.
- Record the result either way.

### 15. Language reference

- Describe the compiled engine as how macros run. Remove or rewrite statements
  that only describe the interpreter. The "Compile-time evaluation supports …"
  paragraph and the interpreter's limits go in Phase 6, with the interpreter.
- Document that a macro's result type is inferred from its body as a
  function's is, and that `parse_quote` takes its type only from context,
  never from the call site or its template's shape (Decision 2). Remove any
  example that relies on a whole-body `parse_quote` without a type. Also
  document that every macro parameter needs a type, from the annotation or the
  parameter (Decision 4), and that a modifier's explicit argument is the whole
  `Parenthesized` group (Decision 13).
- Say that the first build without a prebuilt standard library compiles its
  macros, and how long that roughly takes.
- Don't document `--macro-engine`.

### 16. Close out

- Run the expansion comparison, the closure check, the engine comparison and the
  workspace tests, and record the results.
- Update the umbrella plan: the Phase 5 status paragraph, and what Phase 6
  inherits. That includes every place the interpreter is still reached with the
  compiled engine as the default, and how `compare-engines.py` can be retired.

## Out of scope

- Deleting the interpreter, its static check and `--macro-engine` (Phase 6).
- Producing `ArgTree`s directly from argument matching, and removing the
  `@interpreted_only` items and the `ordinary_syntax_types` gates (Phase 6).
- Hosts other than macOS and Linux.
- An in-process mode for trusted libraries (umbrella Decision 3).
- Compile-time file reads such as `include_str` (umbrella open question 3).

## Done when

- `compiled` is the default for the command line, the language server and the
  compiler's tests, and `--macro-engine=interp` still works.
- `compare-engines.py` reports no ``could not be run as compiled code``, and only
  the differences listed in Findings as intended language changes.
- Warm B1–B3 are within 25% of the interpreter and a closure library builds in
  under 2 s, or the user agreed to switch without that, as recorded in
  Findings.
- Two builds of one package can run at once without breaking each other.
- The standard library uses `if`, `when`, `for` and `while` again, except where
  Findings records a real cycle.
- The language server builds libraries in the background, keeps analyzing with
  the newest library it has, and restarts its server after its load limit.
- The `O1` investigation has a recorded result.
- The closure check is clean, and the workspace tests pass with the compiled
  default.

## Implementation status

Update this section as you work (see "Rules for the implementor").

| Task | Status | Commit | Notes |
|---|---|---|---|
| 1. A clean baseline | done | `fa5f0b99` | Closure lookup falls back to the use site for names a macro wrote (the `derive_eq` cycle); constructors, singleton values and macro definitions are checked in declaration order; a dead server's forwarded output loses its blank lines. Tests: workspace 2378 passed, 0 failed. `compare-expansion.py` against `3534a88f`: 232/232. Closure check clean (232 inputs). `compare-engines.py`: the standard library 45/45 (one at a time), the rest 1904/2036, the same 132 differences on two runs. See Findings. |
| 2. Every macro has an entry function | done | `d2d346fc` | An untyped macro parameter is an error under both engines, reported at the parameter, and the interpreter's `SyntaxNode` default and the entry-function exception are gone. Tests: workspace 2379 passed, 0 failed (rerun after fixing two LSP hover signatures that read `SyntaxNode`); the two new compiled-engine tests (ignored, `test-macro-libraries.sh`) pass. `compare-expansion.py` against `3534a88f`: 232/232. Closure check clean (232 inputs). `compare-engines.py`: the standard library 45/45 (one at a time), the rest 1910/2042 with the same 132 differences; ``could not be run as compiled code``: 0 inputs. See Findings. |
| 3. `parse_quote` without a contextual type | done | `5049c33e` | A `parse_quote` with no contextual type is an error under both engines with one diagnostic, as is `Parse.parse`/`Parse.parse_all` with no target; a whole-body `parse_quote` no longer fixes a macro's result, and the interpreter no longer takes a quote's type from the call site. Tests: workspace 2382 passed, 0 failed; `test-macro-libraries.sh` passes. `compare-expansion.py` against `3534a88f`: 232/232. Closure check clean (232 inputs). `compare-engines.py`: the standard library 45/45 (one at a time), the rest without it 1935/2052 with 117 differences; ``could not be run as compiled code``: 0 inputs. See Findings. |
| 4. Macro code under the ordinary rules | done | `64b67662` | Before a macro outside the standard library first runs, the interpreter resolves and type-checks its closure as ordinary code (default on, `STAPLE_CHECK_MACRO_CLOSURES=0` turns it off), so its diagnostics are the compiled engine's; a panic names where it was called from and keeps the `while expanding macro` line; a modifier's `Parenthesized<X>` argument is the whole group in both engines (Decision 13, follow-up `97652f24`), and a one-slot group's pattern matches its contents in the interpreter. Tests: workspace 2383 passed, 0 failed (after the follow-up); `test-macro-libraries.sh` passes (2 + 17). `compare-expansion.py` against `3534a88f`: 232/232 (231/232 after the follow-up: `examples/macros.sta`'s `@replace` source text changed, its expansion didn't). Closure check clean (232 inputs). `compare-engines.py`: the standard library 45/45 (one at a time), the rest without it 2028/2052 with 24 differences (117 before), 2030/2054 with the same 24 after the follow-up (two new test inputs); ``could not be run as compiled code``: 0 inputs. **Not at the plan's "only four remain"**: see Findings. |
| 5. Compiled-engine faults the comparison found | done | `08ba0b71`, `8d035219` | All seven compiled-engine faults fixed: documented items keep their leading `///` comments across `parse_leaf_intrinsic`, `modified_item_syntax`, and `with_docs`; invalid `Ident` spellings report `` `{text}` is not a valid identifier spelling `` at the macro call via `ErrorKind::Diagnostic` instead of panicking in Rust; `macro refuse = value: Expr => compile_error "…"` lowers and reports its message; `type_parameters_syntax` places `>` after `bounds`. Tests: `staple-compiler` (1864 passed, 0 failed), `staple-syntax` (209 passed, 0 failed), `staple` unit tests (294 passed, 0 failed; `tests/fs.rs` passes outside the sandbox), `test-macro-libraries.sh` (2 + 21 passed, 0 failed, including 4 new tests). `check-macro-closures.py --mode all`: clean (232 inputs). `compare-engines.py`: stdlib 45/45 (one at a time), the rest 2036/2054 with 18 differences (the 17 intended from task 4 plus the invalid `Ident` call-site location); `could not be run as compiled code`: 0 inputs. Review fixes: a `$` in docs moved behind a modifier is escaped; a call whose argument is `Never` through a plain-path callee lowers to the argument, for any route; `with_docs` walks the leading comments and modifiers instead of a keyword list; the invalid `Ident` location is recorded as intended. After them: workspace 2384 passed, 0 failed; `test-macro-libraries.sh` 2 + 23 passed, 0 failed; expansion vs `3534a88f` 231/232 (only `examples/macros.sta`); `check-macro-closures.py --mode all` clean (232 inputs); `compare-engines.py` stdlib 45/45, the rest 2035/2055 before the `with_docs` skip fix (the 18 recorded plus 2 derive inputs with repeated docs), and the derive tests' 22 sources 22/22 after it. See Findings. |
| 6. `if` and `when` as templates | done | `247fe6d8` | `if` is three templates and five `compile_error` overloads, its `else if` arm a call of itself; `when` stays an ordinary macro (Decision 7). A function-style macro may expand to a call of itself (the nesting limit stops runaways; the modifier guard stays), and such a call reports where the outer call is; the interpreter splices lists in expression quotations; a call to a macro declared `-> Expr` is no longer typed as an `Expr` value in the interpreter's pre-check. Every `if` diagnostic unchanged under both engines. Full tier: workspace 2385 passed, 1 failed; macro-library tests 24 passed, 1 failed (both stale expectations: the interpreter's expression bare-list error and a server call for `if`); after fixing them, quick tier: workspace 2386 passed, 0 failed; macro-library tests 25 passed, 0 failed. `compare-expansion.py` against `3534a88f`: 230/232 (`examples/macros.sta` as before, and `stdlib/flow.sta`, whose `if` definition changed). Closure check clean (232 inputs). `compare-engines.py`: the standard library 45/45 (one at a time), the rest 2038/2052 with 14 differences, plus the 3 inputs the failing test kept out of the dump, compared after the fix: 17 recorded differences; ``could not be run as compiled code``: 0 inputs. Compiled B1 0.565 → 0.366 s, B3 1.285 → 0.852 s; the interpreter unchanged (see Measurements). See Findings. |
| 7. `if` and `when` back in the standard library | done | `830be8b0` | Every rewritten `if` (96 lines) and `while` (6) restored in 13 files, `std.syntax` among them; `when` restored outside its closure (`Char.is_whitespace`, `Debug` for `Char`, signed `Divide`, `ShiftLeft`); 51 items in `when`'s closure keep `match` (`Ord`, `PartialOrd`, `Remainder`, `ShiftRight`, `TryConvert` to `Bool`, `len_utf8`, `encode_utf8`, `checked_conversion`). The implementor rule now covers `when` in its own closure. Full tier: workspace 2386 passed, 0 failed; macro-library tests 25 passed, 0 failed. `compare-expansion.py` against `3534a88f`: 217/232; the 15 differing are `examples/macros.sta` and `stdlib/flow.sta` as before and the 13 restored files, whose differences are the restored flow macros, comments inside a restored `when` that its printed expansion drops, and `shared_buffer.sta`'s pre-rewrite shape. Closure check clean (232 inputs). `compare-engines.py`: the standard library 45/45 (one at a time), so no stage cycles and the same expansion under both engines; the rest 2039/2056 with the same 17 differences as task 6; ``could not be run as compiled code``: 0 inputs. **B1 and B3 got slower** (compiled B1 0.366 → 0.390 s, B3 0.852 → 0.868 s; interpreter B1 0.341 → 0.351 s): each restored `when` outside its closure is a server call (B1: 38 calls, from 19). **Follow-up** (`533eb106`, the user's decision): 50 of those 51 items rewritten as `if … else if` chains; `TryConvert String Bool` stays a `match` on strings; the `when` uses unchanged. Quick tier (`^stdlib/`): workspace 2386 passed, 0 failed; macro-library tests 25 passed, 0 failed; expansion against `3534a88f` 216/232 (`stdlib/convert.sta` now differs too); closure check clean (232 inputs); the standard library engines 45/45 (rerun one at a time: the quick tier's `--only` comparison ran standard library inputs in parallel, which lost cached closure libraries; `verify.sh` now runs them one at a time). Each `if` level is a template expansion, about 0.15 ms, so B1 is about 15–20 ms slower than with `match`. **Doubled modifier** (`22cf78fa`, at the user's request): `@m @m item` no longer reports recursion under the compiled engine; a pending modifier is also recognized by where it was written. Quick tier (`^(stdlib|examples)/`): workspace 2386 passed, 0 failed; macro-library tests 27 passed, 0 failed (2 new); expansion 216/232 as before; closure check clean (232 inputs); engines 60/60 (one at a time). See Findings and Measurements. |
| 8. Call cost | done | `35bfce66` | The parser starts at a fragment's own offset, line and column: the wire decoder records each slice's start, and parsing, positions, `describe_position` and `fill_quote`'s token locations count from it, so no `stream_prefix` padding and no line table rebuilt from the start of the file. The leaf parser's position message is built only on failure; the type intrinsics read the cached type in place instead of cloning it. Warm `when` call on short fragments late in a file: 491 → 101 µs; B1's 38 `when` calls 39 → 29 ms; `derive_eq` on 50 fields 1644 → 1180 µs. Compiled B1–B3 now 6%, 10% and 4% over the interpreter, inside Decision 6's 25%. Full tier: workspace 2386 passed, 0 failed; macro-library tests 27 passed, 0 failed; expansion against `3534a88f` 216/232 as before; closure check clean (232 inputs); engines: the standard library 45/45, the rest 2039/2056 with the same 17 differences; ``could not be run as compiled code``: 0 inputs. **Whole-list join** (`23ed502e`, at the user's request): `std.syntax`'s compiled-only joins (`product_type_fields_syntax`, `separated_elements_syntax`, `join_spliced`) feed one join builder (`__join_begin`, `__join_fields_begin`, `__join_push`, `__join_end`) and join once, instead of copying everything joined so far for each element; `derive_eq` on 50 fields 1180 → 980 µs per call. Full tier: workspace 2386 passed, 0 failed; macro-library tests 27 passed, 0 failed; expansion 216/232 as before; closure check clean (232 inputs); engines: the standard library 45/45, the rest 2039/2056 with the same 17 differences; ``could not be run as compiled code``: 0 inputs. **`if` in compiled-only helpers** (`0ea11484`, at the user's request): a `@compiled_only` `def` whose signature mentions `Syntax` now has its body expanded, on both paths that expand those items, so the two joins use `if`; user helper `def`s were never affected. Full tier, after merging `main` (`cd83b651`): workspace 2389 passed, 0 failed; macro-library tests 27 passed, 0 failed; expansion 216/232 as before; closure check clean (232 inputs); engines: the standard library 45/45, the rest 2043/2060 (four new inputs from the merge, all matched) with the same 17 differences; ``could not be run as compiled code``: 0 inputs. See Findings and Measurements. |
| 9. Closure-library build cost | done | `393998a7` | Lowering seeds only module initializers and the macro library's entry functions (`Lowerer::with_entry_roots`), not every non-generic function: lower 1.70 → 0.62 s, codegen 0.52 → 0.45 s, one cold closure library about 4.1 → 2.8 s. **Not under the 2 s target** (the user's decision: recorded, moved on): the type check (1.2 s) repeats the standard library's on about 1,500 shared closure items in every library; caching it needs ids stable across check programs, and skipping non-generic dependency bodies saved only 0.12 s and broke mutation inference; fingerprint 0.4 s. Full tier: workspace 2389 passed, 0 failed; macro-library tests 27 passed, 0 failed; expansion against `3534a88f` 216/232 as before; closure check clean (232 inputs); engines: the standard library 45/45, the rest 2043/2060 with the same 17 differences; ``could not be run as compiled code``: 0 inputs. See Findings and Measurements. |
| 10. Pruning and concurrent builds | done | `3744371c` | A build's prune skips any artifact modified in the last 24 hours (`cache::RECENT_USE`), and loading a macro library or closure library from the cache sets its modification time (`cache::mark_used`), so a library one process loaded survives another's prune; no lock files. Ordinary build objects aren't marked on use but get the same rule. Tests: 4 new cache unit tests (a recently used library survives, a stale one is removed, loading marks use, a manifest waiting for its library survives) and 2 new compiled-macro tests (two processes building and loading one package at once; pruning keeps a library used in the last day and removes it once stale). Full tier: workspace 2393 passed, 0 failed; macro-library tests 29 passed, 0 failed; expansion against `3534a88f` 216/232 as before; closure check clean (232 inputs); engines: the standard library 44/45 in parallel (one 10 s `when` timeout under load, `stdlib/hash.sta`; 45/45 on three reruns), the rest 2043/2060 with the same 17 differences; ``could not be run as compiled code``: 0 inputs. `verify.sh` no longer runs the standard library one at a time. See Findings. |
| 11. The backend in the compiler | done | `c56c3ad4` | The backend, its cache, the host linker and the server client are in `staple_compiler::macro_build` (`CompiledMacroBackend`, `MacroBuildConfig`); the CLI passes `MacroBuildConfig::for_current_executable()`, and `NameResolver` has an engine (`with_macro_engine`, default from `STAPLE_MACRO_ENGINE`) and builds its own backend for the compiled engine. The compiler's tests reach a `staple-macro-server` binary and share `target/<profile>/staple-macro-cache`, keyed by a hash of the compiler's sources; a per-process lock builds each library once across test threads. Tests: 3 new compiled-engine tests (`tests/compiled_engine.rs`). The compiler's suite under the compiled engine: 1.13× the interpreter cold, 0.89× warm, inside the 2× limit; 16 tests fail under it (classified in Findings; task 12 settles them). Full tier: workspace 2395 passed, 1 failed (`awaiting_a_spawned_task_delivers_its_completed_value`: two test threads got the same temporary object name, which has only microsecond resolution on macOS; passes alone, code untouched here); macro-library tests 29 passed, 0 failed; expansion against `3534a88f` 216/232 as before; closure check clean (232 inputs); engines: the standard library 45/45, the rest 2045/2062 with the same 17 differences; ``could not be run as compiled code``: 0 inputs. **Temporary names** (`13601bd4`, at the user's request): a temporary object or executable's name adds a per-process sequence number after the clock, and a new test makes 512 at once on 8 threads. Quick tier (`^(stdlib|examples)/`): workspace 2397 passed, 0 failed; macro-library tests 29 passed, 0 failed; expansion 216/232 as before; engines 60/60; ``could not be run as compiled code``: 0 inputs. See Findings and Measurements. |
| 11a. Closure-library build time | done | `1e103e24` | A cold closure library 2.77 → 1.86 s, under Decision 6's 2 s: the fingerprint hashes only items outside the packages whose fingerprints it includes (0.40 → 0.00 s); the library emits only its own package, or the modules outside every package, and links the other packages' macro-mode objects (codegen 0.45 → 0.10 s); `Lowerer::with_linked_packages` declares those packages' non-generic functions instead of lowering them (lower 0.64 → 0.47 s). Ownership and effects not skipped (lowering needs ownership facts for the bodies it lowers); the snapshot not narrowed. An in-memory edit of a dependency's or the standard library's file is now missed by closure libraries too. Full tier: workspace 2397 passed, 0 failed; macro-library tests 29 passed, 0 failed; expansion against `3534a88f` 216/232 as before; closure check clean (232 inputs); engines: the standard library 45/45, the rest 2045/2062 with the same 17 differences; ``could not be run as compiled code``: 0 inputs. See Findings and Measurements. |
| 12. Switch the default | done | `2c899651` | Decision 6's targets met (B1–B3 7%, 10%, 4% over the interpreter; a cold closure library 1.86 s). Compiled code is the default for every command, `NameResolver` and the compiler's tests; `--macro-engine=interp` stays hidden. Package fingerprints hash in-memory edits (`Program::edited_sources`), settling tasks 11's and 11a's note; a failed package library is reported once, prefixed with the package; a command that builds the standard library's macros prints one line saying so. The 16 tests that failed under compiled code now expect it. The CLI's tests use the embedding server, the language server's tests its interpreter resolver, and the incremental tests count macro libraries. `compare-expansion.py` and `check-macro-closures.py` run with compiled code (`--macro-engine interp` for the interpreter) and build the standard library's macros once before their parallel runs; the closure check sets `STAPLE_CHECK_MACRO_CLOSURES` only for the interpreter. New expansion baseline: a compiled capture at this commit (the old one kept as `expansion-base-3534a88f`). Full tier: workspace 2397 passed, 0 failed; macro-library tests 29 passed, 0 failed; engines: the standard library 45/45, the rest 2045/2061 with 16 differences (one input and its difference fewer: the removed duplicate test part); ``could not be run as compiled code``: 0 inputs. Rerun after the script fixes, from an empty macro cache: expansion against `3534a88f` 216/232, the same 16 as task 11; closure check clean (232 inputs). See Findings. |
| 12a. Language server profile | done | `dcd45a52` | One edit's analysis takes 1.5 s for a 3-line file and 1.8–3.4 s for larger ones (`macros.sta` 10.1 s, of which 8.5 s is the interpreter checking user macros before their first run). Every edit analyzes the whole program again, standard library included: the type check about 730 ms, the standard library's macro expansion about 270 ms, loading 110 ms, and copies kept for the next edit about 150 ms. Analysis runs on the message thread once per edit, with no debounce. Engine-independent hotspots: the type check, the completion index's per-pipe checker (`std/string.sta` 1.8 s), and quadratic result storing (`std/syntax.sta` 1.6 s). Hover and completion requests take under 3 ms. Profile patch and driver in `plans/lsp-profile/`. See Measurements and Findings. |
| 12b. Language server: contained fixes | done | `2a98d941` | One edit's analysis now takes 1.3 s for a 3-line file and 1.4–1.6 s for larger ones (`std/syntax.sta` 3119 → 1379 ms, `std/string.sta` 3358 → 1597 ms; `macros.sta` unchanged at 9.8 s, its interpreter checks belong to task 13). Storing results is linear: the text change is computed once per edit and token positions come from a line index (`std/syntax.sta` 1588 → 1.4 ms). The completion index caches each pipe's items by owner, receiver type and bound scope (`std/string.sta` 1813 → 321 ms). The typed program is kept by reference instead of cloned, and the resolved program is only cloned when the type check fails (`check_recovering_or_return`); the program's trait implementations are shared (`Arc`). Edits are debounced (100 ms, at most 500 ms behind), and any request or other notification analyzes pending edits first. The recovery clones in `resolve_program_recovering` and the type check stay (see Findings). Language server tests: 160 passed, 1 of them new (`coalesces_quick_edits_and_analyzes_before_a_request`). Quick tier (`^(stdlib|examples)/`): workspace 2398 passed, 0 failed; macro-library tests 29 passed, 0 failed; expansion 232/232 against task 12's baseline (rerun warm; the tier's own run timed out on 31 standard library inputs, see Findings); engines 60/60; ``could not be run as compiled code``: 0 inputs. See Measurements and Findings. |
| 12c. Language server: the checked standard library | done | `3fed3c1c` | Part A only (the user's decision); Part B, checked dependency snapshots, becomes its own plan after task 13. Effect inference on `hello_world.sta` 298 → about 132 ms, under half: the passes iterate the functions in place instead of cloning them, the function-type refresh walks each function body once per pass instead of once from every place that reaches it, and it recomputes an expression's type only when that type is a function or a scheme. No dependency-order walk and no fused passes. A temporary debug switch ran the old refresh beside the new one and compared every typed table and the diagnostics: 3,940 checks over the workspace tests, no difference; removed before the commit. One edit's type check about 715 → 571 ms in the language server; a 3-line file's edit 1329 → 1217 ms. Quick tier (`^(stdlib|examples)/`): workspace 2398 passed, 0 failed; macro-library tests 29 passed, 0 failed; expansion 232/232 (rerun warm; the tier's own run timed out on 24 standard library inputs, as in task 12b); engines 60/60. Full tier: workspace 2398 passed, 0 failed; macro-library tests 29 passed, 0 failed; expansion 232/232; closure check clean (232 inputs); engines: the standard library 45/45, the rest 2045/2061 with the same 16 differences; ``could not be run as compiled code``: 0 inputs. See Measurements and Findings. |
| 13. The language server | done | `0f822250`, `939cb8a7` | Decision 9. The language server expands with compiled code and never builds a library during analysis. A macro without a current library uses the newest one built for its stable key; without one, its invocations stay unexpanded, with an information diagnostic saying the macro is being compiled. A background thread builds what the last analysis lacked, 500 ms after the last edit, one library at a time. It skips a library the newest analysis no longer wants instead of cancelling on each edit. A build that built something or recorded a failure has the open documents analyzed again. A failed build is kept and reported at the macro until the files its diagnostics point into change. The macro server restarts before a load once it has loaded 64 libraries. "Newest library for this key" is a backend mode, not a new `MacroBackend` method (see Findings). One edit's analysis is under task 12a's times plus 10% for every file (`macros.sta` 10066 → 1350 ms) and within about 125 ms of task 12c: an analysis uses a closure's library without building its check program when the closure's source hashes as before (`MacroBackend::prepare_unchanged`), and the macro server reuses a library it has loaded. Language server tests: 5 new. Full tier: workspace 2403 passed, 0 failed; macro-library tests 29 passed, 0 failed; expansion 232/232 (rerun warm; 9 timeouts in the tier's own run); closure check clean (232 inputs); engines: the standard library 45/45, the rest 2045/2061 with the same 16 differences; ``could not be run as compiled code``: 0 inputs. An earlier run failed `a_panicking_macro_reports_its_message_from_compiled_code` on a corrupt cached library (see Findings). See Measurements and Findings. |
| 14. The `O1` fault | done | `16ca025e` | Not reproduced, and closed without a bisect (user's choice). With package libraries at `O1`, these all passed: two top-level `if`s with a later `if`; Phase 4's two-engine test input; the 232-input expansion corpus; the corpus with a 4 KiB collection floor; and the test input with a collection on every allocation. The collector has resolved interior pointers since before the fault was seen. Package libraries are back at `O1` (the `std` library 707 → 538 KB, cold build and calls unchanged); closure libraries stay at `O0`. Quick tier (`^(stdlib|examples)/`): workspace 2403 passed, 0 failed; macro-library tests 29 passed, 0 failed; expansion 209/232 (timeouts after the new binary; the full tier's run matched); engines 60/60. Full tier: workspace 2403 passed, 0 failed; macro-library tests 29 passed, 0 failed; expansion 232/232; closure check clean (232 inputs); engines: the standard library 45/45, the rest 2045/2061 with the same 16 differences; ``could not be run as compiled code``: 0 inputs. See Measurements and Findings. |
| 15. Language reference | done | `5e424884` | `Staple.md` describes compiled code as how macros run: the interpreter-only statements about bare lists, `?` and `return`, trait dispatch, the closure check's off switch and the effect check are rewritten or removed. It documents that a macro's result is inferred from its body as a function's is, and that `parse_quote` takes its type only from context (Decision 2), with the rejected whole-body example and both fixes, checked against the compiler. Decisions 4 and 13 were already documented. The first build without a prebuilt standard library takes about a minute; a package's own macro a second or two. `--macro-engine` stays undocumented. The "Compile-time evaluation supports …" paragraph is left for Phase 6, except for dropping bare lists in types and patterns from its future work, which compiled macros already do. Documentation only; no tests run. |
| 16. Close out | done | `e3f967de` | The close-out run is task 14's full tier at `16ca025e`; since then only `Staple.md` and the plans changed, and no test reads `Staple.md`. Workspace 2403 passed, 0 failed; macro-library tests 29 passed, 0 failed; expansion 232/232 against the compiled baseline; closure check clean (232 inputs); engines: the standard library 45/45, the rest 2045/2061 with the same 16 differences; ``could not be run as compiled code``: 0 inputs. The umbrella plan has the Phase 5 status paragraph, and Phase 6 lists where the interpreter is still reached with compiled code as the default and how `compare-engines.py` can be retired. |

## Measurements

For each one, record what was measured, the result, the machine, the commit and
the command. Include:

- warm B1–B3 and per-call cost under both engines, before and after tasks 6,
  7 and 8;
- closure-library build time per step, before and after task 9;
- the compiler's test suite under each engine (task 11);
- `O1` against `O0` for package libraries (task 14).

### Task 6: `if` as a template

Warm `staple expand`, best of 5, macOS on an Apple M2:
`scripts/bench-expansion.py --engine {interp,compiled} --stdlib …`. Before is
`cda2a9e8` with its standard library; after is `247fe6d8`.

| | Interpreter before | Interpreter after | Compiled before | Compiled after |
|---|---|---|---|---|
| B1 | 0.347 s | 0.341 s | 0.565 s | 0.366 s |
| B2 | 0.365 s | 0.361 s | 0.609 s | 0.412 s |
| B3 | 0.843 s | 0.821 s | 1.285 s | 0.852 s |

Per call (`STAPLE_MACRO_STATS=1`, compiled, after): B1 and B3 each make 19
calls, all `when`, at 5–8 ms each including the first call's setup; one server
start (25–29 ms). B3's 1,000 `if` calls cost about 0.43 ms each before (the
difference in B3 over 1,000 calls); after, they are filled without a call.

### Task 7: flow macros back in the standard library

Same machine and command. Before is `247fe6d8`; after is `830be8b0`.

| | Interpreter before | Interpreter after | Compiled before | Compiled after |
|---|---|---|---|---|
| B1 | 0.341 s | 0.351 s | 0.366 s | 0.390 s |
| B2 | 0.361 s | 0.373 s | 0.412 s | 0.438 s |
| B3 | 0.821 s | 0.832 s | 0.852 s | 0.868 s |

Per call (compiled, B1): 38 `when` calls in 39 ms, about 1 ms each, against 19
before; one server start.

With the 50 items in `when`'s closure as `if` chains instead of `match`
(`533eb106`), measured side by side with the task 7 standard library
on the same binary, best of 5 each, two rounds:

| | Interpreter, `match` | Interpreter, `if` | Compiled, `match` | Compiled, `if` |
|---|---|---|---|---|
| B1 | 0.355–0.366 s | 0.371–0.395 s | 0.386–0.399 s | 0.406–0.460 s |
| B2 | 0.371–0.386 s | 0.392–0.418 s | 0.430–0.451 s | 0.450–0.454 s |
| B3 | 0.832–0.854 s | 0.852–0.866 s | 0.869–0.890 s | 0.889–0.891 s |

The machine was busier than for the task 7 table above, so compare within this
table only. B1 still makes 38 `when` calls.

### Task 8: call cost

Warm `staple expand`, best of 7, macOS on an Apple M2:
`scripts/bench-expansion.py --engine {interp,compiled} --runs 7`, with
`--staple` and `--stdlib` pointing at the before build. Before is `1d7b2674`
with its standard library; after is `35bfce66`. Both measured in one
sitting after a warm-up run.

| | Interpreter before | Interpreter after | Compiled before | Compiled after |
|---|---|---|---|---|
| B1 | 0.370 s | 0.367 s | 0.402 s | 0.390 s |
| B2 | 0.387 s | 0.386 s | 0.446 s | 0.425 s |
| B3 | 0.849 s | 0.846 s | 0.886 s | 0.876 s |

Compiled against the interpreter after: B1 +6%, B2 +10%, B3 +4%.

Per call (`STAPLE_MACRO_STATS=1`, compiled, B1, two runs each): 38 `when`
calls in 38.9–39.6 ms before, 29.0–29.9 ms after; the total includes the first
call's server start (9.4–9.7 ms) and library load (1.1–2.0 ms), which did not
change. Without those, about 0.75 ms per call before and 0.48 ms after.

Per call on two scratch inputs, timed in the server:

- 300 `when` calls on short fragments late in a file: 491 µs before, 399 µs
  with the leaf parser's position message built lazily, 101 µs with stream
  starts. Most of the 491 µs was rebuilding and re-scanning the text from the
  start of the file for each fragment.
- 300 `derive_eq` calls on a 50-field product: 1644 µs before, 1180 µs after
  (the type intrinsics no longer clone the cached type). About 0.25 ms of each
  is decoding the result on the client.

The fixed cost of a warm compiled run over the interpreter is now about 23 ms
on B1: the server start (about 10 ms), the library load (1–2 ms) and the 37
calls after the first.

With the whole-list join (`STAPLE_MACRO_STATS=1`, compiled, two runs): 300
`derive_eq` calls on a 50-field product, 1180 µs each before, 979–982 µs
after. That input end to end: interpreter 0.77 s, compiled 1.04 s. B1–B3, best
of 7, on a busier machine than the table above (the interpreter's B1 went from
0.367 to 0.382 s on unchanged code): interpreter 0.382, 0.403 and 0.862 s,
compiled 0.405, 0.439 and 0.895 s, so the gaps are unchanged (+6%, +9%, +4%).
B2 makes only 20 `derive_eq` calls.

### Task 9: closure-library build cost

One cold closure-library build for a fresh scratch input (a macro that calls a
helper `def` taking `Syntax`, with a random literal so its library is never
cached), per step from `STAPLE_MACRO_STATS=1 staple expand --engine compiled`,
macOS on an Apple M2. Before is `77c0f65e`; after is `393998a7`.
Seconds, typical of several runs:

| Step | Before | After |
|---|---|---|
| program | 0.06 | 0.06 |
| fingerprint | 0.39 | 0.40 |
| resolve | 0.03 | 0.03 |
| typecheck | 1.22–1.24 | 1.23 |
| lower | 1.70 | 0.62 |
| codegen | 0.52 | 0.45 |
| link | 0.03 | 0.03 |
| total | about 4.1 | about 2.8 |

Inside lowering, before: snapshot 0.27, worklist 0.36, materialize 0.57,
catalog 0.18, validations about 0.3. After: snapshot 0.27, worklist 0.06,
materialize 0.10, source coverage 0.09. The `typegroup` test library was larger
before (typecheck 2.4, lower 4.2).

### Task 11: the compiler's test suite

`cargo test -p staple-compiler --no-fail-fast` with `STAPLE_MACRO_ENGINE` set,
the tests built beforehand, macOS on an Apple M2, one run each. "Cold" starts
with no closure libraries cached and a standard library package library built
once; "warm" reruns it. Seconds:

| | Interpreter | Compiled, cold | Compiled, warm |
|---|---|---|---|
| Whole suite (wall) | 3291 | 3710 | 2924 |
| Library unit tests | 1464 | 1493 | 1230 |
| `tests/compiler.rs` | 865 | 1385 | 1024 |
| `tests/modules.rs` | 84 | 194 | 97 |
| `tests/separate_compilation.rs` | 104 | 131 | 95 |
| Result | 1892 passed | 1876 passed, 16 failed | 1876 passed, 16 failed |

The unit tests expand no user macros and still differ by about 15% between
runs, so the machine's load moved the figures by about that much.

### Task 11a: closure-library build time

Task 9's scratch input (`STAPLE_MACRO_STATS=1 staple expand
--macro-engine=compiled`, a fresh random literal per run), macOS on an Apple
M2. Before is `2cf87c71`; after is `1e103e24`. Seconds, typical of
several runs:

| Step | Before | Fingerprint skip | Linked objects | After |
|---|---|---|---|---|
| program | 0.07 | 0.07 | 0.07 | 0.07 |
| fingerprint | 0.40 | 0.00 | 0.00 | 0.00 |
| resolve | 0.03 | 0.03 | 0.03 | 0.03 |
| typecheck | 1.24 | 1.25 | 1.25 | 1.23–1.26 |
| lower | 0.62 | 0.63 | 0.64 | 0.47 |
| codegen | 0.45 | 0.45 | 0.10 | 0.10 |
| link | 0.03 | 0.03 | 0.04 | 0.04 |
| total | 2.77 | 2.42 | 2.05 | 1.86 |

The same macro in a package (`staple new`, `--manifest-path`): about 1.9 s.

Task 12's check, before this task (warm, best of 5, `bench-expansion.py`):
interpreter B1–B3 0.368, 0.386 and 0.848 s; compiled 0.392, 0.424 and
0.884 s, 7%, 10% and 4% over.

### Task 12a: language server profile

One edit's analysis, `staple lsp` from a release build, warm, best of 5 edits
(each edit toggles a trailing newline), with the interpreter as the server uses
it. The phases come from a temporary patch that prints each phase's time
(`plans/lsp-profile/lsp-profile.patch`); `plans/lsp-profile/lsp-profile.py`
drives the server over stdio and waits for a `semanticTokens/full` response
after each edit. Full output: `plans/lsp-profile/profile-interp.txt`. Times in
ms.

| Phase | `hello_world.sta` (3 lines) | `macros.sta` (207) | `game_loop/main.sta` (113) | `std/string.sta` (805) | `std/syntax.sta` (3370) |
| --- | ---: | ---: | ---: | ---: | ---: |
| Load | 112 | 114 | 105 | 111 | 88 |
| Resolve | 378 | 8870 | 375 | 392 | 370 |
| … of which macro expansion | 270 | 8759 | 266 | 279 | 263 |
| … of which the recovery clone | 17 | 17 | 17 | 21 | 17 |
| Type check | 732 | 734 | 750 | 729 | 729 |
| Completion index | 106 | 162 | 361 | 1813 | 100 |
| Hover and definition indexes | 23 | 25 | 36 | 50 | 35 |
| Semantic entries | 0 | 1 | 0 | 4 | 36 |
| Clones kept for the next edit (resolved, typed) | 112 | 110 | 120 | 117 | 105 |
| Storing results (remapping references, encoding tokens) | 0 | 6 | 2 | 92 | 1588 |
| Dropping the analysis | 39 | 42 | 40 | 38 | 39 |
| **Total** | **1503** | **10066** | **1791** | **3358** | **3119** |

Hover and completion requests take under 3 ms; they read the stored indexes.
With `STAPLE_CHECK_MACRO_CLOSURES=0`, `macros.sta` takes 1558 ms (expansion
262 ms).

### Task 12b: language server after the contained fixes

Task 12a's method, same files and build settings. Full output:
`plans/lsp-profile/profile-fixes.txt`. Times in ms, best edit.

| Phase | `hello_world.sta` (3 lines) | `macros.sta` (207) | `game_loop/main.sta` (113) | `std/string.sta` (805) | `std/syntax.sta` (3370) |
| --- | ---: | ---: | ---: | ---: | ---: |
| Load | 100 | 108 | 102 | 99 | 84 |
| Resolve | 373 | 8807 | 381 | 373 | 370 |
| … of which macro expansion | 268 | 8700 | 272 | 269 | 265 |
| … of which the recovery clone | 16 | 16 | 20 | 16 | 17 |
| Type check | 716 | 709 | 731 | 702 | 713 |
| Completion index | 86 | 91 | 136 | 321 | 80 |
| Hover and definition indexes | 22 | 25 | 35 | 52 | 35 |
| Semantic entries | 0 | 0 | 0 | 4 | 36 |
| Keeping the analysis (drops the previous one) | 32 | 33 | 33 | 32 | 32 |
| Storing results | 0 | 0 | 0 | 2 | 1 |
| **Total** | **1329** (1503) | **9776** (10066) | **1432** (1791) | **1597** (3358) | **1379** (3119) |

Task 12a's totals in parentheses. What is left is the whole-program type check
and the standard library's expansion and loading, which task 12c takes on.

### Task 12c: effect inference

Effect inference's steps on `hello_world.sta`, release, from a temporary patch
that timed each step of `infer_effects` (not kept). Times in ms.

| Step | Before | After |
| --- | ---: | ---: |
| Effect passes (two rounds) | 23 + 20 | about 7 + 6 |
| Function-type refresh after each round | about 75 each | about 31 each |
| State-cell passes (two rounds) | 23 + 22 | about 9 + 7 |
| Final pass (expression effects) | 54 | 40 |
| **Total** | **about 298** | **about 132** |

The refresh visits 29,063 expressions instead of 49,410 and recomputes 8,526
types instead of 65,572.

The language server, task 12a's method (the profile patch applied by hand to
the current server; same files and build settings). Full output:
`plans/lsp-profile/profile-effects.txt`. Times in ms, best edit; task 12b's in
parentheses.

| Phase | `hello_world.sta` | `macros.sta` | `game_loop/main.sta` | `std/string.sta` | `std/syntax.sta` |
| --- | ---: | ---: | ---: | ---: | ---: |
| Type check | 571 (716) | 574 (709) | 585 (731) | 578 (702) | 569 (713) |
| **Total** | **1217** (1329) | **9208** (9776) | **1292** (1432) | **1467** (1597) | **1261** (1379) |

`macros.sta`'s expansion also measured lower this run (8259 against 8700 ms);
nothing in this task touches it.

### Task 13: compiled macros in the language server

Task 12a's method, with the profile patch applied by hand to the current
server, after `staple check` had built each file's libraries with the same
binary. Full output: `plans/lsp-profile/profile-builds.txt`. Times in ms, best
edit; task 12a's limit (its time plus 10%) in parentheses.

| Phase | `hello_world.sta` | `macros.sta` | `game_loop/main.sta` | `std/string.sta` | `std/syntax.sta` |
| --- | ---: | ---: | ---: | ---: | ---: |
| Macro expansion | 268 | 834 | 266 | 821 | 803 |
| Resolve | 379 | 948 | 383 | 940 | 920 |
| Type check | 581 | 598 | 625 | 604 | 642 |
| **Total** | **1209** (1653) | **1797** (11073) | **1332** (1970) | **2106** (3694) | **1850** (3431) |

`macros.sta` no longer runs the interpreter's checks (8.7 s of expansion in
task 12b). The medians are higher while a background build runs
(`std/syntax.sta` 3510 ms). A new compiler binary rebuilds the standard
library's macros: 55–62 s the first time, in the background.

After unchanged closures reuse their libraries (see Findings), same method.
Full output: `plans/lsp-profile/profile-unchanged.txt`. Times in ms, best edit;
the first table's in parentheses.

| Phase | `hello_world.sta` | `macros.sta` | `game_loop/main.sta` | `std/string.sta` | `std/syntax.sta` |
| --- | ---: | ---: | ---: | ---: | ---: |
| Macro expansion | 271 (268) | 370 (834) | 278 (266) | 351 (821) | 347 (803) |
| Resolve | 385 (379) | 486 (948) | 396 (383) | 464 (940) | 465 (920) |
| Type check | 591 (581) | 596 (598) | 613 (625) | 593 (604) | 597 (642) |
| **Total** | **1230** (1209) | **1350** (1797) | **1343** (1332) | **1599** (2106) | **1377** (1850) |

Without the macro server's reuse of loaded libraries, edits took 1271 ms
(`hello_world.sta`), 1398 ms (`macros.sta`) and 1653 ms (`std/string.sta`).

### Task 14: package libraries at `O0` and `O1`

Release `staple`, 2026-12-04, `8638054c` with only the package level changed.
Phase 4's two-engine input (`staple check --stdlib stdlib`), cold with an
empty `XDG_CACHE_HOME`, then three warm runs (`STAPLE_MACRO_STATS`).
Closure libraries at `O0` in both:

| | `O0` | `O1` |
| --- | ---: | ---: |
| Cold check (builds the `std` library) | 60.4 s | 60.6 s |
| `std` library | 707 KB | 538 KB |
| `std` macro-mode object | 772 KB | 511 KB |
| Warm check | 1.08–1.09 s | 1.07–1.08 s |
| `when` call | 744 µs | 767 µs |
| `keep` call (closure library) | 13.8 ms | 13.3 ms |

## Findings

### Task 1

- **The `derive_eq` failure.** In `@all(@derive_eq, @derive_debug) typegroup
  Switch { … }`, the derives write `impl Eq Switch` and `impl Debug Switch`.
  The `Switch` in those impls carries the derive's module (`std.cmp`) as its
  definition module, and the closure lookup searched only that module, so the
  impls' self types resolved to nothing. An impl with no resolved self type
  joins any closure that holds its trait, as if it were for a builtin type. So
  `when`'s closure, which holds `Eq` and `Debug`, took the user's whole
  generated group, whose bodies reach `std.string`'s `Debug` and `decode_at`.
  Both use `when`, so `when` needed itself.
  - Fix (`macro_expand/closure.rs`): as in name resolution
    (`lookup_unqualified_type`), a name its definition module doesn't declare
    is looked up at the use site. A self type may also resolve to a macro
    call's unit, such as the `typegroup` call, because that unit declares the
    types its expansion does.
  - **The cause.** Bisecting from `88fdea78` to `686679d2` gives `1d473565`
    (Phase 4 task 6). The test passed before it. That commit made every quoting
    macro's closure include `__quote`, `Parse`, `Sequence` and `Splice` with
    their impls, which brought `Eq` and `Debug` into `when`'s closure. The
    lookup fault dates from `5da38086` (Phase 1), and the closure rules
    haven't changed since. The same commit rewrote `std` modules without `if`;
    the cycle doesn't pass through a rewritten item, but the two halves of the
    commit weren't tested apart.
- **The type-definition cycle.** `seed_constructors` and
  `seed_singleton_values` (`typecheck.rs`) walked hash maps, so the first
  declaration resolved, and the one the cycle is reported at, changed from run
  to run under either engine. They now go in declaration order:
  `type A wrap B` / `type B from (I32 | A)` always reports `B`.
- **The blank output line.** It came from stack overflows, not crashes in
  general: the runtime prints an empty line before its overflow message, and
  only the message was filtered. Blank lines at either end of a dead server's
  standard error are now dropped too (`crash_output` in `client.rs`).
- **Another ordering fault.** The first two `compare-engines.py` runs differed
  by one integration-test source: two macro definition errors came out in
  either order under both engines, at `3534a88f` too. `validate_definitions`
  (`macro_expand.rs`) walked the definitions' hash map; it now goes in
  declaration order.
- **The comparison.** The 132 remaining differences are the kinds Phase 4
  listed (macros without a declared result type, ownership differences, macro
  code valid only when interpreted, wording and ordering). The cycle-naming
  difference is gone. The integration tests' sources grew by two inputs, the
  new tests, which match.

### Task 2

- **The rule.** `validate_definitions` (`macro_expand.rs`) reports each
  parameter of an unannotated macro that has no type, at the parameter. The
  message names the parameter and the macro and gives both fixes: annotate the
  macro, or give the parameter a type. Both engines run this check, so they
  word it the same. A macro with an annotation types its parameters from it,
  as before. The check applies to modifier macros too, so `macro @same = item
  => item` becomes `item: Item => item`.
- **Removed.** `pattern_meta_type` no longer reads an untyped binding or
  wildcard as `SyntaxNode`. The unit test that asserted no entry function for an
  untyped parameter now expects one for a typed parameter. `lambda_parameters`
  still returns nothing for an untyped slot, which can no longer reach it. `inferred_macro_signature` still falls back to `SyntaxNode`, only
  so checking continues after the error is reported.
- **Sources changed: 28 and one unit test.** All used `Expr` except where the
  macro read something else: `passthrough` passes its argument to a function of
  `SyntaxNode`, and the modifiers' item parameters are `Item`.
  - `compiler.rs`: 12 sources, plus the `check_program.rs` unit test.
  - `modules.rs`: 6 `reveal` macros.
  - The language server's unit tests: 10 sources in `semantic.rs`, `hover.rs`,
    `completion.rs`, `definition.rs` and `mod.rs`. Hover signatures for an
    unannotated macro now read `Expr -> Expr`, not `SyntaxNode -> Expr`.
  - `Staple.md`: the `choose` example, and the sentence saying an omitted
    parameter type means `SyntaxNode`.
  - No standard-library or example macro had an untyped parameter. The
    integration tests' sources found by the dump are all fixed; the only two
    that still report the error are the new tests'.
- **No test showed an untyped parameter working**, so none changed to expect
  the error. The new ones do: one non-ignored test in `compiler.rs`, and two in
  `compiled_macros.rs` (ignored, like the other compiled-engine tests): typed
  parameter and annotation both run compiled, and an untyped parameter, alone
  or mixed with a typed one, is rejected by both engines with the same
  diagnostic.
- **`compare-engines.py`** counts ``could not be run as compiled code`` in every
  output, lists each input and exits non-zero. It found none, so no input
  needed a fix.
- **The comparison.** The same 132 differences as at task 1, and 6 more inputs
  that match (the new tests' sources). The expansion comparison matches
  because no standard-library, example or fixture input changed.

### Task 3

- **The rule.** Every `parse_quote` needs a contextual type from an annotation,
  `T ::`, or the macro's declared result type, as in an unannotated function.
  A whole-body `parse_quote` does not fix the macro's result, so `macro bare =
  expr: Expr => parse_quote { $expr + 1 }` is rejected, and so is a bare splice
  such as `macro m = ty: Type => parse_quote { $ty }`. Both engines give
  ``parse_quote` requires a contextual syntax type; annotate the binding, use `T
  :: expression`, or declare the macro's result type`. `Parse.parse` and
  `Parse.parse_all` with no target give the interpreter's existing ``Parse.parse`
  requires a contextual `Result<T, ParseError>` type or an explicit type
  argument` from both. Both texts are constants in `macro_expand.rs` that the
  type checker uses too. `macro identity = expr: Expr => expr` stays valid.
- **The interpreter.** An unannotated macro whose body didn't show a result got
  `SyntaxNode`, which became the quote context of every `parse_quote` in the
  body, and `inferred_result_meta_type` also read a result from a quotation's
  shape, through blocks and `match` arms. Now only a `quote` (`Syntax`), or a
  `T ::`, fixes an inferred result, and `MacroDefinition::result_unconstrained`
  marks the rest: no quote context, and the body is checked against an unknown
  result. The static check rejects a `parse_quote` with nothing expected. The
  runtime reads the type the static check recorded for the quote's position
  before the macro's result, so `item_identity parse_quote { type G }` takes
  `Item` from the helper's parameter. Modifier macros keep `Item` as their
  declared result.
- **The compiled engine.** It never inferred a result from a `parse_quote`;
  block, `match` and whole-body tails were rejected with `no trait implementation
  or matching bound is available` and cascades such as `the type of `v` is not
  available here`. A `Parse` member reached with nothing fixing its type now
  gets the shared text (`typecheck.rs`, `resolve_trait_method_use`), and a trait
  call on an argument that is already an error reports nothing more. The
  closure check (`check_program.rs`) was left as `88fe7bc2` made it, assuming no
  result for an unannotated macro, so it agrees with this rule.
- **More changed than the plan's 25.** The interpreter inferred a macro's result
  through block tails, `match` arms and whole-body quotations, which the
  compiled engine never did, so far more sources relied on it than the 25
  macros Phase 4 counted: about 60 tests at first, and about 190 macro
  definitions once whole-body quotations went too.
- **Sources changed.** No standard-library, example or fixture macro needed a
  change; the expansion comparison is unchanged.
  - Declared the macro's result type: about 180 macros, `Expr -> Expr` or `Item
    -> Item`, in `compiler.rs`, `modules.rs`, `char.rs`, `track_caller.rs`,
    `staged.rs`, `staple-cli`'s `compile.rs` and the language server's unit tests.
  - `T ::`: 13 quotations, in the constructor tests (`Parenthesized`, `Braced`,
    `Separated`), the `ModifiedItem` argument, three macros that must keep their
    parameter shape (`conditional`, `same`, `here`), and three `Staple.md`
    samples (`conditional`, `replace_argument`, `define_alias`).
  - Annotated a binding: 5 (`unmoved`, `moved`, `committed`, and the two
    `generated: Item` bindings in `derive_default.rs`).
  - `derive_default.rs`'s `@describe` still differs between the engines for a
    reason that has nothing to do with this: its `move` marker disagrees with
    the annotation (task 4).
- **Tests.** `compiler.rs` (interpreter) and `compiled_macros.rs` (ignored, both
  engines with equal diagnostics): `identity` accepted; `bare`, a bare splice, a
  binding, a block tail and `Parse.parse_all` with no target rejected; each of
  the three fixes accepted. `a_parse_quote_result_needs_a_type` still expects
  `untyped` to be rejected; it now matches the `parse_quote` message, since the
  expander reports it before the closure check does.
- **The comparison.** The standard library is 45/45. The rest, run without the
  standard library entries (they hit the known concurrent-build fault when run
  with the other inputs, 7 of them in the first try), was 1935/2052 with 117
  differences, against 132 before the task, and none says `could not be run as
  compiled code`. The input count is higher than before because the dump now
  holds 1865 test sources: 1855 existed before any change in this task and the
  rest are its own tests; the earlier runs' 1810 are not explained.

### Task 4

- **The closure check under the interpreter.** `check_before_run`
  (`macro_expand.rs`, `staged.rs`): when a macro outside the standard library is
  made ready, `prepare_compiled_macro` builds the same closure-only check
  program the compiled engine builds, resolves and type-checks it, and reports
  failures at the call like a failed library build, before the macro runs. The
  standard library's macros are skipped (they are checked with the library, and
  the closure check of the whole corpus stays clean). The interpreter's own
  static check still runs for the contextual types it records, but its
  complaints are dropped once the real check passed. `STAPLE_CHECK_MACRO_CLOSURES`
  unset means this check; `0` turns it off; `1` or `all` keep the old
  after-expansion check (the closure script uses `all`).
  - **Cost.** The closure-only check program is small: a one-macro program went
    from about 0.33 s to about 0.36 s with `staple expand`, and a program with
    only standard-library macros is unchanged except for cloning the program
    once per expansion (about 0.05-0.1 s on a loaded machine). The
    after-expansion check checks every dependency package whole and costs 6 s
    for the standard library alone (0.3 s to 6.4 s on a program of one `if`),
    which is why it is not the default. The full workspace run took about the
    same time as before.
- **Wording (Decision 5).** A `panic` in macro code reports ``at <file>:<line>:<column>``
  after its message, with the standard library's files under `std/`, as compiled
  code does, and the `while expanding macro` line is no longer dropped after a
  panic or `compile_error`. A syntax fragment read back from compiled code keeps
  line and column in its diagnostics (they said `at byte N`).
- **A modifier's argument (Decision 13).** `@replace(42)`'s argument is the
  whole group `(42)` under both engines, as for any `Parenthesized<X>`
  parameter. The first version of this task made both bind the contents
  instead; that was reverted after review.
  - The interpreter binds the group (`modifier_argument_group`) and checks a
    modifier's parameters as declared. An unannotated modifier's
    `value: Expr` is no longer wrapped in `Parenthesized` for it.
  - The check program and compiled calls type and pass the group again
    (`checked_annotation` is gone; `modifier_arguments` passes the group's
    tree).
  - Fixed on the way, an older interpreter fault: a one-slot group's pattern
    matched a one-element product instead of the contents, so
    `Parenthesized (Ident "a")` never matched `(a)` in any macro, while
    compiled code matched it.
  - Sources: the 10 modifiers with an argument in `compiler.rs`, one in
    `derive_default.rs`, the harness's `@tagged`, `examples/macros.sta`'s
    `@replace` and `Staple.md`'s. Each takes the contents with
    `let Parenthesized (x) = Clone.clone argument`, or matches
    `Parenthesized (…)`. Test `a_modifier_argument_is_the_whole_parenthesized_group`.
- **Docs.** A documented item given to compiled code lost its comments when the
  argument was written from tokens. Doc comments are now written in front of the
  item's tokens, and a parsed doc modifier is written as text. This fixes the
  common case; four inputs still lose docs (below).
- **Sources changed, by kind.** All in the compiler's tests, the harness and a
  unit test in `staged.rs`; nothing in the standard library or examples.
  - Missing imports: `with_syntax_imports` (`compiler.rs`) now imports every
    `std.syntax` name a source mentions as a word, except one it declares.
  - Moving out of a borrowed parameter or match subject, about 45 macros and
    helpers: `move` on the parameter (`move Braced<Syntax> -> Expr = move body`
    in 26 places, `(move ty: Type; value: Expr) => Item :: …` where a slot needs
    it, since `move` cannot be written in a slotted annotation), or
    `Clone.clone` of the value or of the field (`Clone.clone value.callee`).
  - Refutable `let Ok x = Parse.parse …` (11): a `match` on the result.
  - `?` in a macro whose result is syntax: a `match` that panics on the error.
  - `Sequence` written as a product or as a list pattern: `Sequence (first,
    rest)` nested, and `Sequence (first: …, rest: …)` to construct. The
    interpreter reads `Sequence (a, b)` as a list and compiled code as a cons
    cell; use `first` and `rest` names so they agree.
  - Modifier macros with an argument: `move` on `item` cannot be annotated, so
    `item` is borrowed and cloned (`Clone.clone item`).
  - Other typing the interpreter let through: `collect` without a target type,
    `let apply = pair value` (partial application of a slotted function),
    an unannotated `Sequence ()`, opaque `UnstructuredItem`/`UnstructuredModifier`
    matched as a pattern, `Parse` impl arms returning `failure`, juxtaposed
    arguments that fill one slot (`pair ...(a; b)`), and a closure writing a
    captured binding (removed: it needs `state.write`, which macro code can't
    have; the test is renamed `mutates_call_syntax_with_value_semantics`).
  - Wording: 14 expectations moved to the compiled engine's text, among them the
    `panic` position and trailer, `unknown name`, `product has no element named`,
    `cannot write through `value`; its binding is not declared `mut``, and
    `no trait implementation or matching bound is available`.
- **Stage cycles.** Already deterministic since task 1 (declaration order); no
  comparison input reports a cycle in another order any more.
- **Remaining `compare-engines.py` differences (24 inputs).** The plan expected
  four inputs that only the interpreter rejects. There are eight, and sixteen
  more of other kinds.
  - Only the interpreter rejects (8): a bare `Sequence` or `Separated` splice in
    expression and in nested item position (2); `Syntax` as a `parse_quote`
    context (1); `Parenthesized<(Expr, Expr)>` as one (1); a visibility spliced
    where an expression goes (1); `Ident<String>` as one (2, the same source
    twice); and `Show.show 1` with two integer impls, which the interpreter calls
    ambiguous and the type checker defaults (1). All are limits of the
    interpreter's evaluator; they go with it in Phase 6.
  - Both reject with different text (8): an invalid quotation result or bare list
    splice in type and pattern position, where the interpreter reports the
    quotation and compiled code reports the parse error (`invalid`, `bad`,
    4 inputs), an empty `Separated` with a trailing separator (2), a visibility
    spliced onto a destructuring `let`, which the interpreter reports at the
    splice and compiled code as a parse error (1), and a `@again` cycle whose
    location is read from different tokens (1).
  - Intended: a loop that never ends reports the interpreter's step limit or the
    compiled call's 10 s limit (1).
  - Compiled bugs, not intended (7): documented declarations that a compiled
    macro rebuilds with `Clone.clone` or a `typegroup` still lose their docs
    (4 inputs; the arguments carry them, the rebuilt `Item` does not), an
    `Ident` with an invalid spelling panics the server's Rust code instead of
    reporting an error (1), `macro refuse = value: Expr => compile_error "…"`
    fails to lower (1), and splicing a `TypeParameters` header in front of
    `wrap pub $argument` loses the `wrap` (1). These need work in
    the runtime or the standard library's `syntax` module; task 5 fixes them.
  - `compare-engines.py` now drops the process-specific thread number from a
    crash report, which made a stack overflow differ from run to run.
- **Counts.** The rest without the standard library: 1935/2052 (117) before,
  2025/2052 after the first pass, 2028/2052 (24) after fixing three sources the
  engines read differently. The dump holds 1865 test sources both times.

### Task 5

- **Documented declarations (`Clone.clone`, `typegroup`, and derives, 4 inputs).**
  - `parse_leaf_intrinsic` (`intrinsics.rs`) decoded `Item` values without
    calling `include_leading_docs`, and `include_leading_docs` required
    `Arc::ptr_eq` on `tokens` even though `parse_fragment_with` copies tokens
    into a new `Arc`. Both `parse_leaf_intrinsic` and `include_leading_docs` now
    keep leading `///` comments on copied slices, so `Clone.clone` and `typegroup`
    items retain their origin's docs.
  - `modified_item_syntax` (`intrinsics.rs`) placed outer modifiers directly
    before an inner item's `///` comments, which `parse_anchored_item` skipped
    as trivia; leading `///` comments on the inner item are now written as
    `@doc(…)` modifiers after `modifiers_syntax` so doc order matches the
    interpreter.
  - `with_docs` (`compiled_call.rs`) only checked the first token for `///` and
    was blind to `Item::Modified`, duplicating docs when outer modifiers
    preceded `///` (e.g. `@derive_eq @derive_default @derive_debug /// …`). It
    now recurses into `Item::Modified` and looks for `///` among the comments
    and modifiers that lead the item before prepending its docs. It first
    scanned up to a fixed list of declaration keywords, which left out `macro`,
    `mod`, `typegroup` and `companion`. No input was found where that mattered
    (a `{` in the list stopped the scan before a body), but the walk does not
    depend on the list. Its skip after a modifier's name first passed over
    `///` comments too, which repeated the docs of `@derive_eq @derive_default
    @derive_debug /// …` three times; the full comparison caught it.
  - The `@doc(…)` text was escaped with Rust's string escaping, which leaves
    `$` alone, so a doc mentioning `$price` became an interpolation and the
    compiled engine rejected the `@doc`. It now uses `string_literal::encode`.
- **Invalid `Ident` spelling (1 input).** `ident_syntax` (`intrinsics.rs`)
  now checks the lexed tokens (filtering trivia) and records
  `` `{text}` is not a valid identifier spelling `` in `SYNTAX_DIAGNOSTIC`,
  returning `0`; `Splice for Ident` (`std.syntax`) exits on `__syntax_is_null`
  and `server.rs`/`wire.rs`/`client.rs` forward `ErrorKind::Diagnostic` at the
  macro call. Both engines now reject with the same wording.
  - Intended difference: the interpreter reports the error where the `Ident`
    is built, and compiled code at the macro call (`1cd5494643c925c3.sta`).
    Compiled code checks the spelling when the `Ident` is spliced, not when it
    is built, so the call is the nearest location it has. Decision 5 keeps a
    panic's position in the macro; this error is not a panic, and moving the
    check to construction would need a validating constructor.
- **Macros whose body is `compile_error` (1 input).** `check_binding`
  (`typecheck.rs`) gave an unannotated diverging binding `CheckedType::Error`
  instead of `CheckedType::Never`. The generated entry function then calls
  `Splice.splice result` with `result: Never`, and the type checker selects no
  implementation for a trait method applied to `Never`. Ordinary code fails the
  same way (`let value = panic "…"` then `Clone.clone value`). `lower_call` and
  `visit_call` (`lower.rs`) now lower any call whose argument has type `Never`
  and whose callee is a plain path to just the argument: the call is never
  reached and evaluating a path has no effect. (The first fix covered only an
  indirect call whose callee had no checked metadata.)
  - Not fixed: `Clone.clone (panic "…")` written inline, with no binding,
    still fails to lower, because the type checker records no type for the
    argument. That is a type-checker fault outside this task.
- **Found while testing, not fixed.** The same modifier applied twice
  (`@clone_item @clone_item type After`, where `@clone_item` returns
  `Clone.clone item`) expands under the interpreter, but compiled code reports
  "recursive modifier macro expansion of `@clone_item`". No comparison input
  covers it.
- **`TypeParameters` before `wrap` (1 input).** `type_parameters_syntax`
  (`intrinsics.rs`) closed `>` before `bounds` (`<T = I32> where Allowed T`),
  which broke `pub type $name$parameters wrap pub $argument`. Closing `>` after
  `bounds` (`<T = I32 where Allowed T>`) fixes it.

### Task 6

- **`if` is a template; `when` is not.** `if` is now five `compile_error`
  overloads and three templates: no `else`, one `else`, and an `else if` arm
  that expands to `if` on the arms after it. The compiler fills a template
  without a call under either engine. `when` stays an ordinary macro, since its
  first clause can't be split off (Decision 7).
- **Lists in expression quotations.** The interpreter couldn't splice a
  `Sequence` or `Separated` in an expression quotation, which the `else if`
  arm needs (`if $next_condition $next_consequent $rest`), and templates are
  filled by the interpreter's quote path under both engines. Such a quotation
  is now filled as tokens and parsed afterwards, as raw splices already were.
  Bare lists in type and pattern positions still report an interpreter error.
- **Self-calls.** The three "recursive macro expansion" guards for
  function-style macros are gone (expression, statement and item position);
  the modifier guard stays, so `@clone_item @clone_item type After` (task 5)
  still fails under compiled code. A macro that never finishes stops at the
  nesting limit of 128 in about 0.4 s. A diagnostic from a call a macro wrote
  of itself is reported where the outer call is, not inside `flow.sta`: the
  expander tracks the active calls and compares them by module and name, since
  each overload has its own key. A node parsed from a filled raw quotation has
  no definition module, so the macro that wrote it is read from its tokens'
  hygiene.
- **A fault the change exposed in the interpreter's pre-check.**
  `check_compile_macro_call` typed a call to a macro declared `-> Expr` as an
  `Expr` value, when the call expands in place to whatever the expression
  evaluates to. The derive helpers in `std.cmp` and `std.hash` write `if …
  { parse_quote … } else { parse_quote … }` and failed with "expected `Item`,
  found `Expr`". The old `if` had no declared result, so it never hit this; a
  non-template macro declared `-> Expr` failed the same way before this task.
  Such a call is now typed as unknown, and the expansion is checked.
- **Diagnostics.** Every `if` form and error case (11 sources) gives the same
  output before and after under both engines, with each binary reading its own
  standard library. A call with too few arguments again gives "no overload of
  macro `if` matches this invocation": an overload with a top-level `Sequence`
  takes other counts too, so the arity message, which listed "2 or 3 or 4 or
  5", is not given for such an overload set.
- **Tests changed.** The recursion test now expects the nesting-limit message;
  the expression case of the interpreter's bare-list test is removed, as it now
  expands; the single-file engine test asserts that `if` makes no server call.
  New: a macro that expands to itself on its remaining arguments, an expression
  template that splices a `Sequence` as call arguments, and `apply` in the
  engines' shared macro test.
- **Stage cycles.** None: the standard library 45/45 under both engines, and
  `check-macro-closures.py --mode all` clean.
- **The comparison.** 17 differences, from 18: the expression bare-list splice
  now expands under both engines, and its test case is gone. The rest are the
  ones recorded in task 4 and task 5: 7 that only the interpreter rejects, 8
  that both reject with different text, the step limit against the 10 s limit,
  and the invalid `Ident`'s location. The full run first showed 14 in 2052
  inputs: the bare-list test panicked on its expression case before its type,
  pattern and nested-item sources reached the dump. After the test fix those
  three were compared on their own and differ as recorded.
- **Speed.** The compiled engine's B3 is 34% faster and within 4% of the
  interpreter; its B3 makes 19 server calls, all `when`, against about a
  thousand before. The interpreter is unchanged: it filled `if` with its own
  evaluator before and fills the template with the same quote path now.

### Task 7

- **What came back.** Every use the branch rewrote was in `1d473565` (Phase 4,
  task 6); no other commit removed one. Its standard-library changes were
  reversed with a three-way merge onto the current files. Two files conflicted
  only where later commits had added comments (`number.sta`) or the
  `ConversionError` declaration (`convert.sta`); both kept the later text.
  - All 96 rewritten `if` lines and all 6 `while` lines came back, in 13 files,
    `std.syntax` among them. No `for` had been rewritten (the matches were in
    comments).
  - `when` came back outside `when`'s closure: `char.is_whitespace`, `Divide`
    for the five signed integers, `ShiftLeft` for all ten integers, and
    `Debug` for `Char`.
- **What stayed rewritten, and why.** 51 items keep `match`, because they are
  in `when`'s closure, so a `when` in them is a stage cycle that expansion
  reports under both engines: `Ord` (10 impls) and `PartialOrd` (12) for the
  numbers, `Remainder` (5) and `ShiftRight` (10) for the integers, `TryConvert`
  to `Bool` (10 numbers and `String`), `Char.len_utf8`, `encode_utf8` and
  `checked_conversion`. They were found one at a time: expansion names the item
  that both needs `when` and is needed by it, and that item's restored hunks
  were put back as `match`. An `if` nested in a reverted `when` (the `USize`
  and `ISize` shift bounds) is restored inside the `match`.
- **Those items as `if` chains** (the user's decision after the first commit).
  The 50 that branched on `Bool` are now `if … else if … else` chains, which
  read as the `when` did and, as templates, can't cycle. `TryConvert String
  Bool` stays a `match` on string literals, which doesn't branch on `Bool`. The
  restored `when` uses outside the closure stay `when`. Each `if` is a template
  expansion, one per `else if` level, where a `match` needed none: B1 is about
  15–20 ms slower than with `match` under both engines (side by side on the same
  binary, about 0.15 ms per expansion). Task 8's call-cost work covers filling
  templates too.
- **The implementor rule** now covers `when` alone, in its own closure.
- **A modifier written twice** (fixed at the user's request; found in task 5,
  whose test used two different modifiers to avoid it). Under the compiled
  engine, `@m @m item` reported "recursive modifier macro expansion" unless
  `@m` was a template. The guard lets a modifier re-enter only when the
  invocation was pending on the outer application's input, and it recognized
  that by syntax ID; compiled code returns its result as tokens, parsed again
  with new IDs. A pending modifier is now also recognized by where it was
  written (its source, line and column), which survives that parse; one the
  macro quoted or built was written in the macro, or nowhere, so it is still
  reported. Tested under both engines: the doubled modifier expands the same,
  and a non-template modifier that quotes itself is reported the same.
  Not fixed: a modifier built with constructors, not quoted, is reported at
  `line 1, column 1` by the interpreter and at `byte 0` by the compiled engine,
  since the compiled engine's node has no location.
- **Speed.** Compiled B1 is 7% slower than after task 6 (0.366 → 0.390 s):
  B1 makes 38 `when` calls instead of 19, at about 1 ms each, because the
  restored `when` uses outside its closure each run as a call. The interpreter
  is 3% slower on B1 (0.341 → 0.351 s). Task 7's check that B1 and B3 don't get
  slower is not met; see the status row.

### Task 8

- **Stream starts.** The wire decoder registers where each slice starts (offset,
  line and column) against its token stream. The parser, `line_column_at`,
  `describe_position` and `fill_quote` count from that start, so a fragment is
  parsed as itself, with no `stream_prefix` padding to the slice's offset, and
  its line table covers only the fragment. The wire format is unchanged; the
  decoder now rejects a slice whose start has a zero line or column, or whose
  first token is not at the start.
- **A location fault this exposed.** `fill_quote` assumed the stream was the
  whole file and counted lines from byte 0. With fragments, a quoted modifier's
  location came out at line 1 (the self-emitting modifier test caught it). It
  now counts from the stream's start.
- **Not changed: parser copy streams.** The client parses a fragment into a
  fresh copy stream with no registered start, which still counts from byte 0 of
  that copy. Nothing reads a position from those today.
- **Whole-list join** (at the user's request). `__join_field_syntax` and
  `__join_separated_syntax` copied everything joined so far for each element,
  so a product of n fields cost O(n²). They are replaced by a join builder:
  `__join_begin` (a separator) or `__join_fields_begin` (`, `), `__join_push`
  for each element and `__join_end` (with a trailing-separator flag), which
  joins in one pass. One element with no trailing separator is returned as it
  is, as before. The builder is fed one element at a time, like `__quote`, so it
  doesn't depend on how `Sequence` is laid out, and won't change when
  `Sequence` and `Separated` are implemented by `List`. `__append_separator_syntax`
  is gone too. Compiled `derive_eq` on 50 fields: 1180 → 980 µs per call. What
  is left is mostly per field: each field is parsed again (`product_field`) and
  its type classified on every call.
- **`if` in `std.syntax`'s compiled-only helpers** (fixed at the user's
  request). `expand_item` skips the body of any `def` whose signature mentions
  `Syntax` (`binding_is_compile_time_helper`, from before compiled macros);
  compile-time items get their bodies expanded separately, by
  `expand_compile_time_helper` or `expand_unit`. `@compiled_only` items went
  through `expand_item` alone, on both paths that expand them (a closure
  library's items, and the standard library's check program), so an `if` in
  one stayed unexpanded and resolve reported "macro `if` must be invoked".
  Both paths now also call `expand_compile_time_helper`, which looks through
  modifiers such as the `@doc` a `///` comment becomes. The two joins that take
  `trailing` use `if`. A user's helper `def` was never affected: one taking and
  returning `Expr` with `if` or `when` in its body expands and runs the same
  under both engines. No separate test: the standard library's own
  `join_spliced` (documented, compiled-only, with `if`) is in every closure
  library, and without the fix every compiled-engine test fails. `std.syntax`
  still has about 114 `Bool` `match`es; those in compiled-only helpers can now
  be written as `if` (not done).
- **Measuring the server.** Its stderr isn't forwarded and `sample` misses its
  short bursts, so these figures come from timing written to a file inside the
  server.
- **Decision 6.** Compiled B1–B3 are within 25% of the interpreter (6%, 10%,
  4%). The closure-library target is task 9's.

### Task 9

- **Lowering seeds only the entry functions.** A closure library's lowering
  seeded every module initializer and every non-generic function outside the
  prebuilt packages, so it lowered most of the standard library's macro-mode
  code (already in the dependencies' objects) only for codegen to skip it.
  `Lowerer::with_entry_roots` names the functions to seed instead; the macro
  backend passes its entry functions. Initializers are still seeded, and
  everything the entries reach is lowered as before. Lowering 1.70 → 0.62 s.
- **The type check repeats the standard library's.** Each closure library's
  check program is its closure, about 1,500 items, nearly all of them the same
  standard library items in every library (`std.number` 539, `std.syntax` 342,
  `std.ptr` 59, `std.string` 58, …); the user's module had 5. A trait the
  closure uses brings every standard library implementation of it. Per phase
  (one cold library): setup and seeding 0.25 s, top-level items 0.13, function
  bodies 0.34, effects 0.23, building the typed module 0.07, ownership 0.22.
  Every phase scales with the whole check program.
- **Caching it isn't practical as things stand.** Each closure library is its
  own check program with its own syntax, symbol, function and type ids, so the
  standard library package's checked results can't be reused without
  identities stable across programs. Checking fewer bodies doesn't help
  either: skipping the non-generic standard library functions with a declared
  result (an experiment, reverted) saved about 0.12 s (items and effects),
  left function bodies at 0.34 s (mostly generic code and implementation
  methods, which lowering needs), and broke mutation inference ("cannot write
  through `bytes`" in `std.string` and others). What would work: a closure
  that brings only the implementations it can reach, which shrinks the type
  check, lowering's snapshot and the fingerprint together (not measured).
- **Other remaining costs.** The fingerprint (0.4 s) hashes a debug rendering of
  the whole check program; hashing the source items or the dependency
  fingerprints plus the closure's own items would be cheaper. Lowering's
  snapshot of the typed program (0.27 s) also covers the whole check program.
- **Decision 6.** A closure library is about 2.8 s, not under 2 s. The type
  check alone is 1.2 s. The user's decision: record the miss and move on.

### Task 10

- **Pruning keeps what another process may be using.** A build that writes an
  artifact still prunes the older fingerprints of the same name in that
  directory, but now skips any file modified in the last 24 hours
  (`cache::RECENT_USE`). Loading a macro library from the cache (a package
  library with its macro-mode object, or a closure library, and any library
  `ensure_library` finds) sets its modification time to now
  (`cache::mark_used`), so a library one process loaded survives another's
  prune. No lock files.
- **Ordinary build objects aren't marked on use.** Their modification time is
  how the incremental tests see that an object was reused rather than rebuilt,
  and nothing loads them while another build runs. They get the 24-hour rule
  too, so an object is no longer pruned the moment another fingerprint is
  written.
- **A manifest waiting for its library.** A build renames its manifest into
  place before its library, and pruning removed a manifest without a library
  as stale, so a concurrent prune could delete it in between. The 24-hour rule
  covers this too; a unit test checks it.
- **Only code outside a quotation rebuilds a closure library.** A quotation's
  text is filled in from a template, so changing it changes no fingerprint. The
  pruning test changes a `let` in the macro body instead.
- **The standard library in parallel.** `compare-engines.py` on the standard
  library's inputs with the default jobs (half the cores): 45/45, no input
  reporting ``could not be run as compiled code``. Before, parallel runs lost
  cached closure libraries; `verify.sh` no longer runs them one at a time.
- **One timeout under load.** The full tier's parallel run was 44/45:
  `stdlib/hash.sta` stopped with "macro `when` did not finish within 10 s" in
  `std.string`. The limit is per request to the macro server, so a slow machine
  can hit it on a call that normally takes well under a millisecond; it is not a
  lost library. Three more parallel runs of the same binary were 45/45. Not
  changed: raising the limit, or not counting time spent waiting for the CPU,
  is a separate decision.

### Task 11

- **The backend is in the compiler.** `staple-compiler`'s `macro_build` module
  holds the backend (`CompiledMacroBackend`, from the CLI's
  `CliMacroBackend`), the cache with its fingerprints and the object cache of
  ordinary incremental builds, and the host linker invocation. The server
  client was already there. `MacroBuildConfig` says where the server is, the
  compiler's identity and the shared cache directory; the CLI passes its own
  (`for_current_executable`: itself as the server, a hash of its bytes, the
  user cache) and keeps only argument parsing.
- **`NameResolver` has an engine.** `with_macro_engine` and `with_macro_build`
  set it; `NameResolver::new()` reads `STAPLE_MACRO_ENGINE` (`interp` or
  `compiled`), else the interpreter, so a whole test run can switch. A backend
  installed with `with_macro_backend` still takes precedence, so the CLI's
  commands keep one backend across their phases. With the compiled engine and
  none installed, the resolver starts one for its own resolution. The language
  server asks for the interpreter explicitly until task 13.
- **The server for the compiler's tests.** A `staple-macro-server` binary in
  `staple-compiler` runs the same server code. `MacroBuildConfig::for_embedding`
  finds it through `STAPLE_MACRO_SERVER`, or beside the running executable or
  in its parent directory, where Cargo puts it next to the test executables.
- **One cache per compiler build, under `target/`.** Each test executable has
  different bytes, so the CLI's identity would rebuild the standard library's
  package library once per executable. Embedded use takes a hash of the
  compiler's sources (`staple-compiler`, `staple-syntax`, `staple-project`,
  `Cargo.lock`), computed by a build script, so every test executable shares
  one library until the sources change. The cache is
  `target/<profile>/staple-macro-cache` (or `STAPLE_MACRO_CACHE`). Threads of
  one process build each library once: a lock per library name and fingerprint
  makes the others wait and then find it in the cache.
- **The suite with the compiled engine.** 1.13 times the interpreter's time
  cold and 0.89 times warm, inside the 2× limit; see Measurements. The cold
  run's extra time is closure libraries, mostly in `tests/compiler.rs` (about
  360 s) and `tests/modules.rs` (about 100 s): many tests declare their own
  macros, and each closure is its own library.
- **16 tests fail under the compiled engine, all in `tests/compiler.rs`.** None
  is a fault of the move:
  - 7 assert that the interpreter rejects an input compiled code accepts, the
    inputs task 4's Findings list (`Ident<String>`, `Syntax` and
    `Parenthesized<(Expr, Expr)>` as `parse_quote` contexts, a visibility where
    an expression goes, `Show.show` with two integer impls, a bare `Sequence`
    splice);
  - 5 assert the interpreter's wording where both reject (an invalid quotation
    result, a bare list splice in type position, an empty `Separated` with a
    trailing separator, a visibility on a destructuring `let`);
  - 1 asserts the interpreter's step limit, where compiled code reports the
    10 s limit;
  - 3 load an edited standard library file from memory
    (`intrinsic_registration_checks_names_and_loaded_modules`,
    `recursive_constructor_stdlib_contract_and_validation`,
    `validates_the_standard_library_string_representation`). A package's
    fingerprint hashes its files on disk, so the cached standard library
    library is used for the edited program: `when`'s closure no longer
    resolves, and the expected error comes out wrapped in "while preparing
    package `std`" and repeated. An edited source the disk doesn't have, such
    as a language server's unsaved buffer, has the same problem.

  Task 12 has to settle these before the tests default to compiled code.

### Task 11a

- **A cold closure library takes 1.86 s, under Decision 6's 2 s** (2.77 s
  before); see Measurements. Three changes:
  - **The fingerprint skips covered packages.** A closure library's
    fingerprint hashed every item of the check program. It now hashes only
    the items outside the packages whose own fingerprints it includes: a
    package's dependencies, and the standard library for itself and for a
    program outside any package (a lone file's module has no package, and its
    graph's only package is the standard library). 0.40 → 0.00 s.
  - **It links the packages' objects.** A closure library emitted the whole
    program, standard library included. It now emits only its own package, or
    the modules outside every package, and links the other packages'
    macro-mode objects, which their package libraries already built. Codegen
    0.45 → 0.10 s.
  - **It lowers only its own package.** `Lowerer::with_linked_packages` names
    the packages linked instead of lowered: their non-generic functions are
    declared, not lowered, like `with_prebuilt_dependencies` does for every
    package but the root. Lower 0.64 → 0.47 s.
- **Ownership and effects weren't skipped.** Lowering reads ownership facts
  (moves, unique values, borrowed captures) for every body it lowers, and
  effects feed the types. Now that linked packages' non-generic bodies aren't
  lowered, their checks could be skipped too; not done, since the target was
  met.
- **Lowering's snapshot wasn't narrowed.** Snapshotting only what the entry
  functions reach touches every later lowering pass; lowering only the owned
  package got most of the same saving.
- **The standard library's own macros gain less.** Their libraries own the
  standard library's package, so they still lower and emit it (lower about
  0.64 s, codegen 0.45 s); they are built once per compiler and cached.
- **The type check is now two thirds of a build** (about 1.23 s), for the
  reason task 9 found: no checked interface of the standard library to check
  against.
- **Edited dependency sources.** A closure library's fingerprint no longer
  hashes the standard library's or a dependency's items, only those packages'
  fingerprints, which hash their files on disk. So an in-memory edit of one of
  those files is now missed by closure libraries too, as task 11 found for
  package libraries; task 12 settles both.

### Task 12

- **Decision 6's targets were met** before the switch: B1 to B3 7%, 10% and 4%
  over the interpreter (limit 25%), a cold closure library 1.86 s (limit 2 s).
- **Compiled code is the default.** `MacroEngine`'s default is `Compiled`, so
  every command, `NameResolver::new()` and the compiler's tests use it;
  `STAPLE_MACRO_ENGINE=interp` and the hidden `--macro-engine=interp` select
  the interpreter. `staple package` forwards the interpreter to the commands
  it runs instead of compiled code.
- **Commands kept the engine they were given.** The CLI's resolvers were
  `NameResolver::new()`, which would now read the environment and start a
  backend of their own, so `--macro-engine=interp` stopped reaching them; they
  take the command's engine. Building a dependency's object
  (`emit_dependency_object`) used the environment's engine with no backend
  installed; it now installs one like the other commands.
- **The CLI's own tests use the embedding server.** A test executable can't
  serve macros, so under `cfg(test)` the CLI's commands take
  `MacroBuildConfig::for_embedding()`. The language server's tests resolve
  through the server's own resolver (`lsp::resolver`, the interpreter until
  task 13); with a compiled resolver each, they ran out of processes.
- **The standard library's notice.** A command that builds the standard
  library's macros because no cache has them prints `staple: building the
  standard library's macros; later builds reuse them` once (Decision 6).
  Embedded use doesn't print it. A cold build takes about 58 s alone (about
  80 s with the test suite running); the install script prebuilds it.
- **In-memory edits reach package fingerprints.** `Program` keeps the sources
  it loaded from memory (`edited_sources`), and package fingerprints hash
  those instead of the files on disk. This settles task 11's and task 11a's
  note: an edited standard library file builds its own package library.
- **A failed package library is reported once.** The errors of a package
  whose library fails to build are prefixed `while preparing package `NAME`:
  `, the package isn't tried again in the same backend, and exact duplicates
  are dropped (each macro of the nested build that needed it repeated them).
- **The 16 tests that failed under compiled code now expect it** (Decision
  5):
  - the 7 inputs compiled code accepts now resolve;
  - the 5 shared rejections expect compiled code's wording (`macro `NAME`
    panicked: expected ...`);
  - the infinite loop expects `did not finish within`;
  - the 3 standard-library edits pass with the fingerprint change. Two
    diagnostics change: removing an intrinsic's declaration reports an
    unknown name, and the `@recursive_constructor` case that marked a
    non-compiler-owned type now reports the standard library type check,
    since the standard library's macros are built, and their checks run,
    before the whole-program check that gave the old message.
  - `rejects_malformed_separated_syntax` lost its second part, the same input
    as the comma-products test.
- **Incremental builds install macro libraries.** `staple build` of a package
  puts the package's macro library beside its objects, and loading a library
  sets its modification time (task 10). The incremental tests count it and
  compare only the build objects' times; they share one macro cache under
  `target/tmp` (`STAPLE_MACRO_CACHE`, which `for_current_executable` now
  honours too) and drop the notice from standard error.
- **The scripts.** `compare-expansion.py capture` and `check-macro-closures.py`
  take `--macro-engine compiled|interp`, default the binary's (compiled), and
  build the standard library's macros once before their parallel runs; without
  that, every run built them at once and `stdlib/rand.sta` passed the 120 s
  limit.
- **The closure check under compiled code.** `STAPLE_CHECK_MACRO_CLOSURES` is
  the interpreter's check: with compiled code it checked macro bodies without
  expanding them, and reported `macro `if` must be invoked` and `unknown name
  `else`` in `derive_eq` for 187 inputs. Compiled code checks every macro of
  a package when it builds the package's library, so the script sets the
  variable only under `--macro-engine interp`.
- **The new baseline.** `target/verify/expansion-base` is now a capture with
  compiled code at `2c899651`; the old one, captured with the
  interpreter at `3534a88f`, is `target/verify/expansion-base-3534a88f`.
  `compare-expansion.py capture --macro-engine interp` captures with the
  interpreter until Phase 6.
- **`expand` leaves an `if` in a trait method's default body unexpanded in the
  standard library's own files**, with either engine (`std/syntax.sta`,
  `Parse.parse_all`); the same default in a user's trait expands. The
  standard library still builds and checks. The file is one of the 16 known
  baseline differences; not investigated further here.

### Task 12a

- **Every edit analyzes the whole program again, standard library included.**
  A 3-line file takes 1.5 s: the type check (730 ms), macro expansion (270 ms,
  the standard library's own macros through the interpreter), loading (110 ms),
  the completion index (100 ms), and copies of the resolved and typed program
  kept for the next edit (about 110 ms, plus 40 ms to drop them). Nothing
  depends on what changed.
- **Analysis runs on the message thread, once per `didChange`, with no
  debounce or cancellation.** Typing queues one full analysis per keystroke,
  and a hover waits behind them.
- **What depends on the macro engine:** expansion (about 270 ms a file, and
  in `macros.sta` 8.5 s more, which is the interpreter checking each user
  macro's compile-time code before its first run). Task 13 replaces this
  path.
- **What doesn't depend on the engine:**
  - the type check of the whole program, about half of every edit;
  - the completion index for files with many pipes: for each pipe expression
    `TypedModule::pipe_completion_checker` builds a checker, cloning its
    state (`std/string.sta`, 1.8 s);
  - storing results is quadratic in the file's size: `remap_reference` diffs
    the whole old and new text again for each reference
    (`TextChange::between`), and `semantic::encode` finds each token's line by
    scanning from the start of the file (`std/syntax.sta`, 1.6 s);
  - the clones and drops of the resolved and typed program (about 150 ms).
- **Decision.** The type check that doesn't depend on the engine takes most of
  a typical edit, so per this task the user decides whether to fix it before
  task 13.

### Task 12b

- **The recovery clones stay.** `resolve_program_recovering` and
  `check_recovering_or_return` clone the program before a step that may panic,
  so a panic still leaves a program to report from. Removing them would need
  the steps not to panic; they cost about 16 ms each edit.
- **Dropping the previous analysis** (about 32 ms) is what is left of keeping
  results; it frees the old typed program.
- **The completion index's floor** (about 80 ms in a file with few pipes) is
  the standard library's documentation and external symbols, rebuilt every
  edit; it belongs to task 12c.
- **Debounce.** A `didChange` only marks its document pending. The event loop
  analyzes pending documents after 100 ms without messages, when the oldest
  pending edit is 500 ms old, or before handling any request or other
  notification, so a response always reflects the current text.
- **The quick tier timed out on 31 standard library inputs** in its expansion
  capture (120 s each), right after the compiler was rebuilt; run again with
  the macro cache warm, all 232 inputs match. The warm-up that builds the
  standard library's macros before the parallel run didn't prevent it; not
  investigated here.

### Task 12c

- **Part A without the dependency-order walk.** The design proposed walking
  functions by strongly connected components of the call graph and fusing the
  effect and state-cell passes. Profiling showed the time was elsewhere:
  every pass cloned every function, and the refresh after each effect round
  walked a nested function's body from its top-level binding, from each
  enclosing function and as a function of its own. Removing those got under
  the criterion without changing the order of work, so the fixpoint is the
  same computation.
- **Walking a body once is safe.** The refresh reports a change only when it
  replaced a type; a pass that reports none has left every type as it was, so
  stopping there is still a fixpoint. The comparison switch checked that the
  fixpoint reached is the same one.
- **Only function and scheme types are refreshed.** The refresh replaces an
  expression's type only with a function type or a scheme, so an expression
  whose recorded type is neither is skipped before its type is recomputed.
  That is most of the 57,000 fewer recomputations.
- **The second effect round on `hello_world.sta`** comes from two
  generic-call effect changes; the second round still runs and changes
  nothing more.
- **Left alone:** the final pass's `record_expression_effects` is quadratic in
  nesting depth (40 ms here), and the check's other phases are unchanged.
  Part B is what removes the standard library's share of all of them.
- **The quick tier's expansion capture timed out on 24 standard library
  inputs** right after the rebuild, as in task 12b; the warm rerun matched
  232/232, and the full tier's own capture matched.
- **One run of `a_panicking_macro_reports_its_message_from_compiled_code`
  aborted**: the macro's `__quote` found no quotation template 0, and the panic
  came from a function that cannot unwind (`quote_end`), so the server crashed
  instead of reporting the panic. It passed on the next two runs; the cause is
  not known.

### Task 13

- **Per-library staleness, not cancellation on each edit.** Cancelling the
  build in progress whenever an edit arrived meant that, with edits a few
  seconds apart, no build ever finished. Each analysis instead publishes the
  libraries it lacks under a new version. A background build skips a library
  only when a newer analysis has published and no longer lacks it, so a build
  of a macro the user is not editing runs to the end.
- **The newest library is a backend mode.** The expander still asks the
  backend to prepare a library, and the analysis backend answers with the
  newest library recorded for the stable key, or with the pending diagnostic.
  No new `MacroBackend` method was needed. The trait gained `retry`, which the
  resolver uses to reinstall a shared backend before its fallback pass; before,
  a panic in the first pass lost the backend.
- **The newest libraries are kept in memory only.** A server restart starts
  with none, and libraries left by another compiler binary are never used,
  since their fingerprints differ.
- **A recorded failure is placed again when its files change.** A failed
  build's diagnostics carry spans into the source. The record keeps a hash of
  the files they point into. When an edit changes one of those files, the
  analysis still reports the old diagnostics and wants the build again, which
  moves them.
- **A pending macro hides later phases' diagnostics.** Its invocations stay
  unexpanded, so the type check would report what they leave behind. The
  "while expanding macro" trailer is also suppressed for it.
- **An edit outside a macro's closure reuses its library.** Every analysis
  numbers syntax and spans anew, so a closure library's fingerprint changed
  with any edit to its file. Each analysis then built the closure's check
  program (about 60 ms: 26 ms expanding the closure's items, 31 ms building)
  only to miss and load the newest library. `macros.sta`'s five closures and
  the standard library's `if` and `when` closures cost about 550 ms an edit
  this way. The expander now hashes the closure's source first: the text of
  its items and of the macros they call, without trivia, positions or ids.
  The analysis backend keeps the library each closure name had for each hash
  while that library was current, and uses it without building the check
  program or queuing a build. A closure holds about 1,080 items, most of the
  standard library (678,000 tokens), so each item's hash is kept for the
  analysis until the item expands again. Only the analysis backend asks for
  the hash (`MacroBackend::prepare_unchanged`); a build computes none.
- **The hash ignores the closure's package fingerprints.** The fingerprint
  includes the standard library's, so editing a standard library file changes
  every closure's fingerprint. The hash covers only the items the closure
  reaches, so an analysis keeps using a closure's library after an edit the
  closure doesn't reach. The command line still builds by fingerprint.
- **The program shell is shared, not copied.** The expander cloned the whole
  program (18 ms) for each closure it prepared; it now holds it in an `Arc`.
- **The macro server reuses what it has loaded.** Each analysis registers its
  libraries again, because templates are keyed to the analysis's module
  numbers. When a library comes back with the same path and templates, the
  client reuses the server's handle instead of loading it again, which saved
  50–100 ms an edit. A reused library doesn't count toward the load limit.
  Task 13's first measurement put the extra 550 ms down to these loads; there
  were 7 per analysis, about 25 ms each, and the closure programs were the
  larger cost.
- **The task's own commit left a dead-code warning**: the build state's
  `config` and `record` are read only by a test helper, so they are now
  test-only fields.
- **Two backends could share a temporary directory.** Its name used the
  process id and the clock, whose resolution on macOS is a microsecond, so two
  tests building closures at the same moment wrote the same `closure-0.o`.
  One cached `compiled_engine_panics` library held `compiled_engine_probe`'s
  code, and that test failed from then on. The name now adds a per-process
  counter; the two bad libraries were deleted from the cache.
- **The tiers' expansion captures timed out** right after a new binary (31,
  32 and 9 standard library inputs), as in tasks 12b and 12c; the warm reruns
  matched 232/232.

### Task 14

- **The `O1` fault doesn't reproduce.** The setup was package
  libraries at `O1` (`PACKAGE_OPTIMIZATION`), run on the current tree. The
  inputs were a program with two top-level `if`s and a later `if`, the input
  of Phase 4's two-engine test (`a_single_file_expands_the_same_with_either_engine`),
  and the 232-input expansion corpus. All passed and the corpus matched
  232/232. For forced collections, `gc.ll` was edited locally:
  - With a collection on every allocation, the test input passed. `macros.sta`'s
    `bind` call ran past 600 s; the cost is quadratic, not a hang.
  - With the collection floor lowered from 1 MiB to 4 KiB, the corpus matched
    232/232 and `macros.sta` gave the interpreter's tree.

  The built library was checked to hold the lowered threshold.
- **The derived-pointer theory doesn't fit the collector.** Marking has
  resolved a pointer anywhere from a payload's start through one past its end
  since `7ba7dfcc` (October), and `setjmp` spills registers before the stack
  scan. Both predate the fault. `gc.ll` hasn't changed since Phase 4 saw it.
  So either one of the 77 commits since then fixed it elsewhere (the macro
  runtime, lowering or codegen), or it needs a condition the description
  doesn't capture. Bisecting from Phase 4's commit would tell which; the
  user chose to close the investigation without it.
- **Package libraries are back at `O1`.** It costs nothing in build time and
  makes the standard library's library 24% smaller and its macro-mode object
  34% smaller; calls are no faster, as Phase 4 found. Closure libraries stay at
  `O0`: they are rebuilt after edits, and Phase 4 measured `O1` making their
  codegen 25–35% slower. If the fault comes back, `PACKAGE_OPTIMIZATION` is the
  one switch to turn back.

### To record

Record:

- the cause of the `derive_eq` failure (task 1);
- the test sources changed for each language decision, grouped by kind (tasks 3
  and 4);
- whether `if` and `when` became templates, and if not, why (task 6);
- which flow-macro uses went back, and which stayed rewritten and why (task 7);
- whether Decision 6's targets were met, and the user's answer if not (task 12);
- the result of the `O1` investigation (task 14);
- every remaining difference between the engines, with its reason;
- anything that changes Phase 6.
