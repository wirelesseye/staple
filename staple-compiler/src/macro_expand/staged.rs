//! Stage-ordered expansion.
//!
//! A macro runs only after everything it needs has been expanded: every item
//! in its compile-time closure, and the macros those items call. Items are
//! expanded on demand and remembered by their original syntax id, so the module
//! walk finds them done and puts them back where they were written.
use super::closure::{ItemId, ItemKind, Lookup, MacroClosure};
use super::*;

/// The interpreter's transient state, set aside while an item is expanded
/// ahead of its turn from the middle of another expansion.
pub(super) struct SavedState {
    expansion_stack: Vec<MacroKey>,
    modifier_frames: Vec<(MacroKey, Vec<super::PendingModifier>)>,
    emitted_items: Option<Vec<Item>>,
    quote_context: Option<MetaType>,
    invocation_spans: Vec<Span>,
    root_invocation_span: Option<Span>,
    type_env: TypeEnv,
    call_target: Option<MetaType>,
    pending_return: Option<Value>,
    pending_break: Option<Value>,
    pending_continue: bool,
    argument_place: Option<EnvironmentBinding>,
    helper_eval_depth: usize,
    loop_types: Vec<Vec<CompileType>>,
    steps: usize,
    compile_time_depth: usize,
    running_macros: Vec<ItemId>,
    local_scopes: Vec<Vec<(String, Option<SyntaxId>)>>,
}

/// A step of the staged expansion in progress: a macro being made ready or an
/// item being expanded.
#[derive(Clone, PartialEq)]
pub(super) enum StageNode {
    Macro(MacroKey),
    Item(ItemId),
}

/// What a top-level item expanded to: the items that go in its place in the
/// module, and the form the interpreter and closure scans see.
pub(super) struct Expanded {
    pub(super) output: Rc<Vec<Item>>,
    pub(super) group: Rc<Vec<Item>>,
}

impl MacroExpander {
    pub(super) fn save_state(&mut self) -> SavedState {
        SavedState {
            expansion_stack: std::mem::take(&mut self.expansion_stack),
            modifier_frames: std::mem::take(&mut self.modifier_frames),
            emitted_items: self.emitted_items.take(),
            quote_context: self.quote_context.take(),
            invocation_spans: std::mem::take(&mut self.invocation_spans),
            root_invocation_span: self.root_invocation_span.take(),
            type_env: std::mem::take(&mut self.type_env),
            call_target: self.call_target.take(),
            pending_return: self.pending_return.take(),
            pending_break: self.pending_break.take(),
            pending_continue: std::mem::take(&mut self.pending_continue),
            argument_place: self.argument_place.take(),
            helper_eval_depth: std::mem::take(&mut self.helper_eval_depth),
            loop_types: std::mem::take(&mut self.loop_types),
            steps: std::mem::take(&mut self.steps),
            compile_time_depth: std::mem::take(&mut self.compile_time_depth),
            running_macros: std::mem::take(&mut self.running_macros),
            local_scopes: std::mem::take(&mut self.local_scopes),
        }
    }

    pub(super) fn restore_state(&mut self, saved: SavedState) {
        self.expansion_stack = saved.expansion_stack;
        self.modifier_frames = saved.modifier_frames;
        self.emitted_items = saved.emitted_items;
        self.quote_context = saved.quote_context;
        self.invocation_spans = saved.invocation_spans;
        self.root_invocation_span = saved.root_invocation_span;
        self.type_env = saved.type_env;
        self.call_target = saved.call_target;
        self.pending_return = saved.pending_return;
        self.pending_break = saved.pending_break;
        self.pending_continue = saved.pending_continue;
        self.argument_place = saved.argument_place;
        self.helper_eval_depth = saved.helper_eval_depth;
        self.loop_types = saved.loop_types;
        self.steps = saved.steps;
        self.compile_time_depth = saved.compile_time_depth;
        self.running_macros = saved.running_macros;
        self.local_scopes = saved.local_scopes;
    }

    /// Makes `definition` ready to run: its closure is expanded, and so are
    /// the macros that closure calls. Compiler-provided macros and templates
    /// need nothing. `Ok` says whether anything was done now; `Err` means the
    /// macro depends on itself, which is reported at `call_span`.
    pub(super) fn ensure_ready(
        &mut self,
        definition: &MacroDefinition,
        call_span: &Span,
    ) -> Result<bool, ()> {
        if !matches!(definition.kind, MacroKind::User(_)) || definition.is_template {
            return Ok(false);
        }
        let key = definition.key.clone();
        if self.macros_ready.contains(&key) {
            return Ok(false);
        }
        if self.macros_failed.contains(&key) {
            return Err(());
        }
        // A dependency's package library already holds and checked this
        // macro, so it needs no closure of its own.
        if compiled_call::compiled_library_available(&definition.overload_id()) {
            self.prepared_macros.insert(definition.declaration.syntax.id);
            self.macro_ready_order.push(key.name.clone());
            self.macros_ready.insert(key);
            return Ok(true);
        }
        let node = StageNode::Macro(key.clone());
        if self.soft_stage > 0 && self.record_cycle(&node) {
            return Ok(false);
        }
        if self.cycle_at(&node, call_span) {
            return Err(());
        }
        self.stage_stack.push(StageNode::Macro(key.clone()));
        let saved = self.save_state();
        let outcome = self.make_ready(definition, call_span);
        self.restore_state(saved);
        self.stage_stack.pop();
        match outcome {
            Ok(()) => {
                self.macro_ready_order.push(key.name.clone());
                self.macros_ready.insert(key);
                Ok(true)
            }
            Err(()) => Err(()),
        }
    }

    fn make_ready(&mut self, definition: &MacroDefinition, call_span: &Span) -> Result<(), ()> {
        let start = definition.declaration.syntax.id;
        let closure = self.settle(call_span, |expander| expander.macro_closure(start))?;
        self.macro_closures.insert(start, closure.clone());
        self.prepare_compiled_macro(definition, &closure, call_span)?;
        Ok(())
    }

    /// The `@compiled_only` items and the closure items they need. They are
    /// the same for every closure library, so they are expanded once.
    pub(super) fn compiled_only(&mut self, call_span: &Span) -> Result<Rc<CompiledOnlyItems>, ()> {
        if let Some(cached) = &self.compiled_only_expanded {
            return Ok(cached.clone());
        }
        let closure = if self.compiled_only_items.is_empty() {
            std::collections::BTreeSet::new()
        } else {
            self.settle(call_span, |expander| {
                let lookup = Lookup {
                    scopes: &expander.scopes,
                    parents: &expander.parent_modules,
                    companions: &expander.companion_modules,
                };
                let templates = &expander.template_items;
                MacroClosure {
                    items: expander.closure.closure_of_items(
                        &lookup,
                        &expander.compiled_only_items,
                        &|item| templates.contains(&item),
                    ),
                    macros_used: std::collections::BTreeSet::new(),
                }
            })?
            .items
        };
        let mut items = Vec::with_capacity(self.compiled_only_items.len());
        for (module, mut item) in self.compiled_only_items.clone() {
            self.expand_item(module, &mut item, 1);
            // They are compiled, so a compile-time helper's body is expanded
            // too; `expand_item` skips it.
            self.expand_compile_time_helper(module, &mut item);
            items.push((module, item));
        }
        let cached = Rc::new(CompiledOnlyItems { closure, items });
        self.compiled_only_expanded = Some(cached.clone());
        Ok(cached)
    }

    /// A hash of what a macro's library is built from: the macro's name and
    /// the text of the items of its closure and of the macros they call,
    /// without trivia, positions or ids. An edit elsewhere leaves it as it
    /// was.
    fn closure_inputs(
        &mut self,
        shell: &Program,
        definition: &MacroDefinition,
        closure: &MacroClosure,
        wanted_items: &std::collections::BTreeSet<ItemId>,
        compiled_only: &CompiledOnlyItems,
    ) -> u64 {
        use std::hash::{Hash, Hasher};
        // Item ids follow the source's layout, so the units are hashed in an
        // order of their own.
        let mut hashes = Vec::new();
        for id in wanted_items.iter().chain(&closure.macros_used) {
            if let Some(hash) = self.unit_hash(shell, *id) {
                hashes.push(hash);
            }
        }
        for (module, item) in &compiled_only.items {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            shell.module_dotted_name(*module).hash(&mut hasher);
            hash_item_text(&mut hasher, item);
            hashes.push(hasher.finish());
        }
        hashes.sort_unstable();
        hashes.dedup();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        definition.key.name.hash(&mut hasher);
        shell
            .module_dotted_name(definition.key.module)
            .hash(&mut hasher);
        hashes.hash(&mut hasher);
        hasher.finish()
    }

    /// The source hash of closure unit `id`, kept until the unit expands
    /// again. The expansion it was taken from is kept with it, so a new
    /// expansion can't be mistaken for it.
    fn unit_hash(&mut self, shell: &Program, id: ItemId) -> Option<u64> {
        use std::hash::{Hash, Hasher};
        let indexed = self.closure.items.get(&id)?;
        let expansion = indexed.group.clone();
        if let Some((kept, hash)) = self.unit_hashes.get(&id)
            && match (kept, &expansion) {
                (None, None) => true,
                (Some(kept), Some(expansion)) => Rc::ptr_eq(kept, expansion),
                _ => false,
            }
        {
            return Some(*hash);
        }
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        shell.module_dotted_name(indexed.module).hash(&mut hasher);
        self.closure
            .for_each_in_group(id, |item| hash_item_text(&mut hasher, item));
        let hash = hasher.finish();
        self.unit_hashes.insert(id, (expansion, hash));
        Some(hash)
    }

    fn prepare_compiled_macro(
        &mut self,
        definition: &MacroDefinition,
        closure: &MacroClosure,
        call_span: &Span,
    ) -> Result<(), ()> {
        let start = definition.declaration.syntax.id;
        let compiling = super::compiled_call::compiling();
        if !(compiling || self.check_before_run)
            || self.readying_for_check
            || definition.is_template
            || !matches!(definition.kind, super::MacroKind::User(_))
            || self.prepared_macros.contains(&start)
        {
            return Ok(());
        }
        if !compiling && self.in_standard_library(definition.key.module) {
            // The standard library's macro code is checked with the library.
            return Ok(());
        }
        if compiling && super::compiled_call::compiled_library_available(&definition.overload_id()) {
            self.prepared_macros.insert(start);
            return Ok(());
        }
        let Some(shell) = self.program_shell.clone() else {
            return Ok(());
        };
        self.checked_units.extend(closure.items.iter().copied());
        let program_started = std::time::Instant::now();
        let compiled_only = self.compiled_only(call_span)?;
        let extra_items = compiled_only.closure.clone();
        let mut wanted_items = closure.items.clone();
        wanted_items.extend(extra_items);
        let entry_name = super::check_program::entry_function_name(&definition.declaration);
        let entry = (definition.key.module, start, entry_name);
        // Only a backend that can reuse a library asks for the hash.
        let mut inputs = None;
        if compiling {
            let ready =
                super::compiled_call::prepare_unchanged_library(&shell, &entry, &mut || {
                    let hash = self.closure_inputs(
                        &shell,
                        definition,
                        closure,
                        &wanted_items,
                        &compiled_only,
                    );
                    inputs = Some(hash);
                    hash
                });
            if let Some(ready_ids) = ready {
                self.prepared_macros.extend(ready_ids);
                return Ok(());
            }
        }
        let (check_program, templates) = self.closure_check_program(
            &shell,
            definition.key.module,
            definition.key.name.clone(),
            wanted_items,
            closure.macros_used.clone(),
            compiled_only.items.clone(),
        );
        let result = if compiling {
            let request = super::compiled_call::ClosureLibraryRequest {
                program: &shell,
                check_program,
                templates,
                entries: vec![entry],
                next_syntax_id: self.next_syntax_id,
                program_time: program_started.elapsed(),
                inputs,
            };
            super::compiled_call::prepare_compiled_library(request)
        } else {
            // Nothing is compiled, but the macro's code is still resolved and
            // type-checked as ordinary code before it runs.
            Some(
                crate::NameResolver::pre_expanded(self.next_syntax_id)
                    .resolve_program(check_program)
                    .and_then(|resolved| crate::TypeChecker::new().check(resolved))
                    .map(|_| vec![start]),
            )
        };
        if let Some(result) = result {
            match result {
                Ok(ready_ids) => {
                    self.prepared_macros.extend(ready_ids);
                }
                Err(diagnostics) => {
                    // The check of the macro's code is the real one, so the
                    // interpreter's would only report it again.
                    self.macro_checks.insert(definition.key.clone(), false);
                    // The build fails the same way at every invocation, so
                    // it is reported once, at the first.
                    self.macros_failed.insert(definition.key.clone());
                    // A macro whose library is still being built gets no
                    // "while expanding" trailer: nothing went wrong.
                    if !diagnostics.is_empty()
                        && diagnostics.iter().all(crate::macro_build::is_pending_library)
                    {
                        self.suppress_expansion_trailer = true;
                    }
                    for mut diagnostic in diagnostics {
                        if matches!(diagnostic.span, Span::Compiler) {
                            diagnostic.span = call_span.clone();
                        }
                        self.locate_span(&mut diagnostic.span);
                        self.diagnostics.push(diagnostic);
                    }
                    return Err(());
                }
            }
        }
        Ok(())
    }

    /// The closure-only check program of a closure library: the items of
    /// `wanted_items` as expansion left them, with `added` put in their
    /// modules. `name` and `module` name what the library is for.
    pub(super) fn closure_check_program(
        &mut self,
        shell: &Program,
        module: ModuleId,
        name: String,
        wanted_items: std::collections::BTreeSet<ItemId>,
        macros_used: std::collections::BTreeSet<ItemId>,
        added: Vec<(ModuleId, Item)>,
    ) -> (Program, super::lower_quote::TemplateTable) {
        let mut groups = HashMap::new();
        for id in &wanted_items {
            if groups.contains_key(id) {
                continue;
            }
            let Some(indexed) = self.closure.items.get(id) else {
                continue;
            };
            let (module, position) = (indexed.module, indexed.position);
            let mut items = self.closure.group_of(*id).as_ref().clone();
            items.retain(|item| !self.interpreted_only_items.contains(&item.syntax().id));
            let mut expanded_items = Vec::with_capacity(items.len());
            for mut item in items {
                if matches!(item, Item::Modified(_)) {
                    self.expand_item(module, &mut item, 0);
                    if let Some(generated) = self.emitted_items.take() {
                        expanded_items.extend(self.expand_generated_items(module, generated, 1));
                    } else {
                        expanded_items.push(item);
                    }
                } else {
                    expanded_items.push(item);
                }
            }
            let mut items = expanded_items;
            self.expand_compile_time_items(module, &mut items);
            groups.insert(
                *id,
                super::check_program::ClosureGroup {
                    module,
                    position,
                    items,
                },
            );
        }
        let checked = super::check_program::CheckedMacro {
            name,
            module,
            closure: super::closure::MacroClosure {
                items: wanted_items,
                macros_used,
            },
        };
        let package = shell.package_of(module);
        let snapshot = super::check_program::CheckSnapshot {
            modules: Vec::new(),
            groups,
            compile_time: HashMap::new(),
            macros: vec![checked],
            added,
        };
        let (mut check_program, mut templates) = super::check_program::build_check_program_with(
            shell,
            &snapshot,
            package,
            &[&snapshot.macros[0]],
            &mut self.next_syntax_id,
            false,
        );
        if !snapshot.added.is_empty() {
            let mut per_module: Vec<Vec<Item>> = vec![Vec::new(); check_program.modules().len()];
            for (owner, item) in &snapshot.added {
                let mut item = item.clone();
                // Added after the program's quotations were lowered, so a
                // quotation in one, as in a `Lift` implementation, is lowered
                // here.
                if let Some(syntax_module) = shell.standard_library_syntax() {
                    super::lower_quote::QuoteLowering {
                        syntax_module,
                        module: *owner,
                        next_syntax_id: &mut self.next_syntax_id,
                        table: &mut templates,
                    }
                    .lower_item(&mut item);
                }
                per_module[owner.0].push(item);
            }
            for (module_index, compiled_items) in per_module.into_iter().enumerate() {
                if compiled_items.is_empty() {
                    continue;
                }
                let (mut parse_impls, rest): (Vec<_>, Vec<_>) =
                    compiled_items.into_iter().partition(|item| {
                        matches!(item, Item::TraitImplementation(implementation)
                            if matches!(implementation.trait_name.name.as_str(), "Parse" | "Splice"))
                    });
                let module_items = &mut check_program.modules_mut()[module_index].syntax.items;
                parse_impls.append(module_items);
                parse_impls.extend(rest);
                *module_items = parse_impls;
            }
        }
        (check_program, templates)
    }

    /// Checks, as ordinary code, the compile-time code of the program's own
    /// package that no closure or constant library held: macros nothing
    /// called, templates, and helpers and `Parse` implementations no library
    /// reached. They are checked together, in one program with their
    /// closures, and nothing is built. Dependencies need nothing: their
    /// package libraries check every macro they have.
    pub(super) fn check_unchecked_code(&mut self) {
        let Some(shell) = self.program_shell.clone() else {
            return;
        };
        let own_package = shell.package_of(shell.entry());
        let mut seeds = std::collections::BTreeSet::new();
        for (id, indexed) in &self.closure.items {
            if self.checked_units.contains(id)
                || self.module_packages[indexed.module.0] != own_package
                || self.in_standard_library(indexed.module)
            {
                continue;
            }
            let mut unchecked = false;
            self.closure.for_each_in_group(*id, |item| {
                unchecked |= self.is_checked_compile_time_code(indexed.module, item);
            });
            if unchecked {
                seeds.insert(*id);
            }
        }
        let Some(first) = seeds.first().copied() else {
            return;
        };
        let (module, span) = {
            let indexed = &self.closure.items[&first];
            (indexed.module, indexed.span.clone())
        };
        let start = self.diagnostics.len();
        let Ok(compiled_only) = self.compiled_only(&span) else {
            // What stopped the `@compiled_only` items stops every library,
            // and was reported where one needed them. The standard library's
            // macros may also still be being built; the check waits for them.
            self.diagnostics.truncate(start);
            return;
        };
        let mut wanted_items = compiled_only.closure.clone();
        let mut macros_used = std::collections::BTreeSet::new();
        for seed in &seeds {
            let closure = self.macro_closure(*seed);
            wanted_items.extend(closure.items);
            macros_used.extend(closure.macros_used);
        }
        let (check_program, _) = self.closure_check_program(
            &shell,
            module,
            String::new(),
            wanted_items,
            macros_used,
            compiled_only.items.clone(),
        );
        let request = super::compiled_call::CodeCheckRequest {
            program: &shell,
            module,
            check_program,
            next_syntax_id: self.next_syntax_id,
        };
        if let Some(Err(diagnostics)) = super::compiled_call::check_compiled_code(request) {
            for mut diagnostic in diagnostics {
                if matches!(diagnostic.span, Span::Compiler) {
                    diagnostic.span = span.clone();
                }
                self.locate_span(&mut diagnostic.span);
                self.diagnostics.push(diagnostic);
            }
        }
    }

    /// Whether `item` is compile-time code that is checked as ordinary code:
    /// a macro with a body, a compile-time helper, or a `Parse`
    /// implementation.
    fn is_checked_compile_time_code(&self, module: ModuleId, item: &Item) -> bool {
        match super::traits::plain_item(item) {
            Item::MacroDeclaration(declaration) => declaration.value.is_some(),
            Item::Binding(binding) => binding_is_compile_time_helper(binding),
            item @ Item::TraitImplementation(_) => self.is_compile_time_parse_item(module, item),
            _ => false,
        }
    }

    /// Whether `module` belongs to the standard library's package.
    pub(super) fn in_standard_library(&self, module: ModuleId) -> bool {
        self.syntax_module.is_some_and(|syntax| {
            self.module_packages[syntax.0].is_some()
                && self.module_packages[syntax.0] == self.module_packages[module.0]
        })
    }

    /// Makes an expression that compile-time code evaluates in `module`, such
    /// as a `const` initializer, ready to run: what it reaches is expanded.
    /// With `constant`, the initializer of that `const`, which compiled code
    /// computes: an item it reaches that is still expanding is a cycle,
    /// reported at `call_span`. Otherwise the evaluator rejects a `const` that
    /// reaches itself, so loops are only recorded.
    pub(super) fn ensure_expression_ready(
        &mut self,
        module: ModuleId,
        expression: &Expression,
        call_span: &Span,
        constant: Option<&str>,
    ) -> Result<(), ()> {
        if let Some(name) = constant
            && self.soft_stage == 0
            && let Some(chain) = self.constant_cycle(module, expression)
        {
            self.constants_readying.push(name.to_owned());
            self.record_cycle(&chain[0]);
            self.report_cycle(chain, call_span);
            self.constants_readying.pop();
            return Err(());
        }
        let saved = self.save_state();
        let soft = usize::from(constant.is_none());
        self.soft_stage += soft;
        if let Some(name) = constant {
            self.constants_readying.push(name.to_owned());
        }
        let outcome = self.settle(call_span, |expander| {
            let templates = &expander.template_items;
            let lookup = Lookup {
                scopes: &expander.scopes,
                parents: &expander.parent_modules,
                companions: &expander.companion_modules,
            };
            expander
                .closure
                .closure_of_expression(&lookup, module, expression, &|item| {
                    templates.contains(&item)
                })
        });
        if constant.is_some() {
            self.constants_readying.pop();
        }
        self.soft_stage -= soft;
        self.restore_state(saved);
        outcome.map(|_| ())
    }

    /// The chain back to an item still expanding that the `const` initializer
    /// `expression` needs, innermost such item first, with the items between
    /// them, so a cycle is reported through what links it rather than through
    /// whichever item of the closure is reached first.
    fn constant_cycle(&mut self, module: ModuleId, expression: &Expression) -> Option<Vec<StageNode>> {
        let templates = &self.template_items;
        let lookup = Lookup {
            scopes: &self.scopes,
            parents: &self.parent_modules,
            companions: &self.companion_modules,
        };
        let closure = self
            .closure
            .closure_of_expression(&lookup, module, expression, &|item| templates.contains(&item));
        for (position, node) in self.stage_stack.iter().enumerate().rev() {
            let StageNode::Item(id) = node else {
                continue;
            };
            let waiting = closure.items.contains(id)
                && self
                    .closure
                    .items
                    .get(id)
                    .is_some_and(|indexed| !indexed.expanded && !indexed.generates)
                && !self.constants_collected.contains(id);
            if !waiting {
                continue;
            }
            let path = self
                .closure
                .path_from_expression(&lookup, module, expression, *id)?;
            let mut chain = self.stage_stack[position..].to_vec();
            chain.extend(path.into_iter().map(StageNode::Item));
            return Some(chain);
        }
        None
    }

    /// Expands everything `compute` says is needed, and the macros it calls,
    /// until a rescan finds nothing new.
    pub(super) fn settle(
        &mut self,
        call_span: &Span,
        mut compute: impl FnMut(&mut Self) -> MacroClosure,
    ) -> Result<MacroClosure, ()> {
        loop {
            let closure = compute(self);
            let mut progressed = false;
            for used in &closure.macros_used {
                if let Some(used_key) = self.macro_by_item.get(used).cloned()
                    && let Some(used_definition) = self.definitions.get(&used_key).cloned()
                    && !self.macros_ready.contains(&used_key)
                {
                    // A macro already under way is a cycle through whichever
                    // item of this closure calls it.
                    if self
                        .stage_stack
                        .contains(&StageNode::Macro(used_key.clone()))
                    {
                        let lookup = Lookup {
                            scopes: &self.scopes,
                            parents: &self.parent_modules,
                            companions: &self.companion_modules,
                        };
                        let caller = self.closure.caller_of(&lookup, &closure.items, *used);
                        if let Some(caller) = caller {
                            // An item that makes names may only be reached
                            // because the closure over-approximates which names
                            // are needed, so that is recorded, not an error.
                            let generator = self.closure.items[&caller].generates;
                            self.cycle_through(
                                StageNode::Item(caller),
                                &used_key,
                                call_span,
                                !generator,
                            );
                            if generator {
                                continue;
                            }
                            return Err(());
                        }
                    }
                    self.ensure_ready(&used_definition, call_span)?;
                }
            }
            for item in &closure.items {
                if self
                    .closure
                    .items
                    .get(item)
                    .is_some_and(|indexed| !indexed.expanded)
                {
                    progressed |= self.ensure_expanded(*item, Some(call_span))?;
                }
            }
            // A name that resolves to nothing may be made by an item-position
            // macro or a modifier in the module it is written in, so expand
            // those first and look again.
            let lookup = Lookup {
                scopes: &self.scopes,
                parents: &self.parent_modules,
                companions: &self.companion_modules,
            };
            let unresolved = self.closure.unresolved_in(&lookup, &closure.items);
            let mut modules = Vec::new();
            for (module, _) in unresolved {
                if !modules.contains(&module) {
                    modules.push(module);
                }
            }
            for module in modules {
                for generator in self.closure.generators_in(module) {
                    // A name that nothing defines may or may not be made by a
                    // generator, so one that is already under way is not
                    // counted as a cycle; the name just stays unresolved.
                    self.soft_stage += 1;
                    let expanded = self.ensure_expanded(generator, None);
                    self.soft_stage -= 1;
                    progressed |= expanded?;
                }
            }
            if !progressed {
                return Ok(closure);
            }
        }
    }

    /// Expands the top-level item `id` ahead of the module walk, unless that is
    /// already done. `Err` means the item is already being expanded and needs
    /// what its own expansion is making ready, which is reported at `call_span`.
    pub(super) fn ensure_expanded(
        &mut self,
        id: ItemId,
        call_span: Option<&Span>,
    ) -> Result<bool, ()> {
        let Some(indexed) = self.closure.items.get(&id) else {
            return Ok(false);
        };
        if indexed.expanded {
            return Ok(false);
        }
        let module = indexed.module;
        // An item that makes names is only in a closure because names are
        // matched loosely, so a cycle through one is recorded, not reported.
        let report = indexed.generates;
        let node = StageNode::Item(id);
        // A `const` waiting for its module's library gets its value there.
        if self.constants_collected.contains(&id) && self.stage_stack.contains(&node) {
            return Ok(false);
        }
        let in_progress = match call_span {
            Some(span) if !report && self.soft_stage == 0 => self.cycle_at(&node, span),
            _ => self.record_cycle(&node),
        };
        if in_progress {
            return if call_span.is_some() && !report && self.soft_stage == 0 {
                Err(())
            } else {
                Ok(false)
            };
        }
        let Some(item) = self.closure.group_of(id).first().cloned() else {
            return Ok(false);
        };
        self.stage_stack.push(node);
        let saved = self.save_state();
        let expanded = self.expand_unit(module, item, true);
        self.restore_state(saved);
        self.stage_stack.pop();
        self.finish_unit(id, expanded, true);
        Ok(true)
    }

    /// Expands one top-level item. With `for_compile_time`, compile-time
    /// helpers and macro bodies are expanded too, since the interpreter
    /// evaluates them; the output keeps a macro declaration as written.
    pub(super) fn expand_unit(
        &mut self,
        module: ModuleId,
        mut item: Item,
        for_compile_time: bool,
    ) -> Expanded {
        if for_compile_time {
            if let Item::Binding(binding) = &item
                && binding_is_compile_time_helper(binding)
            {
                self.compile_time_depth += 1;
                self.expand_block_item_contents(module, &mut item, 0);
                self.compile_time_depth -= 1;
                let both = Rc::new(vec![item]);
                return Expanded {
                    output: both.clone(),
                    group: both,
                };
            }
            if let Item::MacroDeclaration(declaration) = &item {
                let key = self.macro_by_item.get(&declaration.syntax.id).cloned();
                let value = key.as_ref().and_then(|key| {
                    self.definitions
                        .get(key)
                        .and_then(|definition| definition.declaration.value.clone())
                });
                if let (Some(key), Some(value)) = (key, value) {
                    self.compile_time_depth += 1;
                    let value = self.expand_expression(module, value, 0);
                    self.compile_time_depth -= 1;
                    if let Some(definition) = self.definitions.get_mut(&key) {
                        definition.declaration.value = Some(value.clone());
                        if matches!(definition.kind, MacroKind::User(_)) {
                            definition.kind = MacroKind::User(value);
                        }
                        let group =
                            Rc::new(vec![Item::MacroDeclaration(definition.declaration.clone())]);
                        return Expanded {
                            output: Rc::new(vec![item]),
                            group,
                        };
                    }
                }
                let both = Rc::new(vec![item]);
                return Expanded {
                    output: both.clone(),
                    group: both,
                };
            }
        }
        self.expand_item(module, &mut item, 0);
        let output = match self.emitted_items.take() {
            Some(generated) => self.expand_generated_items(module, generated, 1),
            None => vec![item],
        };
        let output = Rc::new(output);
        Expanded {
            group: output.clone(),
            output,
        }
    }

    /// The items a module-walk step puts in place of `item`, reusing an earlier
    /// expansion of it.
    pub(super) fn expand_in_walk(&mut self, module: ModuleId, item: Item) -> Rc<Vec<Item>> {
        let id = item.syntax().id;
        if let Some(done) = self.item_expansions.remove(&id) {
            return done;
        }
        let tracked = self.closure.items.contains_key(&id);
        if tracked {
            self.stage_stack.push(StageNode::Item(id));
            // An implementation is found by what it names, so keep it
            // readable while its own expansion runs.
            if self.closure.items[&id].kind == ItemKind::Impl {
                self.closure.keep_written(id, &item);
            }
        }
        let expanded = self.expand_unit(module, item, false);
        if tracked {
            self.stage_stack.pop();
        }
        let output = expanded.output.clone();
        if tracked {
            // Compile-time helpers and macro bodies are only expanded when
            // something needs them, so they are not yet complete.
            let complete = !matches!(expanded.group.first(), Some(Item::MacroDeclaration(_)))
                && !matches!(
                    expanded.group.first(),
                    Some(Item::Binding(binding)) if binding_is_compile_time_helper(binding)
                );
            self.finish_unit_output(id, expanded, complete, false);
            if let Some(Item::ExternBlock(block)) = output.first()
                && block.bindings.len() > 1
            {
                for binding in &block.bindings {
                    let mut single = block.clone();
                    single.bindings = vec![binding.clone()];
                    self.closure.record_expansion(
                        binding.syntax.id,
                        Rc::new(vec![Item::ExternBlock(single)]),
                        true,
                    );
                }
            }
        }
        output
    }

    /// Records the result of expanding `id` and refreshes what depends on it.
    fn finish_unit(&mut self, id: ItemId, expanded: Expanded, complete: bool) {
        self.finish_unit_output(id, expanded, complete, true);
    }

    fn finish_unit_output(
        &mut self,
        id: ItemId,
        expanded: Expanded,
        complete: bool,
        keep_output: bool,
    ) {
        let introduced = self
            .closure
            .record_expansion(id, expanded.group.clone(), complete);
        if introduced {
            self.closure
                .rebuild(&self.use_kinds, &self.imported_modules);
        }
        if keep_output {
            self.item_expansions.insert(id, expanded.output);
        }
    }

    fn node_label(&self, node: &StageNode) -> String {
        match node {
            StageNode::Macro(key) => format!(
                "{} `{}` in {}",
                if key.modifier { "modifier" } else { "macro" },
                key.name,
                self.module_names[key.module.0]
            ),
            StageNode::Item(id) => {
                let indexed = &self.closure.items[id];
                format!(
                    "`{}` in {}",
                    indexed.label, self.module_names[indexed.module.0]
                )
            }
        }
    }

    /// Like [`Self::record_cycle`], and reports the cycle as an error at the
    /// macro invocation `call_span` that closed it: the macro that needs itself,
    /// then one note per link, each at the item it names.
    fn cycle_at(&mut self, node: &StageNode, call_span: &Span) -> bool {
        let Some(start) = self.stage_stack.iter().position(|entry| entry == node) else {
            return false;
        };
        self.record_cycle(node);
        let mut chain = self.stage_stack[start..].to_vec();
        chain.push(node.clone());
        self.report_cycle(chain, call_span);
        if let StageNode::Macro(key) = node {
            self.macros_failed.insert(key.clone());
        }
        true
    }

    /// Reports a chain of nodes that leads back to its first: the macro that
    /// needs itself, then one note per link, each at the node it names.
    fn report_cycle(&mut self, chain: Vec<StageNode>, call_span: &Span) {
        // Each member of a cycle finds it again, so each cycle is reported once.
        let mut members = chain.iter().map(|node| self.node_label(node)).collect::<Vec<_>>();
        members.sort();
        members.dedup();
        if self.reported_cycles.contains(&members) {
            return;
        }
        self.reported_cycles.push(members);
        let macro_name = || {
            chain
                .iter()
                .find_map(|entry| match entry {
                    StageNode::Macro(key) => Some(key.name.clone()),
                    StageNode::Item(_) => None,
                })
                .unwrap_or_default()
        };
        // A chain that closes on a macro is that macro's; otherwise a `const`
        // being made ready is what needs itself.
        let message = match (chain.first(), self.constants_readying.last()) {
            (Some(StageNode::Item(_)), Some(constant)) => {
                format!("constant `{constant}` is needed to compute its own value")
            }
            _ => {
                let name = macro_name();
                format!("macro `{name}` is needed to expand code that `{name}` itself depends on")
            }
        };
        self.diagnostics.push(Diagnostic::new(call_span.clone(), message));
        for link in chain.windows(2) {
            self.diagnostics.push(Diagnostic::new(
                self.node_span(&link[1]),
                format!(
                    "note: {} is needed by {}",
                    self.node_label(&link[1]),
                    self.node_label(&link[0])
                ),
            ));
        }
    }

    /// Reports the cycle that closes when `via` calls the macro `used`, which
    /// is already being made ready.
    fn cycle_through(&mut self, via: StageNode, used: &MacroKey, call_span: &Span, report: bool) {
        let node = StageNode::Macro(used.clone());
        let Some(start) = self.stage_stack.iter().position(|entry| entry == &node) else {
            return;
        };
        let mut chain = self.stage_stack[start..].to_vec();
        chain.push(via);
        chain.push(node);
        let labels = chain
            .iter()
            .map(|entry| self.node_label(entry))
            .collect::<Vec<_>>();
        if !self.cycles.contains(&labels) {
            self.cycles.push(labels);
        }
        if report {
            self.report_cycle(chain, call_span);
            self.macros_failed.insert(used.clone());
        }
    }

    fn node_span(&self, node: &StageNode) -> Span {
        match node {
            StageNode::Macro(key) => self
                .definitions
                .get(key)
                .map(|definition| definition.declaration.syntax.span.clone())
                .unwrap_or(Span::Compiler),
            StageNode::Item(id) => self.closure.items[id].span.clone(),
        }
    }

    /// When `node` is already in progress, records the chain from it back to
    /// itself. Returns whether it was.
    fn record_cycle(&mut self, node: &StageNode) -> bool {
        let Some(start) = self.stage_stack.iter().position(|entry| entry == node) else {
            return false;
        };
        let mut chain = self.stage_stack[start..]
            .iter()
            .map(|entry| self.node_label(entry))
            .collect::<Vec<_>>();
        chain.push(self.node_label(node));
        if !self.cycles.contains(&chain) {
            self.cycles.push(chain);
        }
        true
    }

    /// `binding` with its macros expanded. Expanding a function the first time
    /// it is called keeps the interpreter's tables cheap to maintain. A
    /// function outside the running macro's closure is expanded here too, so
    /// expansion still works, but it is recorded as a closure miss: the scan
    /// should have found it.
    pub(super) fn expanded_binding(&mut self, binding: Rc<Binding>) -> Rc<Binding> {
        self.check_closure_member(binding.syntax.id);
        // Only functions: a `const` expands to its folded value, which names
        // intrinsics relative to its own hygiene rather than to the module the
        // interpreter evaluates it in.
        if binding.kind != BindingKind::Def {
            return binding;
        }
        if let Some(latest) = self.latest_bindings.get(&binding.syntax.id) {
            return latest.clone();
        }
        let Some(unit) = self.closure.unit_of(binding.syntax.id) else {
            return binding;
        };
        let _ = self.ensure_expanded(unit, None);
        let id = binding.syntax.id;
        let complete = self
            .closure
            .items
            .get(&unit)
            .is_some_and(|indexed| indexed.expanded);
        let found = self
            .closure
            .group_of(unit)
            .iter()
            .find_map(|item| match item {
                Item::Binding(found) if found.syntax.id == id => Some(Rc::new(found.clone())),
                _ => None,
            });
        match found {
            Some(found) if complete => {
                self.latest_bindings.insert(id, found.clone());
                found
            }
            _ => binding,
        }
    }
}

impl MacroExpander {
    /// Records a closure miss when compile-time code reaches the declaration
    /// `inner` but the closure of the running macro does not hold its item.
    fn check_closure_member(&mut self, inner: SyntaxId) {
        let Some(running) = self.running_macros.last() else {
            return;
        };
        let Some(closure) = self.macro_closures.get(running) else {
            return;
        };
        let Some(unit) = self.closure.unit_of(inner) else {
            return;
        };
        if closure.items.contains(&unit) {
            return;
        }
        let name = self
            .macro_by_item
            .get(running)
            .map(|key| key.name.clone())
            .unwrap_or_default();
        let item = self.node_label(&StageNode::Item(unit));
        let miss = (name, item);
        if !self.closure_misses.contains(&miss) {
            self.closure_misses.push(miss);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::ProgramLoader;
    use std::path::PathBuf;

    /// The order macros became ready in, expanding `source` from a scratch
    /// directory next to the standard library.
    fn ready_order(source: &str) -> Vec<String> {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
        let source = format!("use std.syntax.(parse_quote, Expr, Item, Sequence)\n{source}");
        let program = ProgramLoader::new()
            .with_standard_library_root(root.join("stdlib"))
            .load_source(&source, &root)
            .expect("source should load");
        let (_, analysis) = super::super::expand_program(program).expect("source should expand");
        analysis.macro_ready_order
    }

    #[test]
    fn a_macro_is_ready_after_the_macros_its_closure_calls() {
        let order = ready_order(concat!(
            "macro first = move value: Expr => helper value\n",
            "def helper = move value: Expr => Expr :: second value\n",
            "macro second: Expr -> Expr = value => { let copy = Clone.clone value; parse_quote { $copy } }\n",
            "let a = first 1\n",
        ));
        let position = |name: &str| order.iter().position(|ready| ready == name);
        let (first, second) = (position("first"), position("second"));
        assert!(first.is_some() && second.is_some(), "{order:?}");
        assert!(second < first, "{order:?}");
    }

    /// The recorded cycles of expanding `source`.
    fn cycles(source: &str) -> Vec<Vec<String>> {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
        let source = format!("use std.syntax.(parse_quote, Expr, Item, Sequence)\n{source}");
        let program = ProgramLoader::new()
            .with_standard_library_root(root.join("stdlib"))
            .load_source(&source, &root)
            .expect("source should load");
        // The program is invalid, since nothing but `make` defines `Made`, but
        // expansion still records what it found.
        let (_, analysis, _) = super::super::expand_program_recovering(program, true)
            .expect("expansion should finish");
        analysis.cycles
    }

    #[test]
    fn a_cycle_through_a_generated_item_is_recorded_but_not_an_error() {
        // `helper` names the type `Made`, which only `make` defines, and the
        // call to `make` contains a call to `again`. Whether `again` really
        // needs `Made` cannot be told from names alone, so it expands.
        let cycles = cycles(concat!(
            "macro make: Expr -> Sequence<Item> = value: Expr => parse_quote {\n",
            "    type Made wrap I32\n",
            "    let used = $value\n",
            "}\n",
            "make (again 1)\n",
            "def helper = value: Expr => Expr :: { let probe = Made 1; value }\n",
            "macro again = value: Expr => helper value\n",
        ));
        assert!(
            cycles
                .iter()
                .any(|chain| chain.iter().any(|link| link.contains("macro `again`"))),
            "{cycles:?}"
        );
    }

    /// The closure misses of expanding `source`.
    fn closure_misses(source: &str) -> Vec<(String, String)> {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
        let source = format!("use std.syntax.(parse_quote, Expr, Item, Sequence)\n{source}");
        let program = ProgramLoader::new()
            .with_standard_library_root(root.join("stdlib"))
            .load_source(&source, &root)
            .expect("source should load");
        let (_, analysis) = super::super::expand_program(program).expect("source should expand");
        analysis.closure_misses
    }

    #[test]
    fn companion_functions_that_compile_time_code_calls_are_in_the_closure() {
        let misses = closure_misses(concat!(
            "type Box wrap I32\n",
            "companion Box {\n",
            "    pub def doubled = (b: Box) => b\n",
            "    pub def tripled = (b: Box) => b\n",
            "}\n",
            "def helper = move value: Expr => Expr :: {\n",
            "    let piped = Box 1 |> doubled\n",
            "    let named = Box.tripled piped\n",
            "    value\n",
            "}\n",
            "macro m = move value: Expr => helper value\n",
            "let a = m 1\n",
        ));
        assert!(misses.is_empty(), "{misses:?}");
    }

    #[test]
    fn template_macros_are_never_made_ready() {
        let order = ready_order(concat!(
            "macro wrap: Expr -> Expr = value => parse_quote { ($value) }\n",
            "let a = wrap 1\n",
        ));
        assert!(!order.iter().any(|ready| ready == "wrap"), "{order:?}");
    }
}

/// Feeds `item`'s text, without trivia, to `hasher`.
fn hash_item_text(hasher: &mut impl std::hash::Hasher, item: &Item) {
    use std::hash::Hash;
    for token in item.syntax().tokens() {
        if !token.kind.is_trivia() {
            token.text.hash(hasher);
        }
    }
}
