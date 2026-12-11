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
    /// Whether `binding` is a top-level `const`, which is collected with the
    /// other `const`s of its module into one library.
    pub(super) fn computes_constant(&self, binding: &Binding) -> bool {
        binding.kind == BindingKind::Const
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
        let reported = self.diagnostics.len();
        if self
            .ensure_expression_ready(module, value, &span, Some(&binding.name))
            .is_err()
        {
            self.constant_failures.insert(id);
            if let Some(reason) = self.take_pending_since(reported) {
                self.report_pending_constant(binding, reason.as_deref());
            }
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
            // The stage check above finds a `const` that reaches itself, unless
            // it was made ready where a cycle is not an error.
            fast_constants::FastFold::Cycle => {
                self.constant_failures.insert(id);
                self.diagnostics.push(Diagnostic::new(
                    span,
                    format!(
                        "constant `{}` is needed to compute its own value",
                        binding.name
                    ),
                ));
                return;
            }
            fast_constants::FastFold::Declined => {}
        }
        self.constants_collected.insert(id);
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

    /// Gives the block-level `const` `binding` its value under the compiled
    /// engine: folded by the compiler if it can, and otherwise built in a
    /// library of its own, since it can't be collected ahead of the walk. Its
    /// initializer may read an earlier local `const` but no other local.
    pub(super) fn fold_block_constant(&mut self, module: ModuleId, binding: &mut Binding) {
        let id = binding.syntax.id;
        if let Some(value) = self.constant_values.get(&id) {
            binding.value = Some(value.clone());
            return;
        }
        if self.constant_failures.contains(&id) {
            return;
        }
        let Some(value) = binding.value.clone() else {
            return;
        };
        let span = value.syntax().span.clone();
        let Some(locals) = self.local_constants_read(&value) else {
            self.constant_failures.insert(id);
            return;
        };
        let readied = match self.syntax_module {
            Some(syntax_module) => check_program::with_local_constants(
                binding,
                &value,
                locals.clone(),
                &mut self.next_syntax_id,
                syntax_module,
            ),
            None => value.clone(),
        };
        let reported = self.diagnostics.len();
        if self
            .ensure_expression_ready(module, &readied, &span, Some(&binding.name))
            .is_err()
        {
            self.constant_failures.insert(id);
            if let Some(reason) = self.take_pending_since(reported) {
                self.report_pending_constant(binding, reason.as_deref());
            }
            return;
        }
        if let Some(substituted) = substitute_local_constants(&value, &locals) {
            let mut candidate = binding.clone();
            candidate.value = Some(substituted);
            match self.fold_constant_here(module, &candidate) {
                fast_constants::FastFold::Folded(value) => {
                    self.constant_values.insert(id, value.clone());
                    binding.value = Some(value);
                    return;
                }
                fast_constants::FastFold::Failed => {
                    self.constant_failures.insert(id);
                    return;
                }
                fast_constants::FastFold::Cycle | fast_constants::FastFold::Declined => {}
            }
        }
        let mut pending = binding.clone();
        pending.value = Some(readied);
        self.build_constants(
            vec![PendingConstant {
                module,
                binding: pending,
            }],
            &span,
        );
        if let Some(value) = self.constant_values.get(&id) {
            binding.value = Some(value.clone());
        }
    }

    /// The earlier local constants `initializer` reads, with their folded
    /// values, or `None` when it names another local, which is reported.
    fn local_constants_read(
        &mut self,
        initializer: &Expression,
    ) -> Option<Vec<(String, Expression)>> {
        let scan = super::scan::Scan::expression(initializer, &[], self.closure.std_modules());
        let mut locals: Vec<(String, Expression)> = Vec::new();
        let mut allowed = true;
        for (name, syntax) in scan.values {
            // A name a macro wrote resolves where that macro is.
            if syntax.definition_module().is_some() {
                continue;
            }
            let local = self
                .local_scopes
                .iter()
                .rev()
                .find_map(|frame| frame.iter().rev().find(|(bound, _)| *bound == name));
            match local {
                None => {}
                Some((_, Some(constant))) => {
                    if !locals.iter().any(|(read, _)| *read == name)
                        && let Some(value) = self.constant_values.get(constant)
                    {
                        locals.push((name, value.clone()));
                    }
                }
                Some((_, None)) => {
                    allowed = false;
                    self.diagnostics.push(Diagnostic::new(
                        syntax.span.clone(),
                        format!("a `const` initializer cannot use the local binding `{name}`"),
                    ));
                }
            }
        }
        allowed.then_some(locals)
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
            return self.refuse_constants(batch);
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
                let reported = self.diagnostics.len();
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
                    if let Some(reason) = self.take_pending_since(reported) {
                        self.report_pending_constant(&pending.binding, reason.as_deref());
                    }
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
            return self.refuse_constants(ready.into_iter().map(|ready| ready.pending).collect());
        };
        let program_started = std::time::Instant::now();
        let reported = self.diagnostics.len();
        let reached = ready
            .iter()
            .flat_map(|constant| constant.closure.items.iter().copied())
            .collect();
        let Ok(mut wanted_items) = self.with_syntax_library(reached, span) else {
            for constant in &ready {
                self.constant_failures
                    .insert(constant.pending.binding.syntax.id);
            }
            // The standard library's macros may still be being built, which
            // holds up each constant's own library.
            if let Some(reason) = self.take_pending_since(reported) {
                self.report_pending_constants(&ready, reason.as_deref());
            }
            return;
        };
        let module = first.pending.module;
        let name = first.pending.binding.name.clone();
        let mut macros_used = BTreeSet::new();
        let mut added = Vec::new();
        let mut entries = Vec::with_capacity(ready.len());
        for constant in &ready {
            self.checked_units
                .extend(constant.closure.items.iter().copied());
            wanted_items.extend(constant.closure.items.iter().copied());
            macros_used.extend(constant.closure.macros_used.iter().copied());
            added.push((
                constant.pending.module,
                Item::Binding(Box::new(constant.entry.clone())),
            ));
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
            None => self.refuse_constants(ready.into_iter().map(|ready| ready.pending).collect()),
            Some(Ok(_)) => {
                for constant in ready {
                    self.run_constant(constant.pending);
                }
            }
            // A library still being built leaves the initializers as written,
            // and each says so where it is written.
            Some(Err(diagnostics))
                if !diagnostics.is_empty()
                    && diagnostics
                        .iter()
                        .all(crate::macro_build::is_pending_library) =>
            {
                let reason = unavailable_reason(&diagnostics);
                self.report_pending_constants(&ready, reason.as_deref());
            }
            Some(Err(_)) if ready.len() > 1 => {
                for constant in ready {
                    self.build_constant_library(vec![constant], span);
                }
            }
            Some(Err(diagnostics)) => {
                let binding = &first.pending.binding;
                self.constant_failures.insert(binding.syntax.id);
                let at = binding.value.as_ref().map_or_else(
                    || binding.syntax.span.clone(),
                    |value| value.syntax().span.clone(),
                );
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

    /// Says, at each initializer of `ready`, that its library is still being
    /// built, or can't be built for `reason`, which leaves the initializer as
    /// written.
    fn report_pending_constants(&mut self, ready: &[ReadyConstant], reason: Option<&str>) {
        for constant in ready {
            self.report_pending_constant(&constant.pending.binding, reason);
        }
    }

    fn report_pending_constant(&mut self, binding: &Binding, reason: Option<&str>) {
        let mut at = binding.value.as_ref().map_or_else(
            || binding.syntax.span.clone(),
            |value| value.syntax().span.clone(),
        );
        self.locate_span(&mut at);
        let message = match reason {
            Some(reason) => format!("constant `{}` is not computed: {reason}", binding.name),
            None => format!("constant `{}` is being compiled", binding.name),
        };
        self.diagnostics.push(Diagnostic::information(at, message));
    }

    /// Whether every diagnostic since `reported` says a library is still
    /// being built or can't be built. They are dropped if so: what waits is
    /// the constant, which says so itself. Returns the reason a library can't
    /// be built, if one says so.
    fn take_pending_since(&mut self, reported: usize) -> Option<Option<String>> {
        let pending = self.diagnostics.len() > reported
            && self.diagnostics[reported..]
                .iter()
                .all(crate::macro_build::is_pending_library);
        if !pending {
            return None;
        }
        let reason = unavailable_reason(&self.diagnostics[reported..]);
        self.diagnostics.truncate(reported);
        Some(reason)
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
            None => self.refuse_constants(vec![PendingConstant { module, binding }]),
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
        let ty = staple_syntax::parse_type_fragment(
            annotation.syntax(),
            false,
            &mut self.next_syntax_id,
        )
        .unwrap_or_else(|_| annotation.clone());
        let mut syntax = lifted.syntax().clone();
        syntax.id = self.fresh_id();
        Expression::TypeAscription(Box::new(staple_syntax::TypeAscriptionExpression {
            syntax,
            value: Box::new(lifted),
            ty,
        }))
    }

    /// Reports, at each of `constants`, that no compiled code can compute it:
    /// computing a `const` the compiler doesn't fold needs the standard
    /// library, and a backend to run it.
    fn refuse_constants(&mut self, constants: Vec<PendingConstant>) {
        for PendingConstant { binding, .. } in constants {
            self.constant_failures.insert(binding.syntax.id);
            let mut at = binding.value.as_ref().map_or_else(
                || binding.syntax.span.clone(),
                |value| value.syntax().span.clone(),
            );
            self.locate_span(&mut at);
            let message = match self.syntax_module {
                None => format!(
                    "computing constant `{}` needs the standard library",
                    binding.name
                ),
                Some(_) => format!(
                    "internal error: constant `{}` could not be computed as compiled code",
                    binding.name
                ),
            };
            self.diagnostics.push(Diagnostic::new(at, message));
        }
    }

    /// Records `value` as what the `const` `binding` folded to, and puts it in
    /// place of the initializer in any expansion of the `const` already
    /// recorded. A `const` still expanding gets its folded form recorded, so a
    /// later library that reads it sees the value.
    fn write_back_constant(&mut self, binding: &Binding, value: Expression) {
        let id = binding.syntax.id;
        self.constant_values.insert(id, value.clone());
        if self
            .closure
            .items
            .get(&id)
            .is_some_and(|indexed| indexed.group.is_none())
        {
            let mut folded = binding.clone();
            folded.value = Some(value);
            self.closure.record_expansion(
                id,
                Rc::new(vec![Item::Binding(Box::new(folded))]),
                false,
            );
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
        if let Some(group) = self
            .closure
            .items
            .get(&id)
            .and_then(|indexed| indexed.group.clone())
        {
            let complete = self.closure.items[&id].expanded;
            self.closure.record_expansion(id, replace(&group), complete);
        }
    }
}

/// `initializer` with each name of `locals` replaced by its value, when the
/// names are only inside the shapes the compiler folds; `None` otherwise.
fn substitute_local_constants(
    initializer: &Expression,
    locals: &[(String, Expression)],
) -> Option<Expression> {
    if locals.is_empty() {
        return Some(initializer.clone());
    }
    let substitute = |expression: &Expression| substitute_local_constants(expression, locals);
    Some(match initializer {
        // A folded value writes a suffix on every number, so the ascription of
        // an annotated `const` adds nothing here.
        Expression::Name(name) => match locals.iter().find(|(local, _)| *local == name.name) {
            Some((_, Expression::TypeAscription(ascription))) => (*ascription.value).clone(),
            Some((_, value)) => value.clone(),
            None => initializer.clone(),
        },
        Expression::Access(access) => {
            let mut access = access.clone();
            access.value = Box::new(substitute(&access.value)?);
            Expression::Access(access)
        }
        Expression::Unary(unary) => {
            let mut unary = unary.clone();
            unary.operand = Box::new(substitute(&unary.operand)?);
            Expression::Unary(unary)
        }
        Expression::Binary(binary) => {
            let mut binary = binary.clone();
            binary.left = Box::new(substitute(&binary.left)?);
            binary.right = Box::new(substitute(&binary.right)?);
            Expression::Binary(binary)
        }
        Expression::Product(product) => {
            let mut product = product.clone();
            for element in &mut product.elements {
                element.value = substitute(&element.value)?;
            }
            Expression::Product(product)
        }
        Expression::TypeAscription(ascription) => {
            let mut ascription = ascription.clone();
            ascription.value = Box::new(substitute(&ascription.value)?);
            Expression::TypeAscription(ascription)
        }
        Expression::Call(call) => {
            let mut call = call.clone();
            call.argument = Box::new(substitute(&call.argument)?);
            Expression::Call(call)
        }
        Expression::Integer(_)
        | Expression::Float(_)
        | Expression::String(_)
        | Expression::Char(_) => initializer.clone(),
        _ => return None,
    })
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
            unary.operator == staple_syntax::UnaryOperator::Negate
                && is_literal_initializer(&unary.operand)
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

/// The reason the first of `diagnostics` that says a library can't be built
/// gives.
fn unavailable_reason(diagnostics: &[Diagnostic]) -> Option<String> {
    diagnostics
        .iter()
        .find_map(|diagnostic| crate::macro_build::pending_library_reason(diagnostic).flatten())
        .map(str::to_owned)
}
