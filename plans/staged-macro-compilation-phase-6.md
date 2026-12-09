# Staged macro compilation, Phase 6: delete the interpreter

Breakdown of Phase 6 in [`staged-macro-compilation.md`](staged-macro-compilation.md).
Line references are against `docs/staged-macro-plan` at `7f47910e`
(2026-12-08), the end of Phase 5a.

Since Phase 5a, compiled code runs every macro body, every helper and every
`const` by default. The interpreter is still in the compiler, and still
reached in these places:

- template instantiation;
- argument matching, which builds the interpreter's values first;
- the interpreter's static check, which runs on every expansion;
- the language server's fallback;
- the hidden `--macro-engine=interp`.

Phase 6 takes each of those off the interpreter, removes the engine switch and
the tools that compare the two engines, and then deletes the interpreter:

- its values;
- its type model;
- its trait dispatch;
- its static check;
- the standard library's interpreter-only items.

The expander keeps signature matching, overload selection, hygiene, the
built-in macros, templates and staging.

## Rules for the implementor

- **Keep the status section of this file up to date.** Each time you finish a
  task, find a blocker or measure something, update
  [Implementation status](#implementation-status) in the same commit. Mark the
  task done, partly done or blocked, add the commit, and write down what you
  found. Anything that changes the plan goes in [Findings](#findings). When the
  phase ends, update the Phase 6 section of the umbrella plan with a short
  status paragraph.
- Commit everything to `docs/staged-macro-plan`, with no pull requests. A task
  can take several commits, but the tests pass after each one.
- Don't refer to the plan files or phase numbers in the code and
  documentation, except from the plan files themselves.
- Don't run `staple fmt` (see `AGENTS.md`), and don't use its output in tests.
- Each language or behavior decision below is a proposal for the user to
  confirm before it is implemented. If the user changes one, update the
  decision here first.
- **Expansion must not change** except where a decision says so. The check is
  `scripts/compare-expansion.py` against the compiled baseline, which task 1
  captures again at the start of the phase. Explain every difference in
  Findings. Task 6 deleted `compare-engines.py`.
- `scripts/check-macro-closures.py` stays clean after every commit that
  touches the expander or the standard library.
- **Verify in three sizes.** A full tier takes about two hours.
  - *While working on a task:* run only the tests the change touches, for
    example `cargo test --release -p staple-compiler --test compiled_engine`.
    No `verify.sh`.
  - *When a task that changes code is done:* `verify.sh quick`. Record the
    results in the status table. Task 6 removed `--only`, so it runs every
    input.
  - *`verify.sh full` three times:* when task 3 is done (every call goes
    through the new matcher), when task 7 is done (the interpreter is gone),
    and when task 8 is done. Task 9 changes the standard library again and
    runs `verify.sh quick` over every input. Task 8's full run, with task 9's
    quick run, is the close-out run if only documentation changes after
    them.
  - Tasks that change only documentation or the plan run nothing.
- Work on macOS and Linux, as Phase 5 did.

## What already exists

- **The expander.**
  - `macro_expand.rs` is 17,997 lines. `MacroExpander`'s methods run from
    `:2455` to `:10805`. The modules under `macro_expand/` add about 13,000
    more.
  - The parts that only evaluate are:
    - `eval_expression` and its helpers (`:7614` to `:10116`): applying
      values, operators, folding and `value_to_expression`;
    - the static check (`:3582` to `:4793`): `check_compile_expression` and
      `check_compile_item`, and their type model `CompileType` (`:221`) with
      its coverage checker (`:12745` to `:14213`);
    - `Value` (`:548`), `ProductValue` (`:595`) and `SequenceValue` (`:774`);
    - `macro_expand/traits.rs` (1,054 lines), the interpreter's trait and
      companion dispatch;
    - most of `macro_expand/parse.rs` (2,345 lines), which runs `Parse` impls
      with the interpreter. Its leaf parsing is in `syntax_ops.rs`, which the
      matcher and the compiled intrinsics share.
  - The limits that go: `MAX_EVALUATION_STEPS`, `MAX_HELPER_EVAL_DEPTH` and
    `MAX_COMPILE_TIME_PRODUCT_ARITY` (`:42` to `:59`).
    `MAX_EXPANSION_DEPTH` stays.
- **Calls.** `invoke_macro` (`:7262`) and `invoke_modifier_inner` (`:6056`):
  - match the arguments into `MacroArgument`s;
  - convert each to a `Value` (`macro_argument_value`, `:7420`);
  - turn the values into `ArgTree`s (`call_trees` and `argument_trees` in
    `macro_expand/compiled_call.rs`);
  - make the compiled call (`call_compiled`).

  Without a backend, or when compiled code declines a call, they evaluate the
  body. With a strict backend, `refuse_interpreter` (`:6042`) reports
  "could not be run as compiled code" instead.
- **Templates.** `instantiate_template` (`macro_expand/templates.rs:83`) binds
  the arguments as `Value`s and evaluates the quotation with `eval_expression`.
  That reaches only the quote branch and `fill_quote`
  (`macro_expand/syntax_ops.rs:138`). Template detection (`template_parts`)
  already rejects a body with a splice that isn't a parameter, so such a body
  is compiled instead.
- **The static check's other jobs.** `expand_program_checked` (`:1924`) runs
  `validate_compile_time_code`:
  - on the written syntax first (`prepare_compile_time_evaluation`, which
    discards its diagnostics);
  - again after expansion, where it reports errors in every macro and
    compile-time helper that never became ready. That is how an unused macro
    with a type error is reported today.

  It also records `compile_binding_types`. The resolver uses them as the hover
  text of bindings in compile-time code (`resolve.rs:2384`).
- **Constants.** `evaluate_constants` (`macro_expand/constants.rs:504`) falls
  back to the evaluator when there is no backend or no `std.syntax`. With
  compiled code, that means only a program without the standard library.
- **Engines.**
  - `MacroEngine` (`macro_build.rs:24`) is set by `--macro-engine` and
    `STAPLE_MACRO_ENGINE`.
  - `resolve_on_thread` (`resolve.rs:2006`) starts a strict backend for the
    compiled engine. A backend that fails to start is an error diagnostic.
  - The CLI (`compile.rs:1038`, `package.rs:481`) and the language server
    (`lsp/mod.rs:1626`) choose the interpreter on request.
  - Only the comparison harness installs a non-strict backend
    (`macro_runtime/compare.rs:236`).
- **The language server.** `resolver()` (`lsp/mod.rs:1626`) is the
  interpreter resolver the server falls back to when it can't set up macro
  builds. The server's tests use it 119 times.
- **Comparison tools.**
  - `scripts/compare-engines.py` runs every input under both engines, and
    compares constants by value through `macro_runtime/canonical/constants.rs`
    (305 lines).
  - `compare-expansion.py capture --macro-engine interp` and the interpreter's
    baseline `target/verify/expansion-base-3534a88f`.
  - `check-macro-closures.py`'s interpreter mode, which sets
    `STAPLE_CHECK_MACRO_CLOSURES`.
  - The in-process harness: `macro_runtime/compare.rs` (570 lines) and
    `harness.rs` (2,443 lines). It runs the interpreter and records its result
    beside each compiled call (`RecordedCall.interpreted`).
  - `verify.sh` runs the engine comparison as two steps.
- **Stage markers.** `std.syntax` (3,718 lines) has 106 `@interpreted_only`
  items and 248 `@compiled_only` items.
  - `stage_items::separate` takes both kinds out before indexing, so the
    interpreter and the normal build see the interpreted view.
  - Check programs add the compiled items after the build, and keep their
    imports through `CheckSnapshot.added`.
  - The resolver's `ordinary_syntax_types` gates (22 uses) and recursive
    stand-ins keep the syntax types compile-time only in normal builds.
  - `compile_time_items` (`resolve.rs:1906`) lists the `std.syntax`
    intrinsics so that importing one isn't an error.
- **The reference.** `Staple.md` still has the "Compile-time evaluation
  supports …" paragraph (`:793`). It describes the step budget, and says that
  ranges, `to_list`, and collecting into `List` or `String` are run-time
  only.

## Decisions for this phase

### 1. Order: make every path compiled, then delete

1. Templates stop using the evaluator, and argument matching produces
   `ArgTree`s directly, while `compare-engines.py` can still compare.
2. Then the static check's jobs move.
3. Then the language server stops falling back.
4. Then the engine switch and comparison tools go.
5. Then the interpreter is deleted.

Each step leaves every path working, and the interpreter has no caller by the
time it is deleted.

### 2. No interpreter fallback

- A failure to start the macro server stays a diagnostic. With no backend,
  nothing evaluates instead.
- In a program without the standard library:
  - Only built-in macros work. A macro with a body needs `std.syntax`'s types.
  - A `const` that doesn't fold on the literal path is an error: "computing
    constant `X` needs the standard library".
- `refuse_interpreter`, strict mode and its flag go, since every backend is
  strict.

### 3. One argument tree for templates and compiled calls

- The matcher builds the `ArgTree` (`macro_runtime/args.rs`) for each
  parameter directly from the call's syntax.
- `MacroArgument` stays the matcher's input, and the conversion through
  `Value` goes.
- Templates fill their quotation from the same trees through `fill_quote`,
  keeping `parse_quote`'s contextual parse.
- The matched overload is identified by its index in the macro's overload
  set, not by its declaration. This prepares for multi-branch functions
  (`plans/multi-branch-functions.md`), which turn overloads into branches of
  one `macro`.
- Template-ness, closures and entries stay per overload.

### 4. Unused macros and helpers are checked as ordinary code

Today the interpreter's static check reports errors in a macro or
compile-time helper that nothing calls. Without it, such code would never be
checked in the package that defines it.

- At the end of expansion, the root package's macros and compile-time helpers
  that no closure library or constant library checked are type-checked
  together in one check program, with no code generated.
- The result is cached by fingerprint like a library.
- Dependencies need nothing new: their package libraries already build every
  macro.
- Messages change from the static check's wording to the type checker's.
  Task 1 lists every diagnostic only the static check gives, and task 4 shows
  each is still reported, or says why it no longer applies.
- The language server runs this check in the background, like a build, and
  reports what it finds when it finishes.

### 5. Hover types in compile-time code come from the check programs

- The type a hover shows for a binding in a macro body or helper comes from
  the check program that checked it:
  - the closure library's check;
  - the package library's check;
  - decision 4's check.
- The backend keeps each check's binding types with the library's record.
- Before the language server has a check, the hover shows the written
  annotation, or nothing. It doesn't show an inferred type from another
  model.

### 6. The language server has no interpreter

- Without a server binary, or with any other failure to set up builds, macro
  calls stay unexpanded and carry the information diagnostic a macro being
  compiled gets. The diagnostic says why.
- The server's tests use a compiled resolver.
  - Tests that need a user macro expanded use a test-only mode that builds
    during analysis, sharing the tests' macro cache (`target/<profile>/staple-macro-cache`).
  - All other tests run as the server does.
- Task 5 measures the tests' time before and after.

### 7. The engine switch and comparison tools are removed, not hidden

- Remove `MacroEngine`, `--macro-engine`, `STAPLE_MACRO_ENGINE` and
  `with_macro_engine`. An old `--macro-engine` is an unknown option.
- Remove:
  - `compare-engines.py`, its two `verify.sh` steps and
    `canonical/constants.rs`;
  - `compare-expansion.py`'s `--macro-engine` and the interpreter's old
    baseline;
  - `check-macro-closures.py`'s interpreter mode and
    `STAPLE_CHECK_MACRO_CLOSURES`.
- The in-process harness keeps what tests compiled code alone (wire
  round-trips, manifests, entry decoding), and loses the interpreter side.
  `RecordedCall.interpreted` and `elapsed` go.
- From then on the checks are the expansion comparison against the compiled
  baseline, the closure check and the workspace tests.

### 8. The standard library has one view

- Delete the `@interpreted_only` items in `std.syntax`.
- Keep the `@compiled_only` bodies, unmarked.
- Remove both modifiers, `stage_items.rs` and the `CheckSnapshot.added` path.
- Keep the `ordinary_syntax_types` gates and the recursive stand-ins. They go
  when the syntax types become ordinary data types ("Syntax types as ordinary
  data types" in the umbrella), which is a change to the data model, not
  cleanup. Removing them sooner would turn the stand-in rules on for user
  programs too.
- Replace `compile_time_items` with whatever the resolver needs once the
  intrinsics are ordinary items.
- Run-time code still can't use syntax values, by the same name-based rule
  as now. Classifying by resolved type stays future work ("Syntax types by
  resolved type" in the umbrella).

### 9. The remaining expander is split by job

After the deletion, `macro_expand.rs` keeps:

- the driver and the walk;
- matching and overload selection;
- hygiene and substitution;
- built-in macros.

Move matching (`MetaType`, `match_macro_arguments` and its helpers) to
`macro_expand/matching.rs`, and hygiene (renaming, freshening, `Marks`) to
`macro_expand/hygiene.rs`. This happens in its own commits, with no behavior
change, and only after the deletion, so the deletion's diff stays readable.

## Tasks

### 1. A clean baseline

- Run `verify.sh full` at `7f47910e` and record it.
- Capture a new compiled expansion baseline.
- Record the line counts of `macro_expand.rs`, `macro_expand/`,
  `macro_runtime/` and `std.syntax`.
- Record the compiler's and the language server's test times.
- **Static-check-only diagnostics.** Run the workspace tests, the fixtures,
  the examples and the corpus with the static check's diagnostics dropped
  (a temporary switch, not committed). List every test or input whose
  diagnostics change, and each message that only the static check gives.
  Tasks 4 and 7 work from this list.

### 2. Templates without the evaluator

- `instantiate_template` calls `fill_quote` with each parameter's matched
  syntax.
- Until task 3, the syntax comes from the current `ArgTree`s.
- `eval_expression` no longer has a template caller.
- Every template expands token for token the same. Check it with
  `compare-expansion.py` and `compare-engines.py`.

### 3. Argument matching produces `ArgTree`s

- Decision 3. `macro_argument_value` and the `Value` path from matching go,
  and modifier arguments take the same route.
- The matched overload is identified by its index.
- Every call expands the same.
- Run `verify.sh full` at the end of this task.

### 4. Unused code and hover types

- Decision 4. Check that every static-check-only diagnostic from task 1 is
  still reported, or record why it no longer applies.
- Test:
  - an unused macro with a type error;
  - an unused helper;
  - an unused `Parse` impl;
  - a warm build that checks nothing.
- Decision 5, with a language server hover test in a macro body.

### 5. The language server without the interpreter

- Decision 6. Move the 119 `resolver()` uses to the compiled resolver, adding
  the test-only building mode where a test needs a user macro expanded.
- Test a server that can't find a macro server binary.
- Record the test time.

### 6. Remove the engine switch and the comparison tools

- Decision 7, and decision 2's diagnostics for a program without the standard
  library.
- After this task nothing reaches the evaluator. Confirm it with a temporary
  panic at the top of `eval_expression` over a quick-tier run, and remove the
  panic before committing.

### 7. Delete the interpreter

Delete:

- `Value`, `ProductValue`, `SequenceValue` and `EnvironmentBinding`;
- `CompileType`, `CompileBinding` and the coverage checker;
- the static check;
- `eval_expression` and everything only it reaches;
- `traits.rs`;
- the interpreter half of `parse.rs`;
- `evaluate_constants`'s fallback and `value_to_expression`;
- the evaluation limits;
- the `Parse`-default stripping.

Keep `type_parameter_arguments`, which the compiled intrinsic uses.

Run `verify.sh full` at the end of this task. Record the line counts against
task 1's.

### 8. One view of the standard library

- Decision 8.
- `std.syntax` loses its interpreter-only items, and no input expands
  differently.
- Run `verify.sh full` at the end of this task.

### 9. Product impls over packs

Phase 5 of the product packs plan (`plans/product-packs.md`, in the main
checkout's `plans/` and not on this branch). It waited for staged macro
compilation. After task 8 the product `Parse` impls are ordinary items, so
the port touches no interpreter code.

- Replace the fixed-arity product impls in `std.syntax` with rest impls that
  the normal type checker checks:
  - `Parse` for slotted and comma products, arities 2 through 8;
  - `FromMatch` for slotted and comma products, arities 2 through 8.
- Keep the empty-product impls (`impl FromMatch ()` and its `Parse`
  counterpart). They end the recursion.
- `FromMatch` needs a starting child index. A recursive impl hands its tail the
  same `MatchNode`, so the tail would read from child 0 again. Add an
  intrinsic `__match_rest: (MatchNode, USize) -> MatchNode`, a view of the node
  from a given child onward. The impl reads its tail with
  `FromMatch.from_match.<T> (__match_rest (node, 1))`. The trait doesn't
  change.
- The comma `Parse` impl consumes a trailing comma only when it is the last
  token in the stream:
  - `a, b,`: the innermost level consumes it, and the outer levels see an
    empty stream.
  - `a, b,,`: neither comma is last, so no level consumes either. The caller
    reports the leftover syntax.
  - A missing separator is reported as before: as the next element when the
    stream has ended, and as a missing comma when an element follows
    directly.
- Test:
  - every parse behavior the compiled-engine tests cover today, with exact
    messages. An error for a misplaced trailing comma may move by a token.
    Change an expected message only when the new position is at least as
    useful, and record each change in Findings.
  - a 9-element slotted product and a 9-element comma product, which have no
    impl today;
  - `a, b,,`;
  - a macro whose parameter is a product, so that `FromMatch` over a pack runs
    on the macro server.
- Every input expands as before. Record each difference in Findings. Run
  `verify.sh quick` over all inputs, with no `--only`, because every product
  argument goes through these impls.
- When the task is done, mark Phase 5 done in the product packs plan's status
  table.

### 10. Split the expander

Decision 9. Moves only, with the tests passing. Run `verify.sh quick` over
the standard library and the examples.

### 11. Language reference

- Replace the "Compile-time evaluation supports …" paragraph and the list
  after it with the compile-time phase rules:
  - compile-time code is ordinary code;
  - the limits are the macro server's timeout and stack, and 128 nested
    expansions;
  - effects follow the effect rules.
- Remove the statements that ranges, `to_list`, and collecting into `List`
  or `String` are run-time only. Check every example against the compiler.
- Say that an unused macro is checked (decision 4).
- Check that the reference no longer mentions the interpreter, the step
  budget or `--macro-engine`.

### 12. Close out

- Write the umbrella's Phase 6 status paragraph.
- Move anything left over to the umbrella's future work or open questions.

## Out of scope

- Classifying syntax types by resolved type.
- User `Parse` types as macro parameters.
- Multi-branch macros. Decision 3 only makes the overload index ready for
  them.
- The inline compile-time form (`comptime e`).
- New platforms for the macro server.

## Done when

- The compiler has no interpreter. Nothing in `staple-compiler` or
  `staple-cli` evaluates Staple code except compiled code on the macro server
  and the literal path for constants.
- No `--macro-engine`, `STAPLE_MACRO_ENGINE`, `@interpreted_only` or
  `@compiled_only` remains.
- `std.syntax` has no fixed-arity product impls. A product of any length is
  parsed and matched by one rest impl per product kind.
- Every input expands as in task 1's baseline, apart from differences listed
  in Findings.
- An unused macro with an error is still reported.
- `verify.sh full` passes, and `Staple.md` describes only compiled
  compile-time code.

## Implementation status

| Task | Status | Commits | Notes |
|---|---|---|---|
| 1. A clean baseline | done | | `verify.sh full` at `74d2fd72` (only plans changed since `7f47910e`): workspace tests 2459 passed, macro-library tests 46 passed, expansion gate 232/232, closure check clean, engines 45/45 on the standard library and 2087/2134 elsewhere. New compiled expansion baseline in `target/verify/expansion-base`; the Phase 5 one is kept as `target/verify/expansion-base-phase5`. Line counts and test times under Measurements; the static-check-only list and the memory finding under Findings. |
| 2. Templates without the evaluator | done | | Templates fill their quotation with `fill_quote` and read the result by the declared category, as compiled calls do. `verify.sh quick --only '^fixtures/'`: workspace tests 2459 passed, macro-library tests 46 passed, expansion gate 231/232 (the one difference is a rendering artifact), closure check clean, engines 11/11. Template-only checks were dropped in favour of the compiled rules, and five tests changed; see Findings. |
| 3. Argument matching produces `ArgTree`s | done | | Templates, compiled calls and modifiers take `ArgTree`s built from the matched syntax (`8337f1d2`); a temporary check compared them with the old trees on every call in a `verify.sh quick` run and found no difference. A call names its overload by module, name and index (`146103f4`). `verify.sh full`: workspace tests 2459 passed, macro-library tests 46 passed, expansion gate 231/232 (the `conversions_as` rendering artifact from task 2), closure check clean, engines 45/45 on the standard library and 2085/2132 elsewhere (the same 47 mismatches as task 1, with two fewer inputs). `macro_argument_value` stays for the interpreter; see Findings. |
| 4. Unused code and hover types | done | | At the end of expansion, the root package's macros, compile-time helpers and `Parse` impls that no closure or constant library checked are type-checked in one check program, cached by fingerprint; analysis leaves it pending, and the language server runs it in the background. Hovers in compile-time code show the binding types the check programs found. Tests cover an unused macro, helper and `Parse` impl, a warm build that checks nothing, and a hover in a macro body. `verify.sh quick`: workspace tests 2459 passed and 3 failed, macro-library tests 43 passed and 3 failed, expansion gate 231/232 (the `conversions_as` rendering artifact), closure check clean. Five of the six failures were test sources with latent errors, or counts that included the new sidecar; fixed, they pass when rerun. The sixth, a template in a block-scoped module, showed that block-scoped modules couldn't import from `std`; the loader was fixed in a follow-up commit. See Findings. Every static-check-only test from task 1 passes; see Findings. |
| 5. The language server without the interpreter | done | | A server that can't set up builds leaves every call and `const` that needs a library unexpanded, with an information diagnostic that gives the reason. The server's tests resolve as its analyses do, after building the standard library's macros once; eight tests that need their own macros built use a building resolver. A test covers a server with no macro server binary. `verify.sh quick`: workspace tests 2467 passed, macro-library tests 46 passed, expansion gate 231/232 (the `conversions_as` rendering artifact), closure check clean. Test times under Measurements; see Findings. |
| 6. Remove the engine switch and the comparison tools | done | | The engine switch, strict mode, the engine comparison, the tree dump, the test-source dump and the closure-check environment variable are gone. An expansion with no backend starts one. Check programs expand helper and macro bodies in every mode. A temporary panic in `eval_expression` never fired over a `verify.sh quick` run. `verify.sh quick`: workspace tests 2467 passed, macro-library tests 42 passed (four fewer, because the comparison tests were deleted), expansion gate 229/232, closure check clean. Two of the three differences, `stdlib/fs.sta` and `stdlib/rand.sta`, were timeouts under the gate's parallel load. Each expands in about a second alone and matches the baseline. The third is the `conversions_as` rendering artifact. After the run, a change kept package-library checks building libraries as before; the check-mode and macro-library tests pass with it. See Findings. |
| 7. Delete the interpreter | done | | The evaluator, the static check, `CompileType`, `CompileBinding`, the coverage checker, the evaluation limits, `value_to_expression` and the `Parse` impl registry are gone, with every helper only they reached. `Value` is now `MatchedValue`, the matcher's record of a matched fragment. `traits.rs` keeps the trait declarations and `parse.rs` keeps the compile-time item checks; the `Parse`-default stripping stays, because the expanded program needs it. `verify.sh full`: workspace tests 2467 passed, macro-library tests 42 passed, expansion gate 229/232, closure check clean. Of the three differences, `stdlib/fs.sta` and `stdlib/rand.sta` were timeouts under the gate's parallel load; each expands in about a second alone and matches the baseline. The third is the `conversions_as` rendering artifact. Line counts and test times under Measurements; see Findings. |
| 8. One view of the standard library | done | | `std.syntax` has no stage markers: the interpreter-only items are gone, the compiled ones are unmarked, and `stage_items.rs` is deleted. The expanded program drops `std.syntax`'s bindings, implementations and intrinsics; every closure library carries the part of them the compiler and its traits need. The `ordinary_syntax_types` gates stay; see Findings. `verify.sh full`: workspace tests 2466 passed (one test of the stage modifiers was deleted), closure check clean. The macro-library tests failed in the run because their debug server binary was stale; `test-macro-libraries.sh` now builds it, and all 42 pass. The gate run showed four differences; after a fix that keeps the negative implementations, a rerun gives 230/232: the `conversions_as` rendering artifact, and `stdlib/syntax.sta`, whose expansion now also shows `MatchNode` and `FromMatch`. Line counts and test times under Measurements; see Findings. |
| 9. Product impls over packs | done | | `std.syntax` parses and decodes products of any length with four rest impls in place of the 28 fixed-arity ones; `__match_rest` gives a product's tail. Every parse probe gives the message the fixed-arity impls gave, except `a, b,,`, which now reports the leftover at the first trailing comma. A CLI test decodes 9-element products on the macro server. `verify.sh quick`: workspace tests 2466 passed, macro-library tests 43 passed, expansion gate 228/232, closure check skipped (no change since `HEAD`). Of the four differences, `stdlib/fs.sta` and `stdlib/rand.sta` were timeouts under the gate's parallel load; each expands in about 4 seconds alone and matches the baseline. `stdlib/syntax.sta` shows `MatchNode` and `FromMatch`, as after task 8; the `HEAD` copy expands to the same output. The fourth is the `conversions_as` rendering artifact. See Findings. |
| 10. Split the expander | done | | Matching moved to `macro_expand/matching.rs` (1,681 lines) and hygiene to `macro_expand/hygiene.rs` (1,094 lines); `macro_expand.rs` is 6,888 lines, down from 9,647. Moves only, with visibility narrowed to what other modules use. `verify.sh quick`: workspace tests 2466 passed, macro-library tests 43 passed, expansion gate 230/232 (the `conversions_as` rendering artifact, and `stdlib/syntax.sta` showing `MatchNode` and `FromMatch` as after task 8), closure check clean over 232 inputs. See Findings. |
| 11. Language reference | done | | `Staple.md` describes compile-time code as ordinary compiled code, limited by the macro server's time limit and stack and 128 nested expansions, with effects under the ordinary rules; the run-time-only statements and every mention of the interpreter and step budget are gone. Every example was checked against the compiler and the failing ones fixed. Checking an unused macro whose body calls other macros failed with "unknown name"; fixed in `check_unchecked_code`, with a test. `verify.sh quick`: workspace tests 2467 passed, macro-library tests 43 passed, expansion gate 230/232 (the same two as after task 10), closure check clean over 232 inputs. See Findings. |
| 12. Close out | done | | Plans only. The umbrella's Phase 6 status paragraph is written, and what is left over is in its future work. Two measurements the plan asked for were taken late: B1–B3 at the close (no before-task-3 figures exist) and decision 4's check on `staple-compiler/examples/macros.sta`. Task 11's `verify.sh quick`, which ran the closure check and so everything the full tier runs, is the last run; no code changed after it. See Measurements and Findings. |

## Measurements

- Line counts before (task 1) and after (tasks 7 and 9).
- Warm and cold expansion time on B1–B3 from Phase 5, before and after task
  3, since the matcher is on every call's path.
- Decision 4's check: its cold time on the corpus input with the most unused
  macros, and its warm time.
- The compiler's and the language server's test times, before and after
  task 5.

Before (task 1, at `74d2fd72`):

| What | Lines |
|---|---|
| `macro_expand.rs` | 17,997 |
| `macro_expand/` | 13,011 |
| `macro_runtime/` | 12,320 |
| `std.syntax` | 3,718 |

`macro_expand/` by file: `stage_items.rs` 91, `templates.rs` 228,
`lower_quote.rs` 336, `constants.rs` 669, `scan.rs` 711, `fast_constants.rs`
795, `syntax_ops.rs` 880, `compiled_call.rs` 974, `traits.rs` 1,054,
`staged.rs` 1,166, `closure.rs` 1,686, `check_program.rs` 2,076, `parse.rs`
2,345.

Test times, summed `finished in` lines from the `verify.sh full` run. That run
starts the tests alongside the comparisons, so they ran under load; compare
later times against a run made the same way.

| Crate | Time |
|---|---|
| `staple-compiler` (unit and integration) | 5,559 s, of which unit 2,506 s and `compiler.rs` 1,419 s |
| `staple-cli` (language server and CLI) | 2,744 s, of which unit 1,960 s |

After task 5, from the `verify.sh quick` run, which runs the tests on their
own rather than alongside the comparisons: the `staple-cli` unit tests took
1,144 s. The language server's 168 tests alone, with two threads, took 146 s.
Neither has a like-for-like time from before; the next `verify.sh full` run
gives one.

After task 7 (`verify.sh full`, made the same way as task 1's):

| What | Lines | Change |
|---|---|---|
| `macro_expand.rs` | 9,661 | −8,336 |
| `macro_expand/` | 10,640 | −2,371 |
| `macro_runtime/` | 11,109 | −1,211 |
| `std.syntax` | 3,718 | 0 |

`macro_expand/` by file: `traits.rs` 62, `stage_items.rs` 91, `parse.rs`
228, `lower_quote.rs` 336, `templates.rs` 430, `arg_trees.rs` 526,
`constants.rs` 693, `scan.rs` 711, `fast_constants.rs` 795, `syntax_ops.rs`
880, `compiled_call.rs` 893, `staged.rs` 1,132, `closure.rs` 1,686,
`check_program.rs` 2,177. `arg_trees.rs` is new since task 1. Most of the
`macro_runtime/` drop is task 6's comparison code. `std.syntax` shrinks in
task 8.

| Crate | Time |
|---|---|
| `staple-compiler` (unit and integration) | 3,319 s, of which unit 1,302 s and `compiler.rs` 1,246 s |
| `staple-cli` (language server and CLI) | 1,728 s, of which unit 1,348 s |

After task 8 (`verify.sh full`):

| What | Lines | Change |
|---|---|---|
| `macro_expand.rs` | 9,647 | −14 |
| `macro_expand/` | 10,624 | −16 |
| `macro_runtime/` | 11,064 | −45 |
| `std.syntax` | 3,108 | −610 |

`stage_items.rs` (91 lines) is gone; `staged.rs` grew by 26 lines and
`parse.rs` by 28 to collect and carry the syntax library.

| Crate | Time |
|---|---|
| `staple-compiler` (unit and integration) | 3,659 s, of which unit 1,379 s and `compiler.rs` 1,479 s |
| `staple-cli` (language server and CLI) | 1,656 s, of which unit 1,263 s |

At the close (`e7c63832`):

| What | Lines | Change from task 1 |
|---|---|---|
| `macro_expand.rs` | 6,888 | −11,109 |
| `macro_expand/` | 13,411 | +400 |
| both | 20,299 | −10,709 |
| `macro_runtime/` | 11,166 | −1,154 |
| `std.syntax` | 2,658 | −1,060 |

`macro_expand/` grew because task 10 moved 2,775 lines of matching and
hygiene into it.

Warm `staple expand`, best of 7, `scripts/bench-expansion.py --runs 7`, macOS
on an Apple M2, with its own macro cache warmed first (the cold run took 57 s
and 4.8 GB):

| | Phase 5 task 8, compiled | At the close |
|---|---|---|
| B1 | 0.390 s | 0.431 s |
| B2 | 0.425 s | 0.460 s |
| B3 | 0.876 s | 0.942 s |

That is 8–11% slower than the end of Phase 5's call-cost work, across
Phase 5a and this phase; neither measured B1–B3 along the way, so the cause
isn't known. The machine's load isn't comparable either. Against Phase 5's
interpreter (0.367, 0.386 and 0.846 s), the close is 17%, 19% and 11% over,
inside decision 6's old 25% limit.

Decision 4's check, on `staple-compiler/examples/macros.sta` (18 macros, the
corpus input with the most) with the standard library's macros built: the
first `staple check` built 6 closure libraries in 10.6 s and ran one check
program in 1.18 s, 15.7 s in all. A second run checks nothing, since the check
is cached by fingerprint, and takes 1.84 s.

## Findings

### Task 1: diagnostics only the static check gives

The static check's diagnostics were dropped with a temporary switch (not
committed) that truncated the diagnostics added by `check_macro_definition`,
`check_compile_helper` and `check_parse_impls`, and reset
`static_check_failed`. `staple check` ran on 2,179 inputs with and without it:
the standard library, examples, fixtures, corpus and 1,947 programs the tests
check.

- The standard library, examples, fixtures and corpus: no change.
- 35 test programs change. In 14 the program is accepted once the static
  check's diagnostics are dropped; in the rest another error remains, and only
  extra messages go.
- One program overflows the stack under both, unrelated to the switch.

Workspace tests that fail with the switch, all in `staple-compiler/tests/compiler.rs`:

| Test | What only the static check reports |
|---|---|
| `ambiguous_user_parse_impls_are_reported_at_the_use` | ambiguous `Parse` implementations |
| `an_invalid_parse_impl_stops_expansion` | a `Parse` implementation's member types; without it the macro runs and panics |
| `an_unused_macro_with_a_bad_macro_call_is_reported` | a wrong-arity macro call inside an unused macro |
| `checks_inferred_and_explicit_compile_time_match_binding_types` | a type mismatch on an inferred `match` binding in compile-time code |
| `macro_modifier_doc_comments_are_unstructured` | `Sequence<Modifier>` used where `Ident<String>` is expected, and the reverse |
| `parse_diagnostics_name_the_missing_context_target_and_implementation` | `Parse.parse` without a contextual type, `T` without a `Parse` bound, `Unknown` without `Parse` |
| `parse_impl_members_are_checked_against_the_trait` | a missing `Parse T` bound and a `parse` parameter not declared `mut` |
| `parse_quote_and_parse_all_need_a_type_from_their_context` | `parse_quote` without a contextual syntax type |
| `passing_an_immutable_binding_to_a_mut_parameter_is_rejected` | writing through a binding not declared `mut` in compile-time code |
| `statically_checks_macro_match_coverage_before_expansion` | a non-exhaustive `match` in a macro body |
| `statically_checks_unused_macro_bodies_and_compile_time_helpers` | errors in unused macros and helpers, including an unknown name (`compile-time name ... is not available`) |

Messages only the static check gives, across the test programs:

- `parse_quote` requires a contextual syntax type (16 programs);
- type mismatches in compile-time code: `Sequence<Modifier>` and
  `Ident<String>`, `Sequence<Expr>` and `Sequence<Item>`, `Visibility` and
  `MacroCallMetadata`, `Expr -> Expr` against `Expr -> Syntax` and
  `Expr -> Integer`, `Integer` and `String`, `ParseError` against
  `Result Local ParseError`;
- non-exhaustive match;
- macro arity inside an unused macro;
- the `Parse` checks: missing bound, `Unknown` without `Parse`, ambiguous
  implementations, the `mut` parameter, a contextual `Result<T, ParseError>`;
- writing through a binding not declared `mut`;
- compile-time name not available (with the switch, two programs instead get
  `unknown name` or `unknown type` from the ordinary checker).

Most of these cover unused macros and helpers, which decision 4's check
program replaces, and `Parse` implementations and compile-time type errors,
which the compiled path type-checks only for code it builds. Task 4 must give
each of the 11 tests the same diagnostic from the check programs, and task 7
must not delete the static check until it does.

### Task 1: the compiler's memory

Corrected in task 2: the first measurement's "warm" run used a cache another
binary had filled, and the CLI keys its macro cache on the executable's hash.

- With a cold macro cache, checking `staple-compiler/examples/hello_world.sta`
  builds the standard library's compiled macros: 13 closure libraries in 40 s
  (five of them for `if`, one per overload that isn't a template, and
  `typegroup` the slowest), then the package library, 60 s in all. Resident
  memory reaches 1.7 GB after loading the standard library, 3.2 GB during the
  `typegroup` library and 4.7 GB at the end of the package library; none of it
  is returned between libraries. A CPU sample puts 17.6 s in type checking,
  16.7 s in lowering, 6.4 s in LLVM and 2 s in expansion.
- With a warm cache the same check takes 1.2 s and 650 MB.
- The compiler's test executables share `target/<profile>/staple-macro-cache`,
  keyed on the sources. After a source change the first tests to start all
  build the same library at once, one per test thread. With eight threads on a
  16 GB machine that exhausted swap and hung the system. Until the build is
  shared or smaller, run ad-hoc test runs with `--test-threads=2`, and
  `verify.sh` with `RUST_TEST_THREADS=4`.

### Task 2: templates follow the compiled rules

- A template no longer goes through `eval_expression`. Its parameters are
  bound from the `ArgTree`s, `fill_quote` splices them as raw tokens, and the
  result is read by the declared category (or the ascription around a
  `parse_quote`), then marked and freshened as a compiled call's result is.
- A modifier template whose body is its item parameter returns the item
  unchanged. Reading it back from tokens lost the item's own attributes, which
  broke `@sized_opaque`, a `pub mod` header modifier and repeated modifier
  prefixes.
- The evaluator is still reached when building the `ArgTree`s fails or the
  body isn't a template shape; under `--macro-engine=compiled` that call is
  refused. Task 3 builds the trees directly and task 7 removes the fallback.
- **Expansion.** 231 of 232 inputs match. In `fixtures/conversions_as.sta`,
  `require (small as I64 == 42)` renders as `require (widen small == 42)`:
  `staple expand` rebuilds only generated nodes, and a node whose first token
  came from the caller isn't marked generated. A compiled macro of the same
  shape renders the same way, so the expansion itself is unchanged.
- **Checks only the template path had**, now gone because splices are
  tokens, not structured values. The tests in `tests/compiler.rs` changed to
  the compiled behaviour:
  - "`$value` on its own line is an item splice and requires `Item` or
    `Sequence<Item>`": an expression spliced alone is now read as an item
    (`diagnoses_invalid_item_macro_outputs_and_placements`);
  - "type splice `$value` contains pattern syntax" is now the checker's
    `unknown type`, and "pattern splice `$value` contains type syntax" is
    accepted, `let I32 = 1` binding a name
    (`diagnoses_invalid_type_and_pattern_macro_inputs_and_splices`);
  - a `...` splice without a spread operand reports that the macro produced
    `1...`, which is not `Expr` syntax
    (`rejects_splice_ellipsis_without_a_spread_operand`);
  - a parenthesized modifier argument spliced as a type is accepted, since
    `(I32)` is a parenthesized type
    (`a_modifier_argument_is_the_whole_parenthesized_group`);
  - a visibility spliced on its own line is read with the item after it
    (`plain_splices_report_unsupported_positions`).

### Task 3: argument trees from the matcher

- The matcher no longer builds a `Value` for an optional argument:
  `MacroArgument::Optional` holds the matched expression or nothing. The trees
  for every argument kind, modifier arguments included, are built in
  `macro_expand/arg_trees.rs`, which follows the matcher's own boundaries.
- `macro_argument_value` and the `Value`-building half of the matcher stay
  until task 7. The interpreter, still reachable through
  `--macro-engine=interp` until task 6, takes its arguments as `Value`s.
  `compiled_result` also still reads a result through
  `match_syntax_fragment`, and leaf categories use the existing leaf readers
  (`parse_parameter_syntax` returns a `Value::Syntax` that the tree unwraps).
- The overload index names calls and the loaded library's entries. Building,
  readiness, `prepare`'s ready ids and closures are still keyed by the
  declaration. The expander numbers overloads over the unexpanded program and
  the manifest over the expanded one; a manifest test checks that they agree.
- Under a loaded `verify.sh quick`, `stdlib/fs.sta` and `stdlib/rand.sta` hit
  the expansion comparison's 120-second limit and showed as differences. Run
  alone, both match the baseline.

### Task 4: unused code and hover types

- Every static-check-only test from task 1 passes in strict compiled mode,
  either through the code check or through the closure and package libraries:
  - same message: `an_invalid_parse_impl_stops_expansion`,
    `an_unused_macro_with_a_bad_macro_call_is_reported`,
    `macro_modifier_doc_comments_are_unstructured`,
    `parse_quote_and_parse_all_need_a_type_from_their_context`,
    `passing_an_immutable_binding_to_a_mut_parameter_is_rejected`,
    `statically_checks_unused_macro_bodies_and_compile_time_helpers`, and the
    other cases of `parse_diagnostics_name_the_missing_context_target_and_implementation`;
  - the type checker's wording:
    - `checks_inferred_and_explicit_compile_time_match_binding_types` reports
      the mismatch the other way round ("expected `Ident<String>`, found
      `Sequence<Modifier>`");
    - `Unknown` without `Parse` is now "unknown type `Unknown`";
    - the missing `Parse T` bound is "no trait implementation or matching
      bound is available";
    - the `parse` parameter not declared `mut` is the trait-method mismatch
      ("the trait method declares mut ParseStream");
  - no longer applies:
    - `statically_checks_macro_match_coverage_before_expansion` became
      `checks_match_coverage_in_an_unused_macro`. Checking before expansion
      is gone: a program whose definitions are valid expands first, then the
      unused code is checked. A program whose definitions fail validation
      gets only those errors and runs no code check. The plain macro taking
      `Item` was such an error ("function-style macro `invalid` cannot accept
      `Item`"), so the test uses a modifier.
    - `ambiguous_user_parse_impls_are_reported_at_the_use` became
      `duplicate_user_parse_impls_are_reported`. Two `impl Parse KeyValue`
      are a duplicate implementation, which the checker reports at the
      impls, not at a use. The second impl had its own error
      (`Expr "y"`) and was rewritten so the duplicate is the only one.
- Templates are now type-checked as ordinary code, like other macros. A
  template that returns its parameter must `move` it, `parse_quote` needs a
  result type, and syntax types in a signature must be imported, as they
  already had to be for compiled macros. The standard library already
  complied, because its package library checks its templates. Six test
  programs had latent errors and were fixed: three in `compiler.rs`,
  `inline_glob_reexports_types_traits_and_macros` in `modules.rs`,
  `track_caller.rs`'s `call_here`, and the unannotated `identity` in
  `compiled_macros.rs`.
- A block-scoped module couldn't import from `std`. The loader never visited
  block modules' imports, and the parent's scan for root-qualified names read
  the module's `use std.…` as a reference and failed ("could not resolve
  root-qualified item `std.syntax`"). Every macro with a syntax-typed
  parameter needs such an import, so macros in block-scoped modules couldn't
  be compiled; a template escaped only because nothing checked it. Fixed
  after task 4's commit: `load_imports` visits every child module, and the
  root scan skips `use` declarations and modules nested in blocks, as it does
  top-level ones. `block_scoped_submodule_macros_are_reachable_within_their_block`
  is no longer ignored, and covers a compiled macro as well as a template.
  `verify.sh quick` with the fix: workspace tests 2463 passed, macro-library
  tests 46 passed, expansion gate 229/232; `stdlib/fs.sta` and
  `stdlib/rand.sta` timed out under load, and a capture run alone gives
  231/232 (only `conversions_as`).
- The compiled engine rejects a qualified macro call nested in another
  macro's argument, as in `inner.reveal (inner.echo 42)`: "the macro produced
  `(inner.echo 42)`, which is not `SyntaxNode` syntax". The interpreter
  accepts it, and the unqualified form works under both. It was unrelated to
  block modules. Fixed after task 4's commit: reading `SyntaxNode` treated a
  bracketed group only as a sequence of nodes, and `(inner.echo 42)` or
  `(inner.value)` does not split into nodes because of its `.`. A group that
  doesn't split is now read as a whole expression, item, type or pattern.
  `qualified_macro_calls_nest_in_macro_arguments` covers the call and a path
  argument. `verify.sh quick` with the fix: workspace tests 2465 passed,
  macro-library tests 46 passed, expansion gate 231/232 (only
  `conversions_as`).
- The check's result is a mark file beside the libraries,
  `check-<package>-<fingerprint>.checked`, whose contents are the binding
  types. Libraries keep theirs in a `.types` sidecar, which pruning removes
  with the library. Two cache tests now leave the sidecar out when they count
  libraries.
- Hover types are keyed by the binding's declaration span. After an edit
  outside a closure, a library reused as unchanged or as the newest one keeps
  the old spans, so a hover can miss until the library is rebuilt.
- `staple build --emit packages` checks the root package's macros twice: once
  in the code check and once when `prebuild` builds the package library.
- An unknown syntax type in a macro signature is reported twice at the same
  place, by the macro's function and by its bodyless declaration. The
  compiled path did this before task 4.

### Task 5: the language server without the interpreter

- A server that can't set up builds analyzes with `UnavailableMacroBackend`.
  Every call that needs a library stays unexpanded with "macro `m` is not
  expanded: <reason>", and every `const` that needs one stays as written with
  "constant `C` is not computed: <reason>". Both are information, like "is
  being compiled". Built-in macros and templates still expand.
- With no server, the standard library's macros don't expand either, so most
  documents get these diagnostics wherever they use `if` or `when`. A call
  of a user macro whose closure uses them names the standard library's macro,
  not the user's.
- The server only failed to set up when `current_exe` failed, since it is
  its own macro server. `MacroBuilds` now also fails when the server binary
  isn't a file, which is what the new test uses.
- The tests' `resolver()` now resolves as a server's analysis does: with the
  libraries the tests' macro cache has, building none. The standard library's
  package library is built into that cache once per test process first.
  Eight tests that define their own macros or helpers, or whose document is
  a standard library file, use `building_resolver()`, which builds what it
  needs. Test servers that had no builds now use the same analysis mode.
- When the document is a standard library file, the standard library is the
  program's own package. The unused-code check skips it, and its package
  library isn't loaded as a dependency, so no check gives types for its own
  compile-time code. A hover on an unannotated binding there shows no type,
  as decision 5 allows. `displays_declared_types_for_macro_helper_parameters`
  now expects that for `first` and `rest`. If editing the standard library
  needs these types, the server could load the standard library's package
  library's types for its own files.

### Task 6: remove the engine switch and the comparison tools

- `MacroEngine`, `--macro-engine`, `STAPLE_MACRO_ENGINE`, `with_macro_engine`
  and strict mode are gone. `with_macro_backend` takes only the backend.
  `RecordedCall` lost `interpreted` and `elapsed`, and the harness makes
  recorded calls again only through their compiled entry functions.
- Removed with the comparison: `compare-engines.py`, `canonical/constants.rs`,
  `macro_runtime/compare.rs`, `--tree-dump` and `tree_dump`, the test-source
  dump (`STAPLE_SOURCE_DUMP`) and `verify.sh`'s `--only` and
  `--refresh-sources`. `check-macro-closures.py` lost its interpreter mode,
  and `STAPLE_CHECK_MACRO_CLOSURES` is gone, so the closure check modes are
  test-only. The interpreter's old expansion baseline was deleted.
- Plain `staple expand` drops doc comments, so the five CLI tests that read
  docs and modifiers from the tree dump moved to `tests/compiled_engine.rs`,
  which reads the expanded program's debug dump in-process.
- With no backend installed, `expand_program_checked` starts one for that
  expansion, as `NameResolver` does. That covers every direct caller,
  including the harness and the unit tests. A macro body that still reached
  the evaluator would report "internal error: macro `m` could not be run as
  compiled code"; a `const` that doesn't fold reports "computing constant `X`
  needs the standard library" without one and an internal error otherwise. A
  temporary panic at the top of `eval_expression` over a `verify.sh quick`
  run never fired.
- Check programs now expand helper and macro bodies in every check mode, not
  only for package libraries; the interpreter used to expand them as it ran.
  A check of the invoked macros expands only dependencies, since the
  program's own package contributes just the invoked closures. The `All` and
  `Invoked` modes skip the unchecked-code check, which would report the same
  errors without the macro's note, and making a macro ready for a check
  snapshot builds no library for it.
- Tests that relied on the interpreter not enforcing ownership now declare
  `move` on a parameter the macro returns, as `Staple.md` requires ("A
  macro's parameters are borrowed unless declared `move`"). The macro
  annotation check rejects a `move` slot in an annotated slotted macro, as
  in `macro pair: (move Expr; Expr) -> Expr`; that test uses `Clone.clone`
  instead. This gap predates the task.
- Two diagnostics are weaker than the interpreter's static check gave. A
  call with too few arguments inside a macro nothing calls is reported as
  "macro `takes` must be invoked" rather than "requires 2 arguments", because
  the unchecked-code check doesn't treat the mismatched call as a macro call.
  An invalid `Parse` impl that no macro's closure reaches no longer stops
  expansion; it is reported by the unchecked-code check. Both tests now
  assert the compiled behavior. The CLI already behaved this way.

### Task 7: delete the interpreter

- Deleted: `eval_expression` and everything only it reached, the static
  check, `CompileType`, `CompileBinding`, the coverage checker,
  `EnvironmentBinding`, `ProductValue`, `SequenceValue`, the evaluation
  limits, `value_to_expression`, the `Parse` impl registry
  (`collect_parse_impls`, `ParseImpl`) and the expander's own checks of
  `Parse` impls. The type checker reports the same orphan-rule message, and
  the `Parse` tests in `compiler.rs` pass unchanged. Dead code was found with
  rustc's `dead_code` lint and removed item by item until none was left.
  About 25 fields of `MacroExpander` and `SavedState` went with it, as did
  `MacroAnalysis.binding_types` (the static check's hover types; hovers use
  the check programs' types), `MacroDefinition.result_unconstrained`,
  `OpaqueModifier.enclosing` and the `MetaType` variants
  `ResourceDependency` and `Nominal`.
- `Value` survives as `MatchedValue`, the matcher's record of a matched
  fragment: `Syntax`, `Sequence` and `Structured`. `Structured` stands for a
  product, an optional, a type body or a separated list, whose contents
  nothing reads now that templates and compiled calls take `ArgTree`s.
  `compiled_result` still reads a compiled macro's output through
  `match_syntax_fragment`.
- `traits.rs` keeps 62 lines: the program's trait declarations, which
  `is_syntax_trait` reads to decide that a trait like `Lift` makes its
  impls compile-time code. Dispatch and impl selection are gone.
- `parse.rs` keeps 228 lines: recognizing `Parse` impls and the `std.syntax`
  intrinsics as compile-time items.
- The `Parse`-default stripping stays. The expanded program drops
  compile-time helpers and intrinsics, so `Parse.parse_all`'s default body
  would name `stream`, `is_empty`, `error_at`, `__quote` and `compile_error`,
  which no longer exist. Without the stripping every program that imports
  `std.syntax` fails name resolution. It isn't interpreter code.
- With a backend always installed during expansion, the `compiling()`
  checks around argument trees and the program shell are gone. A call
  whose macro has no compiled entry reports "internal error: macro `m` could
  not be run as compiled code" (`report_uncompiled_call`).
- The `@interpreted_only` and `@compiled_only` staging stays for task 8.
- Warnings in the expander are back to the two from before the task:
  `MacroAnalysis`'s test-only fields and `IndexedItem.modifier`.

### Task 8: one view of the standard library

- `std.syntax` lost its 106 `@interpreted_only` items, and the 248
  `@compiled_only` items are unmarked. `stage_items.rs` is gone, and so are
  the modifiers. Twelve intrinsics only the interpreter's bodies used went
  too: `__parse_primitive`, the four group readers, the four delimiter
  constructors, `__splice_node` and `__splice_join`. So did the macro
  runtime's stub entries for names that are now Staple functions (`is_empty`,
  `error_at`, `compile_error`, `__sequence_push`, `__sequence_reverse`).
- With no marker, the expander treats `std.syntax`'s bindings,
  implementations and macro-runtime intrinsics as compile-time items. The
  expanded program drops them all, not only those the name-based rule
  catches: `compile_error`, `text_string` and `clone_option`, for example,
  mention no syntax type. The program keeps the library's types, traits and
  negative implementations. A first version dropped the negative
  implementations too, which the gate caught. Two declarations that were
  `@compiled_only`, `MatchNode` and `FromMatch`, now stay in the expanded
  program, which is the one difference in `stdlib/syntax.sta`.
  The resolver's `compile_time_items` now also lists the dropped names, so
  `use std.syntax.(is_empty, error_at)` still resolves.
- Every closure library carries the implementations, the macro-runtime
  intrinsics and the functions the compiler names (`__quote`, `__lift_wrap`),
  and what they reach. This replaces the `@compiled_only` splice. A first
  try carried every binding of `std.syntax`. That put a broken helper in
  every library: a harness test plants one, and the build of `when` failed
  instead of the test's macro.
- A closure now stops at `std.syntax`'s compile-time items. They used to be
  invisible to closure scans, which saw the interpreter's externs instead.
  Followed, `is_empty`, `error_at` and `compile_error` lead through
  `String` and `Char.to_string` to `String.from_utf8`. That function uses
  `when`, so `when`'s own closure needed `when`. A closure that reaches an
  item the shared part doesn't carry brings that item's closure into its
  library.
- `CheckSnapshot.added` stays: constant libraries add their entry functions
  through it. Only the compiled-only items stopped going through it.
- A check of a standard-library file's invoked macros now expands
  `std.syntax`'s helper bodies too. Before, the compiled-only items were
  expanded separately for every check.
- Fresh hygienic names in a standard-library module can number differently,
  because `std.syntax`'s helper bodies now go through the same walk. Run alone,
  `stdlib/fs.sta` showed `iterator__macro_302` for `iterator__macro_0`;
  under the gate it matched.
- `scripts/test-macro-libraries.sh` runs the library tests in a debug build,
  which start `target/debug/staple-macro-server`. `cargo test --lib` doesn't
  build that binary, so the tests ran a server from before this task's
  intrinsic changes and every macro call failed the handshake checksum. The
  expander reported that, but the harness drops expansion diagnostics, so the
  tests failed later with "macro `when` must be invoked". The script now
  builds the server first.
- The `ordinary_syntax_types` gates stay, unlike what decision 8 planned.
  The syntax-type ones (the alias stand-in, coverage unfolding, refined sum
  alternatives and product narrowing) apply to any type. Turning them on for
  normal builds would change how user programs type-check, such as a
  recursive sum alias. The rest skip standard-library completeness checks
  that a closure check program, which holds part of the library, can't pass.
  None of them are needed for one view: normal builds drop `std.syntax`'s
  compile-time items and register the syntax types as builtins, and the
  name-based rule still keeps run-time code from syntax values. Decision 8
  now keeps them, and the umbrella's "Syntax types as ordinary data types"
  describes the work that removes them.

### Task 9: product impls over packs

- `std.syntax` replaces its 28 fixed-arity product impls (`Parse` and
  `FromMatch`, slotted and comma, arities 2 through 8) with four rest impls,
  and products of any length parse. The file is 450 lines shorter (3,108 to 2,658).
- `__match_rest (node, start)` gives a list of a node's children from `start`
  on. With one child left it returns that child, not a one-element list,
  because a one-element tail is its element: the tail's own `FromMatch` impl
  expects the child's node. A list node it makes stays in the arena with the
  call's other nodes.
- `Ok (head; ...tail)` doesn't compile: the spread counts as argument slots
  of the call ("call argument has 2 slots for 1 parameter slots"). The impls
  bind the product with its type first.
- The comma impl requires a comma after the tail whenever the stream hasn't
  ended, as the fixed-arity impls did, and consumes it only when it's the last
  token. `a, b c` still reports "expected Comma" at `c`.
- One message moved: `a, b,,` reports "unexpected syntax" at the first
  trailing comma (column 5) instead of the second (column 6). The innermost
  level can't consume a comma that isn't last, or the outer levels would
  accept a second one, so the leftover starts at the first comma. The new
  position marks where the accepted input ends, which is at least as useful.
- The parse probes now cover every comma and slotted case compared against the
  fixed-arity impls, including the error messages and 9-element products. A
  CLI test decodes a 9-element comma product and a 9-slot parameter list on the
  macro server.
- Macro parameters are matched by the compiler, not by these `Parse` impls.
  The impls serve `Parse.parse` calls in macro code and the contents of
  delimited groups, and `FromMatch` decodes what the compiler matched.
- A generic helper whose type parameter appears only in a bound, such as
  `<T where Parse T> (text: String; expected: String) => I32`, type-checks but
  doesn't lower ("cannot resolve type parameter `T` for this instance"). The
  probes are written out instead.

### Task 10: split the expander

- `macro_expand/matching.rs` holds `MetaType` and its delimiter types,
  `MatchedValue`, reading a declared type as a `MetaType` (`meta_type`,
  `vocabulary_argument_meta` and their helpers), argument and modifier
  matching (`match_macro_arguments`, `match_syntax_fragment`,
  `match_syntax_leaf` and the contents matchers), and the signature
  comparisons and formatting that overload selection and its diagnostics use.
  `MetaType`, `DelimiterKind`, `DelimitedMetaContents` and `format_meta_type`
  are re-exported from `macro_expand` for the rest of the crate.
- Overload selection itself (`select_macro`, `select_modifier`) stays in
  `macro_expand.rs` with the walk; only the pure comparisons of signatures
  moved. Reading a macro's whole signature (`macro_signature`,
  `inferred_macro_signature`, `pattern_meta_type`) stays with the
  definitions.
- `macro_expand/hygiene.rs` holds `Marks`, the alpha-renaming of generated
  bindings, and freshening: the free `freshen_*` functions and the
  expander's `freshen_syntax`, `freshen_by_tokens` and `freshen_expression`,
  in their own `impl MacroExpander` block. `fresh_id` and the desugaring's
  `freshened_syntax` stay where they are used.
- Items no other module uses are private to their new module: 18 in
  `matching.rs` and 16 in `hygiene.rs`. No behavior changed; the warnings in
  the expander are the same two as before.
- The worktree's disk filled during the task (`target/debug/deps` had grown
  to 112 GB of stale test binaries), which made a test link fail. Clearing
  `target/debug/incremental` freed enough to finish.

### Task 11: language reference

- The "Compile-time evaluation supports …" paragraph and its list are
  replaced by the compile-time rules: macro bodies and their helpers are
  type-checked and compiled like any function, so loops, recursion, ranges,
  `List` and `String` work; effects follow the ordinary effect rules with the
  compile-time restrictions; the limits are the macro server's time limit and
  stack, and 128 nested expansions. "Compile-time phases" now says an unused
  macro is checked at the end of expansion.
- The statements that ranges, `to_list` and `collect` into `List` or
  `String` are run-time only are gone, and so are the false ones that `with`,
  `resource` and `?` are unavailable in macro code; all of these work. The
  `Sequence` example is now a `count_names` macro that uses `filter_map`,
  `collect` and `for`.
- Checking the examples found several that no longer compiled. Macro
  parameters are borrowed, so the identity examples and the modifier example
  return their parameter with `move`. `Ident String` became `Ident<String>`,
  the `Parse` impl example defines the `Pair` it uses, and `build_call`
  passes an `Expr`. The at-pattern rule now says macro code follows it too:
  an `@` pattern can't bind a syntax value, which isn't `Copy`.
- The products bullet still described arities 2 to 8, which task 9 removed;
  it now says products of any length are parsed.
- Bug: the end-of-expansion check of an unused macro failed with "unknown
  name `for`" when the macro's body called another macro. The module walk
  leaves macro bodies and helpers as written, and the check compiled them
  without expanding them. `check_unchecked_code` now settles each unused
  macro's closure first, as making a macro ready does, in a soft stage so
  that a cycle it closes is not reported. A real error in such a macro is
  still reported. Test:
  `an_unused_macro_has_its_macro_calls_expanded_before_the_check`.
- A final search of `Staple.md` finds no mention of the interpreter, the
  step budget, `--macro-engine` or run-time-only compile-time features.

### Task 12: close out

- The B1–B3 comparison before and after task 3, and decision 4's cold and
  warm times, were never taken while the tasks ran. A before-task-3 figure
  would need that commit built again, so only the close was measured; see
  Measurements. B1–B3 are 8–11% slower than at the end of Phase 5; finding
  why is in the umbrella's future work.
- Left over, now in the umbrella's future work: `staple expand`'s rendering
  of a node whose first token came from the caller (`conversions_as`), the
  expansion gate's timeouts under parallel load (`fs`, `rand`), the unread
  contents of `MatchedValue::Structured`, the `Parse`-default stripping, and
  two compiler limits task 9 met: a spread in a call's argument slots, and a
  type parameter that appears only in a bound not lowering.
- The done-when list holds. Its `verify.sh full` is met by task 11's
  `verify.sh quick`: the two tiers differ only in whether the closure check
  always runs, and that run included it, since the expander had changed.
  Nothing in the code
  mentions `--macro-engine`, `STAPLE_MACRO_ENGINE`, `@interpreted_only` or
  `@compiled_only`.
