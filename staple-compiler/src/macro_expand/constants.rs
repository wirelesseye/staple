//! `const` initializers computed by compiled code.
//!
//! Under the compiled engine, a top-level `const` whose initializer is not a
//! literal gets an entry function that lifts its value back to syntax. When
//! expansion reaches a module's first such `const`, it collects every other one
//! of the module, builds their entries into one library, runs them, and writes
//! each value back in place of its initializer. A `const` that reads another
//! one collected with it waits for a later library, built once that one has
//! its value.
use std::collections::{BTreeSet, HashSet};

use super::closure::{ItemId, Lookup, MacroClosure};
use super::*;

/// A `const` collected for its module's library, as expansion left it.
pub(super) struct PendingConstant {
    module: ModuleId,
    binding: Binding,
}

/// A collected `const` with its entry function and the closure of that entry.
struct ReadyConstant {
    pending: PendingConstant,
    entry: Binding,
    closure: MacroClosure,
}

impl MacroExpander {
    /// Whether `binding` gets its value here rather than from the evaluator:
    /// under the compiled engine, a top-level `const`.
    pub(super) fn computes_constant(&self, binding: &Binding) -> bool {
        compiled_call::compiling()
            && binding.kind == BindingKind::Const
            && self.closure.items.contains_key(&binding.syntax.id)
            && binding.value.is_some()
    }

    /// Gives the top-level `const` `binding` its value: folded by the
    /// compiler if it can, and otherwise built. Unless its module is already
    /// collecting, building it builds the library of every computed `const`
    /// of the module that hasn't expanded yet.
    pub(super) fn fold_constant(&mut self, module: ModuleId, binding: &mut Binding) {
        let id = binding.syntax.id;
        if let Some(value) = self.constant_values.get(&id) {
            binding.value = Some(value.clone());
            return;
        }
        if self.constant_failures.contains(&id) {
            return;
        }
        let Some(value) = &binding.value else {
            return;
        };
        let span = value.syntax().span.clone();
        // What the initializer calls has to be expanded first.
        if self.ensure_expression_ready(module, value, &span).is_err() {
            self.constant_failures.insert(id);
            return;
        }
        match self.fold_constant_here(module, binding) {
            fast_constants::FastFold::Folded(value) => {
                self.constant_values.insert(id, value.clone());
                binding.value = Some(value);
                return;
            }
            fast_constants::FastFold::Failed => {
                self.constant_failures.insert(id);
                return;
            }
            // Until cycles are stage errors, the evaluator reports them.
            fast_constants::FastFold::Cycle => return self.evaluate_constant(module, binding),
            fast_constants::FastFold::Declined => {}
        }
        let pending = PendingConstant {
            module,
            binding: binding.clone(),
        };
        if let Some((collecting, batch)) = self.constant_batches.last_mut()
            && *collecting == module
        {
            // Written back when the module's library is built.
            batch.push(pending);
            return;
        }
        self.constant_batches.push((module, vec![pending]));
        for other in self.unexpanded_constants(module, id) {
            let _ = self.ensure_expanded(other, None);
        }
        let (_, batch) = self
            .constant_batches
            .pop()
            .expect("the module's batch is still open");
        self.build_constants(batch, &span);
        if let Some(value) = self.constant_values.get(&id) {
            binding.value = Some(value.clone());
        }
    }

    /// The top-level computed `const` items of `module` other than `except`
    /// that haven't expanded yet, in the order they are written. With the
    /// fast path off, that is every `const`.
    fn unexpanded_constants(&self, module: ModuleId, except: ItemId) -> Vec<ItemId> {
        let fast = self.fast_path_enabled(module);
        let mut found = self
            .closure
            .items
            .iter()
            .filter(|(id, indexed)| {
                **id != except
                    && indexed.module == module
                    && !indexed.expanded
                    && indexed.group.is_none()
            })
            .filter(|(id, _)| {
                self.closure.group_of(**id).iter().any(|item| {
                    matches!(item, Item::Binding(binding)
                        if binding.syntax.id == **id
                            && binding.kind == BindingKind::Const
                            && binding.value.as_ref().is_some_and(|value| !fast || !is_literal_initializer(value)))
                })
            })
            .map(|(id, indexed)| (indexed.position, *id))
            .collect::<Vec<_>>();
        found.sort_unstable();
        found.into_iter().map(|(_, id)| id).collect()
    }

    /// Builds and runs the entries of `batch`, one library for every `const`
    /// whose closure reaches no other `const` of the batch still without a
    /// value, then the next library for the rest.
    fn build_constants(&mut self, batch: Vec<PendingConstant>, span: &Span) {
        let Some(syntax_module) = self.syntax_module else {
            return self.evaluate_constants(batch);
        };
        let mut remaining = batch;
        while !remaining.is_empty() {
            let waiting = remaining
                .iter()
                .map(|pending| pending.binding.syntax.id)
                .collect::<HashSet<_>>();
            let mut ready = Vec::new();
            let mut later = Vec::new();
            for pending in remaining {
                let id = pending.binding.syntax.id;
                let Some(value) = pending.binding.value.as_ref() else {
                    continue;
                };
                let entry = check_program::constant_entry_function(
                    &pending.binding,
                    value,
                    &mut self.next_syntax_id,
                    syntax_module,
                );
                let Some(entry_value) = entry.value.clone() else {
                    continue;
                };
                let module = pending.module;
                // The `const` that started the batch is still expanding, so
                // reaching it is no cycle.
                self.soft_stage += 1;
                let closure = self.settle(span, |expander| {
                    let templates = &expander.template_items;
                    let lookup = Lookup {
                        scopes: &expander.scopes,
                        parents: &expander.parent_modules,
                        companions: &expander.companion_modules,
                    };
                    expander
                        .closure
                        .closure_of_expression(&lookup, module, &entry_value, &|item| {
                            templates.contains(&item)
                        })
                });
                self.soft_stage -= 1;
                let Ok(closure) = closure else {
                    self.constant_failures.insert(id);
                    continue;
                };
                let ready_constant = ReadyConstant {
                    pending,
                    entry,
                    closure,
                };
                if ready_constant
                    .closure
                    .items
                    .iter()
                    .any(|item| *item != id && waiting.contains(item))
                {
                    later.push(ready_constant);
                } else {
                    ready.push(ready_constant);
                }
            }
            if ready.is_empty() {
                // Each one waits for another, which is a cycle; the build
                // reports it.
                ready = std::mem::take(&mut later);
            }
            self.build_constant_library(ready, span);
            remaining = later.into_iter().map(|ready| ready.pending).collect();
        }
    }

    /// Builds one library for the entries of `ready`, runs them, and writes
    /// their values back. A library that fails to build is built again one
    /// `const` at a time, so each error is reported for its own `const` and
    /// the rest still get their values.
    fn build_constant_library(&mut self, ready: Vec<ReadyConstant>, span: &Span) {
        let Some(first) = ready.first() else {
            return;
        };
        let Some(shell) = self.program_shell.clone() else {
            return self.evaluate_constants(ready.into_iter().map(|ready| ready.pending).collect());
        };
        let program_started = std::time::Instant::now();
        let Ok(compiled_only) = self.compiled_only(span) else {
            for constant in &ready {
                self.constant_failures.insert(constant.pending.binding.syntax.id);
            }
            return;
        };
        let module = first.pending.module;
        let name = first.pending.binding.name.clone();
        let mut wanted_items = compiled_only.closure.clone();
        let mut macros_used = BTreeSet::new();
        let mut added = compiled_only.items.clone();
        let mut entries = Vec::with_capacity(ready.len());
        for constant in &ready {
            wanted_items.extend(constant.closure.items.iter().copied());
            macros_used.extend(constant.closure.macros_used.iter().copied());
            added.push((constant.pending.module, Item::Binding(constant.entry.clone())));
            entries.push((
                constant.pending.module,
                constant.pending.binding.syntax.id,
                constant.entry.name.clone(),
            ));
        }
        let (check_program, templates) =
            self.closure_check_program(&shell, module, name, wanted_items, macros_used, added);
        let request = compiled_call::ClosureLibraryRequest {
            program: &shell,
            check_program,
            templates,
            entries,
            next_syntax_id: self.next_syntax_id,
            program_time: program_started.elapsed(),
            inputs: None,
        };
        match compiled_call::prepare_compiled_library(request) {
            None => self.evaluate_constants(ready.into_iter().map(|ready| ready.pending).collect()),
            Some(Ok(_)) => {
                for constant in ready {
                    self.run_constant(constant.pending);
                }
            }
            // A library still being built leaves the initializers as written.
            Some(Err(diagnostics))
                if !diagnostics.is_empty()
                    && diagnostics.iter().all(crate::macro_build::is_pending_library) => {}
            Some(Err(_)) if ready.len() > 1 => {
                for constant in ready {
                    self.build_constant_library(vec![constant], span);
                }
            }
            Some(Err(diagnostics)) => {
                let binding = &first.pending.binding;
                self.constant_failures.insert(binding.syntax.id);
                let at = binding
                    .value
                    .as_ref()
                    .map_or_else(|| binding.syntax.span.clone(), |value| value.syntax().span.clone());
                for mut diagnostic in diagnostics {
                    if matches!(diagnostic.span, Span::Compiler) {
                        diagnostic.span = at.clone();
                    }
                    // The entry's `Lift.lift` call is where the `const` is
                    // written, so a type with no implementation is reported
                    // there.
                    if diagnostic.span == binding.syntax.span
                        && diagnostic.message.contains("trait implementation")
                    {
                        diagnostic = Diagnostic::new(
                            at.clone(),
                            format!(
                                "the value of `{}` cannot be written back as an expression: its type does not implement `Lift`",
                                binding.name
                            ),
                        );
                    }
                    self.locate_span(&mut diagnostic.span);
                    self.diagnostics.push(diagnostic);
                }
            }
        }
    }

    /// Runs the entry of `pending` and writes its value back.
    fn run_constant(&mut self, pending: PendingConstant) {
        let PendingConstant { module, binding } = pending;
        let id = binding.syntax.id;
        let Some(value) = binding.value.as_ref() else {
            return;
        };
        let span = value.syntax().span.clone();
        match self.run_constant_entry(module, &binding, &span) {
            None => self.evaluate_constants(vec![PendingConstant { module, binding }]),
            Some(Ok(lifted)) => {
                let value = self.ascribe_constant(&binding, lifted);
                self.write_back_constant(&binding, value);
            }
            Some(Err(())) => {
                self.constant_failures.insert(id);
            }
        }
    }

    /// `lifted`, ascribed the type of the `const` when it is annotated.
    pub(super) fn ascribe_constant(&mut self, binding: &Binding, lifted: Expression) -> Expression {
        let Some(annotation) = binding.annotation_body() else {
            return lifted;
        };
        // Read again from its own tokens, so it has ids of its own.
        let ty = staple_syntax::parse_type_fragment(annotation.syntax(), false, &mut self.next_syntax_id)
            .unwrap_or_else(|_| annotation.clone());
        let mut syntax = lifted.syntax().clone();
        syntax.id = self.fresh_id();
        Expression::TypeAscription(Box::new(staple_syntax::TypeAscriptionExpression {
            syntax,
            value: Box::new(lifted),
            ty,
        }))
    }

    /// Folds each of `constants` with the evaluator, for a backend that has no
    /// compiled entries, and writes the values back.
    fn evaluate_constants(&mut self, constants: Vec<PendingConstant>) {
        for PendingConstant { module, mut binding } in constants {
            let written = binding.value.clone();
            self.evaluate_constant(module, &mut binding);
            if let Some(value) = binding.value.clone()
                && Some(&value) != written.as_ref()
            {
                self.write_back_constant(&binding, value);
            }
        }
    }

    /// Records `value` as what the `const` `binding` folded to, and puts it in
    /// place of the initializer in any expansion of the `const` already
    /// recorded. A `const` still expanding gets its folded form recorded, so a
    /// later library that reads it sees the value.
    fn write_back_constant(&mut self, binding: &Binding, value: Expression) {
        let id = binding.syntax.id;
        self.constant_values.insert(id, value.clone());
        if self.closure.items.get(&id).is_some_and(|indexed| indexed.group.is_none()) {
            let mut folded = binding.clone();
            folded.value = Some(value);
            self.closure
                .record_expansion(id, Rc::new(vec![Item::Binding(folded)]), false);
            return;
        }
        let replace = |items: &Rc<Vec<Item>>| -> Rc<Vec<Item>> {
            let mut items = items.as_ref().clone();
            for item in &mut items {
                if let Item::Binding(binding) = item
                    && binding.syntax.id == id
                {
                    binding.value = Some(value.clone());
                }
            }
            Rc::new(items)
        };
        if let Some(output) = self.item_expansions.get(&id) {
            let output = replace(output);
            self.item_expansions.insert(id, output);
        }
        if let Some(group) = self.closure.items.get(&id).and_then(|indexed| indexed.group.clone()) {
            let complete = self.closure.items[&id].expanded;
            self.closure.record_expansion(id, replace(&group), complete);
        }
    }
}

/// Whether `initializer` is made only of literals, `-` on them, a float's
/// `from_bits` of an integer literal, names of other values, products of
/// these, and `+`, `-` and `*` over these with no float literal. The compiler
/// tries to fold such an initializer itself, with no library, and a module's
/// library leaves it out.
pub(super) fn is_literal_initializer(initializer: &Expression) -> bool {
    fn names(expression: &Expression) -> bool {
        match expression {
            Expression::Name(_) => true,
            Expression::Access(access) => {
                matches!(access.accessor, staple_syntax::Accessor::Name(_)) && names(&access.value)
            }
            _ => false,
        }
    }
    fn floats(expression: &Expression) -> bool {
        match expression {
            Expression::Float(_) => true,
            Expression::Unary(unary) => floats(&unary.operand),
            Expression::Binary(binary) => floats(&binary.left) || floats(&binary.right),
            _ => false,
        }
    }
    match initializer {
        Expression::Integer(_)
        | Expression::Float(_)
        | Expression::String(_)
        | Expression::Char(_)
        | Expression::Byte(_) => true,
        expression if names(expression) => true,
        Expression::Unary(unary) => {
            unary.operator == staple_syntax::UnaryOperator::Negate && is_literal_initializer(&unary.operand)
        }
        Expression::Binary(binary) => {
            matches!(
                binary.operator,
                staple_syntax::BinaryOperator::Add
                    | staple_syntax::BinaryOperator::Subtract
                    | staple_syntax::BinaryOperator::Multiply
            ) && !floats(initializer)
                && is_literal_initializer(&binary.left)
                && is_literal_initializer(&binary.right)
        }
        Expression::Product(product) => product.elements.iter().all(|element| {
            !element.spread && !element.named_spread && is_literal_initializer(&element.value)
        }),
        Expression::Call(call) => {
            let from_bits = match call.callee.as_ref() {
                Expression::Name(name) => name.name == "from_bits",
                Expression::Access(access) => {
                    matches!(&access.accessor, staple_syntax::Accessor::Name(name) if name == "from_bits")
                        && names(&access.value)
                }
                _ => false,
            };
            !call.spread && from_bits && matches!(call.argument.as_ref(), Expression::Integer(_))
        }
        _ => false,
    }
}
