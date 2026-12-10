//! LLVM emitter over the read-only lowered program view.

mod conversions;
mod coroutines;
mod dictionaries;
mod dynamic;
mod reactive;
mod rows;
mod structural;

use crate::lower::internal_invariant;
use std::{cell::RefCell, collections::HashMap, rc::Rc};

use inkwell::{
    AddressSpace,
    basic_block::BasicBlock,
    module::{Linkage, Module as LlvmModule},
    targets::TargetMachine,
    types::BasicTypeEnum,
    values::{
        AnyValue, AnyValueEnum, BasicMetadataValueEnum, BasicValueEnum, FunctionValue, GlobalValue,
        PointerValue,
    },
};

use crate::specialization::ArtifactOrdinal;
use crate::{
    BlockId, CheckedMutation, CheckedResource, CheckedType, DropGlueBody, DropGluePlan,
    EmissionView, ExpressionId, FunctionInstanceId, GcFinalizerPlan, InitializerId,
    IntrinsicFunction, LoweredArgumentPassMode, LoweredArtifactPlan, LoweredBindingSite,
    LoweredBoundTarget, LoweredCallArgument, LoweredCallEnvironment, LoweredCallId,
    LoweredCallStep, LoweredCallableAdapter, LoweredCallableTarget, LoweredCallableValueId,
    LoweredClosureEnvironment, LoweredEntryResourceKind, LoweredExpressionKind,
    LoweredInstanceCapture, LoweredItemKind, LoweredPatternKind, LoweredProviderStorage,
    LoweredReactiveOperationKind, LoweredResourceProviderId, LoweredScopeExit, ModuleId,
    OwnedStorage, PatternId, PlannedArtifact, RuntimeRequirement, SymbolId,
};

use super::abi::flattened_parameter_types;

/// Spreads at least this long build their product in memory rather than one
/// element at a time.
const MEMORY_SPREAD_LENGTH: usize = 16;
use super::{
    Backend, CodeGenerationResult, Diagnostic, EmissionUnit, LayoutContext, compiler_diagnostic,
    ir::value_as_basic,
};
use crate::lower::EmissionOwner;

#[derive(Default, Clone)]
struct FunctionEnvironment<'context> {
    locals: HashMap<SymbolId, AnyValueEnum<'context>>,
    binding_cells: HashMap<SymbolId, PointerValue<'context>>,
    parameter_pointers: HashMap<SymbolId, PointerValue<'context>>,
    /// A whole binding whose mutable product fields arrive at separate addresses.
    split_parameter_pointers: HashMap<SymbolId, Vec<PointerValue<'context>>>,
    split_call_writebacks: Vec<(SymbolId, PointerValue<'context>, CheckedType)>,
    /// An `i1` flag per `mut` parameter the body moves out of. The parameter
    /// points at caller storage with no binding cell, so the flag records
    /// whether that storage still owns a value. Each flag is allocated and set
    /// in the entry block, so local-state snapshots share one map.
    parameter_live: Rc<RefCell<HashMap<SymbolId, PointerValue<'context>>>>,
    closure_environment: Option<PointerValue<'context>>,
    /// The resource value each active provider supplies, keyed by the
    /// provider a `LoweredResourceUse` names. The emitter never selects a
    /// provider by type; lowering already recorded the selection.
    resources: HashMap<LoweredResourceProviderId, BoundResource<'context>>,
    reactive_scopes: Vec<PointerValue<'context>>,
    task_scopes: Vec<PointerValue<'context>>,
    loops: Vec<LoopContext<'context>>,
    /// The owned bindings currently in scope, keyed by
    /// symbol. `owned_order` preserves binding registration order;
    /// scope exits drop in reverse from a mark.
    owned: HashMap<SymbolId, OwnedValue<'context>>,
    owned_order: Vec<SymbolId>,
    returned: bool,
    coroutine: Option<coroutines::CoroutineContext<'context>>,
}

/// One registered owned binding. A `Value` owns its SSA local with an `i1` live
/// flag; a `Cell` owns its binding cell and is dropped conditionally on the
/// cell state. `glue` is the drop glue the owner's `OwnedBinding` use record
/// names.
#[derive(Clone)]
struct OwnedValue<'context> {
    storage: OwnedStorage,
    glue: ArtifactOrdinal,
    value: Option<AnyValueEnum<'context>>,
    live: Option<PointerValue<'context>>,
}

impl<'context> FunctionEnvironment<'context> {
    /// Match arms and logical operands restore the caller's local bindings,
    /// including the owned-binding registration order.
    fn restore_local_state(&mut self, snapshot: &Self) {
        self.locals = snapshot.locals.clone();
        self.binding_cells = snapshot.binding_cells.clone();
        self.parameter_pointers = snapshot.parameter_pointers.clone();
        self.split_parameter_pointers = snapshot.split_parameter_pointers.clone();
        self.owned = snapshot.owned.clone();
        self.owned_order = snapshot.owned_order.clone();
    }
}

/// How a drop position obtains the value it drops.
enum DropSource<'context> {
    /// The value is already evaluated.
    Value(BasicValueEnum<'context>),
    /// Load from the target place pointer.
    Place(PointerValue<'context>),
    /// Load from a mutation temporary.
    Temporary(PointerValue<'context>),
    /// Test the cell state, load the
    /// value, expand the glue, then clear the state.
    Cell(PointerValue<'context>),
}

/// One provider's bound resource value. Emission resolves `LoweredResourceUse`
/// reads and call `resource_bindings` against these entries.
#[derive(Clone)]
struct BoundResource<'context> {
    resource: CheckedResource,
    value: AnyValueEnum<'context>,
    /// Reads pass through a pointer (`LoweredResourceProvider::indirect`).
    indirect: bool,
}

/// One active loop's context. The emitter
/// `LoopCodegenContext` carries the header, exit, cleanup marks, and the
/// break-value phi inputs.
#[derive(Clone)]
struct LoopContext<'context> {
    depth: usize,
    header: BasicBlock<'context>,
    exit: BasicBlock<'context>,
    /// The owned-binding registration mark at loop entry; `break` and
    /// `continue` drop back to it.
    owned_before: usize,
    /// The reactive-scope depth at loop entry; `break` and `continue`
    /// dispose every scope opened since, before the owned drops.
    reactive_before: usize,
    /// The task-scope depth at loop entry; `break` and `continue` close every
    /// scope opened since, right after the reactive disposal and before the
    /// owned drops.
    tasks_before: usize,
    incoming: Vec<(BasicValueEnum<'context>, BasicBlock<'context>)>,
}

/// The byte each library's entry shims set: 1 while a constant is computed,
/// so integer operators check for overflow and float operations give the
/// same NaNs on every compiler host.
const CONSTANT_SWITCH: &str = "__staple_constant_mode";

pub(super) struct LoweredEmitter<'program, 'context> {
    view: EmissionView<'program>,
    unit: EmissionUnit,
    backend: Backend<'program, 'context>,
    instances: HashMap<FunctionInstanceId, FunctionValue<'context>>,
    artifacts: HashMap<ArtifactOrdinal, Vec<FunctionValue<'context>>>,
    externs: HashMap<SymbolId, FunctionValue<'context>>,
    /// The declared adapter of each extern symbol used as a first-class value.
    /// A capture or name read of an extern value builds this closure instead of
    /// looking up local storage.
    extern_adapters: HashMap<SymbolId, FunctionValue<'context>>,
    /// The declared binding symbol of each function template. A `Stored`
    /// callable value loads its closure from that symbol's storage.
    function_symbols: HashMap<crate::FunctionId, SymbolId>,
    storage: HashMap<SymbolId, GlobalValue<'context>>,
    initialization_states: HashMap<SymbolId, GlobalValue<'context>>,
    signal_metadata: HashMap<SymbolId, GlobalValue<'context>>,
    derived_metadata: HashMap<SymbolId, GlobalValue<'context>>,
    initializers: HashMap<InitializerId, FunctionValue<'context>>,
}

impl<'program, 'context> LoweredEmitter<'program, 'context> {
    pub(super) fn new(
        context: &'context inkwell::context::Context,
        view: EmissionView<'program>,
        target_machine: &TargetMachine,
        unit: &EmissionUnit,
    ) -> Self {
        Self {
            view,
            unit: unit.clone(),
            backend: Backend::new(context, target_machine, LayoutContext::new(view)),
            instances: HashMap::new(),
            artifacts: HashMap::new(),
            externs: HashMap::new(),
            extern_adapters: HashMap::new(),
            function_symbols: HashMap::new(),
            storage: HashMap::new(),
            initialization_states: HashMap::new(),
            signal_metadata: HashMap::new(),
            derived_metadata: HashMap::new(),
            initializers: HashMap::new(),
        }
    }

    /// Strict emission: every body is attempted even after an earlier one
    /// fails, so the returned diagnostic list covers every unsupported body
    ///The module is only verified when no body failed; a module with
    /// failed bodies is never returned.
    pub(super) fn compile(
        mut self,
        target_machine: &TargetMachine,
    ) -> Result<LlvmModule<'context>, Vec<Diagnostic>> {
        self.declare_program(target_machine)
            .map_err(|diagnostic| vec![diagnostic])?;
        let mut diagnostics = Vec::new();
        self.emit_instance_bodies(&mut diagnostics);
        self.emit_artifact_bodies(&mut diagnostics);
        self.emit_initializers(&mut diagnostics);
        if self.unit.emits_main()
            && let Err(diagnostic) = self.emit_main()
        {
            diagnostics.push(diagnostic);
        }
        if let Some(library) = self.unit.library().cloned()
            && let Err(diagnostic) = self.emit_library(&library)
        {
            diagnostics.push(diagnostic);
        }
        if !diagnostics.is_empty() {
            return Err(diagnostics);
        }
        self.backend
            .llvm_module
            .verify()
            .map_err(|message| vec![invalid_module_diagnostic(message)])?;
        let native = self
            .externs
            .values()
            .filter_map(|function| function.get_name().to_str().ok().map(str::to_owned))
            .collect();
        super::aggregates::legalize_large_aggregates(&self.backend.llvm_module, &native);
        self.backend
            .llvm_module
            .verify()
            .map_err(|message| vec![invalid_module_diagnostic(message)])?;
        if !self.unit.is_whole_program() {
            // Every object carries its own internal copies of the instances
            // and artifacts it references; keep only those its definitions
            // reach.
            self.backend
                .llvm_module
                .run_passes(
                    "globaldce",
                    target_machine,
                    inkwell::passes::PassBuilderOptions::create(),
                )
                .map_err(|message| vec![invalid_module_diagnostic(message)])?;
        }
        if let Some(pipeline) = self.unit.optimization().pipeline() {
            self.backend
                .llvm_module
                .run_passes(
                    pipeline,
                    target_machine,
                    inkwell::passes::PassBuilderOptions::create(),
                )
                .map_err(|message| vec![invalid_module_diagnostic(message)])?;
        }
        Ok(self.backend.llvm_module)
    }

    fn declare_program(&mut self, target_machine: &TargetMachine) -> CodeGenerationResult<()> {
        self.backend
            .llvm_module
            .set_triple(&target_machine.get_triple());
        self.backend
            .llvm_module
            .set_data_layout(&target_machine.get_target_data().get_data_layout());

        let requirements = self.view.runtime_requirements();
        if self.unit.includes_runtime() {
            // An executable always needs the collector for its entry harness.
            self.backend.install_gc_runtime()?;
            self.backend.install_io_runtime()?;
            if requirements.contains(RuntimeRequirement::FileSystem) {
                self.backend.install_fs_runtime()?;
            }
            if requirements.contains(RuntimeRequirement::ReactiveRuntime) {
                self.backend.install_reactive_runtime()?;
            }
            if requirements.contains(RuntimeRequirement::CoroutineRuntime) {
                self.backend.install_coroutine_runtime()?;
            }
        } else {
            self.backend.declare_runtime_symbols()?;
            if requirements.contains(RuntimeRequirement::FileSystem) {
                self.backend.declare_fs_runtime()?;
            }
        }
        self.declare_required_runtime_symbols()?;

        self.declare_externs()?;
        for (id, function) in self.view.functions() {
            if let Some(symbol) = function.binding_symbol {
                self.function_symbols.entry(id).or_insert(symbol);
            }
        }
        self.declare_instances()?;
        self.declare_artifacts()?;
        self.declare_storage()?;
        self.declare_initializers()?;
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn instance_body_ir(
        mut self,
        target_machine: &TargetMachine,
        id: FunctionInstanceId,
    ) -> CodeGenerationResult<String> {
        self.declare_program(target_machine)?;
        self.emit_instance_body(id)?;
        let function = self.instances.get(&id).expect("declared test instance");
        if !function.verify(false) {
            return Err(internal_invariant(
                staple_syntax::Span::Compiler,
                "test instance failed LLVM verification",
            ));
        }
        Ok(function.print_to_string().to_string())
    }

    #[cfg(test)]
    pub(super) fn declared_catalog_types(
        mut self,
        target_machine: &TargetMachine,
    ) -> CodeGenerationResult<HashMap<String, (String, bool)>> {
        self.declare_program(target_machine)?;
        let mut names = Vec::new();
        for function in self
            .instances
            .values()
            .chain(self.artifacts.values().flatten())
        {
            let name = function.get_name().to_str().map_err(|_| {
                internal_invariant(staple_syntax::Span::Compiler, "planned names are UTF-8")
            })?;
            names.push(name.to_owned());
        }
        for function in self.initializers.values() {
            let name = function.get_name().to_str().map_err(|_| {
                internal_invariant(staple_syntax::Span::Compiler, "initializer names are UTF-8")
            })?;
            names.push(name.to_owned());
        }
        // Emission legalizes large aggregates after the bodies are written,
        // which packs long runs of identical parameters and large values behind
        // pointers. Apply the same pass to the declarations so the catalog
        // reports the signatures the emitted module ends up with. The pass may
        // replace a function, so look each one up again by name.
        let native = self
            .externs
            .values()
            .filter_map(|function| function.get_name().to_str().ok().map(str::to_owned))
            .collect();
        super::aggregates::legalize_large_aggregates(&self.backend.llvm_module, &native);
        let mut types = HashMap::new();
        for name in names {
            let function = self
                .backend
                .llvm_module
                .get_function(&name)
                .ok_or_else(|| {
                    internal_invariant(
                        staple_syntax::Span::Compiler,
                        "a catalog declaration survives legalization",
                    )
                })?;
            types.insert(
                name,
                (
                    function.get_type().print_to_string().to_string(),
                    function.get_linkage() == Linkage::Internal,
                ),
            );
        }
        Ok(types)
    }

    fn declare_instances(&mut self) -> CodeGenerationResult<()> {
        // Linkage is the recorded lowering fact: an instance of a template
        // whose signature has a type parameter is declared with `Internal`
        // linkage, and an instance of a non-generic template keeps the default
        // (external) linkage. Names always come from the catalog.
        for (id, instance) in self.view.instances() {
            let Some(signature) = self.view.instance_signature(id) else {
                continue;
            };
            if self
                .view
                .function(instance.template)
                .is_some_and(|template| template.class.coroutine_body)
            {
                continue;
            }
            let name = self.view.planned_name(id).ok_or_else(|| {
                Diagnostic::new(
                    instance.origin.span.clone(),
                    "missing planned instance name",
                )
            })?;
            let runtime = self.view.instance_runtime_parameters(id).ok_or_else(|| {
                Diagnostic::new(instance.origin.span.clone(), "missing instance key")
            })?;
            let function_type = if !self.view.instance_is_dynamic(id) {
                self.backend.compile_closure_function_type(signature)?
            } else {
                self.backend
                    .compile_dynamic_function_type_with_dictionaries(
                        signature,
                        runtime.len(),
                        self.view
                            .instance_dictionary_bounds(id)
                            .map_or(0, <[_]>::len),
                    )?
            };
            let linkage = if self.unit.is_whole_program() {
                instance.requires_internal_linkage
            } else {
                !self.view.instance_exported(id)
            }
            .then_some(Linkage::Internal);
            let function = self
                .backend
                .llvm_module
                .add_function(name, function_type, linkage);
            self.instances.insert(id, function);
        }
        Ok(())
    }

    /// Whether the unit being emitted owns the module's package.
    fn owns_module(&self, module: Option<ModuleId>) -> bool {
        self.unit
            .owns(module.and_then(|module| self.view.module_package(module)))
    }

    /// The linkage of a generated artifact that is external in a
    /// single-module build. Ordinal names are private to an object, so a unit
    /// keeps its copy internal.
    fn artifact_linkage(&self) -> Option<Linkage> {
        (!self.unit.is_whole_program()).then_some(Linkage::Internal)
    }

    fn declare_required_runtime_symbols(&mut self) -> CodeGenerationResult<()> {
        let requirements = self.view.runtime_requirements();
        let pointer = self.backend.context.ptr_type(AddressSpace::default());
        if requirements.contains(RuntimeRequirement::Utf8Validator) {
            self.backend.build_utf8_validator()?;
        }
        if requirements.contains(RuntimeRequirement::CStringFree) {
            self.backend.declare_named_function(
                "free",
                self.backend
                    .context
                    .void_type()
                    .fn_type(&[pointer.into()], false),
            );
        }
        if requirements.contains(RuntimeRequirement::LiteralComparison) {
            self.backend.declare_named_function(
                "memcmp",
                self.backend.context.i32_type().fn_type(
                    &[
                        pointer.into(),
                        pointer.into(),
                        self.backend.size_type.into(),
                    ],
                    false,
                ),
            );
        }
        if requirements.contains(RuntimeRequirement::NumericParse) {
            self.backend.declare_numeric_parsers();
        }
        if requirements.contains(RuntimeRequirement::NumericToString) {
            self.backend.declare_named_function(
                "snprintf",
                self.backend.context.i32_type().fn_type(
                    &[
                        pointer.into(),
                        self.backend.size_type.into(),
                        pointer.into(),
                    ],
                    true,
                ),
            );
        }
        if requirements.contains(RuntimeRequirement::CStringLength) {
            self.backend.declare_named_function(
                "strlen",
                self.backend.size_type.fn_type(&[pointer.into()], false),
            );
        }

        Ok(())
    }

    fn declare_externs(&mut self) -> CodeGenerationResult<()> {
        for (id, symbol) in self.view.symbols() {
            if !symbol.external || symbol.intrinsic.is_some() {
                continue;
            }
            let CheckedType::Function(signature) = &symbol.value_type else {
                // A generic foreign declaration is instantiated by each call.
                // Emit one trapping stub under the symbol's name; call sites
                // cast it to their instantiated signature until the real host
                // implementation replaces it.
                if matches!(symbol.value_type, CheckedType::Forall(_)) {
                    let function_type = self.backend.context.void_type().fn_type(&[], false);
                    let name = symbol.name.clone();
                    let function = self.backend.llvm_module.add_function(
                        &name,
                        function_type,
                        Some(Linkage::Internal),
                    );
                    let entry = self.backend.context.append_basic_block(function, "trap");
                    self.backend.builder.position_at_end(entry);
                    self.backend.build_trap(symbol.origin.span.clone())?;
                    self.backend
                        .builder
                        .build_unreachable()
                        .map_err(compiler_diagnostic)?;
                    continue;
                }
                return Err(Diagnostic::new(
                    symbol.origin.span.clone(),
                    "external bindings must have a function type",
                ));
            };
            let llvm_type = self.backend.compile_native_function_type(signature)?;
            let name = symbol.name.clone();
            let function = match self.backend.llvm_module.get_function(&name) {
                Some(existing) if existing.get_type() == llvm_type => existing,
                Some(_) => {
                    return Err(Diagnostic::new(
                        symbol.origin.span.clone(),
                        format!(
                            "extern `{}` was already declared with a different type",
                            symbol.name
                        ),
                    ));
                }
                None => self
                    .backend
                    .llvm_module
                    .add_function(&name, llvm_type, None),
            };
            self.externs.insert(id, function);
        }
        Ok(())
    }

    fn declare_artifacts(&mut self) -> CodeGenerationResult<()> {
        // Linkage rule per family: constructor adapters, extern adapters,
        // runners, and the coroutine `resume`/`cleanup` pair are `Internal`;
        // structural methods and GC finalizers keep the default (external)
        // linkage in a single-module build and are `Internal` in a unit; drop
        // glue emits no function. Coroutine pair names come from
        // the catalog, where `planned_names_with` collision-checks them with
        // every other planned name. The remaining names are the artifact's
        // planned name.
        let pointer = self.backend.context.ptr_type(AddressSpace::default());
        for (_, artifact) in self.view.artifacts() {
            let plan = artifact.plan.as_ref().ok_or_else(|| {
                Diagnostic::new(artifact.origin.span.clone(), "missing artifact plan")
            })?;
            let name = self
                .view
                .planned_artifact_name(artifact.ordinal)
                .ok_or_else(|| {
                    Diagnostic::new(
                        artifact.origin.span.clone(),
                        "missing planned artifact name",
                    )
                })?;
            let functions = match plan {
                LoweredArtifactPlan::ConstructorAdapter(plan) => {
                    let ty = if plan.scheme.is_none() && plan.runtime_parameters().is_empty() {
                        self.backend
                            .compile_closure_function_type(&plan.callable_type)?
                    } else {
                        self.backend
                            .compile_dynamic_function_type_with_dictionaries(
                                &plan.callable_type,
                                if plan.scheme.is_some() {
                                    plan.runtime_parameters().len()
                                } else {
                                    0
                                },
                                plan.scheme
                                    .as_ref()
                                    .map_or(0, |scheme| self.view.scheme_dictionary_count(scheme)),
                            )?
                    };
                    vec![
                        self.backend
                            .llvm_module
                            .add_function(name, ty, Some(Linkage::Internal)),
                    ]
                }
                LoweredArtifactPlan::StructuralMethod(plan) => {
                    let ty = self
                        .backend
                        .compile_closure_function_type(&plan.callable_type)?;
                    vec![
                        self.backend
                            .llvm_module
                            .add_function(name, ty, self.artifact_linkage()),
                    ]
                }
                LoweredArtifactPlan::TraitDictionary(plan) => {
                    let count = plan.layout.environment + 2 * plan.methods.len();
                    let global = self.backend.llvm_module.add_global(
                        pointer.array_type(count as u32),
                        None,
                        name,
                    );
                    global.set_linkage(Linkage::Internal);
                    global.set_constant(true);
                    Vec::new()
                }
                LoweredArtifactPlan::TypeDescriptor(plan) => {
                    let ty = self
                        .backend
                        .type_descriptor_type(plan.components.len() as u32);
                    let global = self.backend.llvm_module.add_global(ty, None, name);
                    global.set_linkage(Linkage::Internal);
                    global.set_constant(true);
                    Vec::new()
                }
                LoweredArtifactPlan::DescriptorDrop(_)
                | LoweredArtifactPlan::CompoundDescriptorDrop(_) => {
                    let ty = self
                        .backend
                        .context
                        .void_type()
                        .fn_type(&[pointer.into(), pointer.into()], false);
                    vec![
                        self.backend
                            .llvm_module
                            .add_function(name, ty, Some(Linkage::Internal)),
                    ]
                }
                LoweredArtifactPlan::DynamicStructural(plan) => {
                    use crate::specialization::DynamicStructuralShape as Shape;
                    // (dictionary, result, arguments…): the dynamic ABI.
                    let count = match &plan.shape {
                        Shape::IntoIterProduct | Shape::NextProduct { .. } => 3,
                        Shape::MutateProduct { .. } | Shape::DerefMutateIndex => 5,
                        _ => 4,
                    };
                    let ty = self
                        .backend
                        .context
                        .void_type()
                        .fn_type(&vec![pointer.into(); count], false);
                    vec![
                        self.backend
                            .llvm_module
                            .add_function(name, ty, Some(Linkage::Internal)),
                    ]
                }
                LoweredArtifactPlan::TraitMemberEntry(plan) => {
                    let ty = self
                        .backend
                        .compile_dynamic_function_type_with_dictionaries(
                            &plan.function_type,
                            plan.descriptors,
                            plan.dictionaries,
                        )?;
                    vec![
                        self.backend
                            .llvm_module
                            .add_function(name, ty, Some(Linkage::Internal)),
                    ]
                }
                LoweredArtifactPlan::DescriptorBoundEntry(plan) => {
                    // Only descriptors bound by the environment are omitted.
                    let ty = self
                        .backend
                        .compile_dynamic_function_type_with_dictionaries(
                            &plan.function_type,
                            plan.runtime.len() - plan.bound,
                            plan.dictionary_count - plan.bound_dictionaries,
                        )?;
                    vec![
                        self.backend
                            .llvm_module
                            .add_function(name, ty, Some(Linkage::Internal)),
                    ]
                }
                LoweredArtifactPlan::InstantiationAdapter(plan) => {
                    let ty = match &plan.target {
                        CheckedType::Forall(scheme) => {
                            let CheckedType::Function(target) = scheme.body.as_ref() else {
                                return Err(Diagnostic::new(
                                    artifact.origin.span.clone(),
                                    "scheme adapter target is not a function",
                                ));
                            };
                            self.backend
                                .compile_dynamic_function_type_with_dictionaries(
                                    target,
                                    scheme.type_parameter_ids().len(),
                                    plan.target_dictionaries,
                                )?
                        }
                        CheckedType::Function(target)
                            if crate::contains_type_parameter(&plan.target) =>
                        {
                            self.backend.compile_dynamic_function_type(target, 0)?
                        }
                        CheckedType::Function(target) => {
                            self.backend.compile_closure_function_type(target)?
                        }
                        _ => {
                            return Err(Diagnostic::new(
                                artifact.origin.span.clone(),
                                "instantiation adapter target is not a function",
                            ));
                        }
                    };
                    vec![
                        self.backend
                            .llvm_module
                            .add_function(name, ty, Some(Linkage::Internal)),
                    ]
                }
                LoweredArtifactPlan::ValueConversion(plan) => {
                    let pointer = self.backend.context.ptr_type(AddressSpace::default());
                    // `(destination, source)`, then the value's descriptor
                    // when its layout depends on run-time parameters.
                    let count = if crate::lower::conversion_takes_descriptor(&plan.concrete) {
                        3
                    } else {
                        2
                    };
                    let ty = self
                        .backend
                        .context
                        .void_type()
                        .fn_type(&vec![pointer.into(); count], false);
                    vec![
                        self.backend
                            .llvm_module
                            .add_function(name, ty, Some(Linkage::Internal)),
                    ]
                }
                LoweredArtifactPlan::ReabstractionThunk(plan) => {
                    let ty = match plan.direction {
                        crate::specialization::ReabstractionDirection::ConcreteToDynamic => self
                            .backend
                            .compile_dynamic_function_type(&plan.dynamic, 0)?,
                        crate::specialization::ReabstractionDirection::DynamicToConcrete => {
                            self.backend.compile_closure_function_type(&plan.concrete)?
                        }
                    };
                    vec![
                        self.backend
                            .llvm_module
                            .add_function(name, ty, Some(Linkage::Internal)),
                    ]
                }
                LoweredArtifactPlan::DropGlue(_) => Vec::new(),
                LoweredArtifactPlan::GcFinalizer(_) => {
                    let ty = self
                        .backend
                        .context
                        .void_type()
                        .fn_type(&[pointer.into()], false);
                    vec![
                        self.backend
                            .llvm_module
                            .add_function(name, ty, self.artifact_linkage()),
                    ]
                }
                LoweredArtifactPlan::CoroutineCodes(_) => {
                    let (resume_name, cleanup_name) = self
                        .view
                        .planned_coroutine_pair_names(artifact.ordinal)
                        .ok_or_else(|| {
                            Diagnostic::new(
                                artifact.origin.span.clone(),
                                "missing planned coroutine pair names",
                            )
                        })?;
                    let status = self.backend.context.struct_type(
                        &[self.backend.context.i8_type().into(), pointer.into()],
                        false,
                    );
                    let resume = self.backend.llvm_module.add_function(
                        &resume_name,
                        status.fn_type(&[pointer.into()], false),
                        Some(Linkage::Internal),
                    );
                    let cleanup = self.backend.llvm_module.add_function(
                        &cleanup_name,
                        self.backend
                            .context
                            .void_type()
                            .fn_type(&[pointer.into()], false),
                        Some(Linkage::Internal),
                    );
                    vec![resume, cleanup]
                }
                LoweredArtifactPlan::ReactionRunner(_)
                | LoweredArtifactPlan::UntilRunner(_)
                | LoweredArtifactPlan::DerivedRunner(_) => {
                    let ty = self
                        .backend
                        .context
                        .void_type()
                        .fn_type(&[pointer.into()], false);
                    vec![
                        self.backend
                            .llvm_module
                            .add_function(name, ty, Some(Linkage::Internal)),
                    ]
                }
                LoweredArtifactPlan::ExternAdapter(plan) => {
                    let ty = self
                        .backend
                        .compile_closure_function_type(&plan.callable_type)?;
                    let function =
                        self.backend
                            .llvm_module
                            .add_function(name, ty, Some(Linkage::Internal));
                    self.extern_adapters.insert(plan.symbol, function);
                    vec![function]
                }
            };
            self.artifacts.insert(artifact.ordinal, functions);
        }
        Ok(())
    }

    fn module_prefix(&self, id: ModuleId) -> CodeGenerationResult<&str> {
        self.view
            .module(id)
            .map(|module| module.symbol_prefix.as_str())
            .ok_or_else(|| {
                Diagnostic::new(staple_syntax::Span::Compiler, "missing module metadata")
            })
    }

    /// A global's name: the base when free, else `{base}.global` and then
    /// `{base}.global.{n}`. The suffix counts only collisions on this base
    /// (claimed in symbol order within a module), never a program-wide ID, so
    /// the name is the same however the module is compiled.
    fn unique_global_name(&self, base: String) -> String {
        let taken = |name: &str| {
            self.backend.llvm_module.get_function(name).is_some()
                || self.backend.llvm_module.get_global(name).is_some()
        };
        if !taken(&base) {
            return base;
        }
        let mut name = format!("{base}.global");
        let mut suffix = 0;
        while taken(&name) {
            suffix += 1;
            name = format!("{base}.global.{suffix}");
        }
        name
    }

    /// Declares a module global. A single-module build keeps it internal. A
    /// unit defines its own package's globals with external linkage and
    /// declares the others, which another object defines.
    fn declare_global(
        &self,
        owner: ModuleId,
        llvm_type: BasicTypeEnum<'context>,
        name: &str,
    ) -> GlobalValue<'context> {
        let global = self.backend.llvm_module.add_global(llvm_type, None, name);
        if self.unit.is_whole_program() || self.owns_module(Some(owner)) {
            global.set_initializer(&llvm_type.const_zero());
            if self.unit.is_whole_program() {
                global.set_linkage(Linkage::Internal);
            }
        }
        global
    }

    fn declare_storage(&mut self) -> CodeGenerationResult<()> {
        for (id, symbol) in self.view.symbols() {
            if symbol.owner.is_some()
                || symbol.name.is_empty()
                || (!symbol.has_global && !symbol.requires_initialization_check)
            {
                continue;
            }
            let prefix = self.module_prefix(symbol.module)?;
            let binding_name = symbol.name.clone();
            let base = format!("__staple_m{prefix}.{binding_name}");
            if symbol.requires_initialization_check {
                let name = self.unique_global_name(format!("{base}_state"));
                let state = self.declare_global(
                    symbol.module,
                    self.backend.context.i8_type().into(),
                    &name,
                );
                self.initialization_states.insert(id, state);
            }
            if !symbol.has_global {
                continue;
            }
            let llvm_type = self.backend.compile_type(&symbol.value_type)?;
            let name = self.unique_global_name(base);
            let global = self.declare_global(symbol.module, llvm_type, &name);
            self.storage.insert(id, global);
            if symbol.signal || symbol.derived {
                let suffix = if symbol.signal { "signal" } else { "derived" };
                let name = self.unique_global_name(format!("{name}_{suffix}"));
                let pointer_type = self.backend.context.ptr_type(AddressSpace::default());
                let metadata = self.declare_global(symbol.module, pointer_type.into(), &name);
                if symbol.signal {
                    self.signal_metadata.insert(id, metadata);
                } else {
                    self.derived_metadata.insert(id, metadata);
                }
            }
        }
        Ok(())
    }

    fn declare_initializers(&mut self) -> CodeGenerationResult<()> {
        let function_type = self.backend.context.void_type().fn_type(&[], false);
        for (id, initializer) in self.view.initializers() {
            let name = &initializer.name;
            if self.backend.llvm_module.get_function(name).is_some() {
                return Err(Diagnostic::new(
                    initializer.origin.span.clone(),
                    format!("initializer name `{name}` collides with a function"),
                ));
            }
            // A unit exports its own package's initializers for the entry to
            // call and declares the rest.
            let linkage = self.unit.is_whole_program().then_some(Linkage::Internal);
            let function = self
                .backend
                .llvm_module
                .add_function(name, function_type, linkage);
            self.initializers.insert(id, function);
        }
        Ok(())
    }

    /// Looks up a drop position's exact artifact use and expands its glue inline.
    /// No use means no cleanup is required. Cleanup selection is recorded by
    /// lowering, including conditional cell cleanup and nested glue.
    fn emit_drop_site(
        &self,
        owner: EmissionOwner,
        site: crate::ArtifactUseSite,
        source: DropSource<'context>,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<()> {
        let Some(record) = self
            .view
            .artifact_uses(owner)
            .and_then(|uses| uses.iter().find(|use_| use_.site == site))
        else {
            return Ok(());
        };
        let plan = self.drop_glue_plan(record.artifact, span)?;
        let llvm_type = self.backend.compile_type(&plan.value_type)?;
        match source {
            DropSource::Value(value) => self.emit_drop_glue(value, plan, span),
            DropSource::Place(pointer) => {
                let old = self
                    .backend
                    .builder
                    .build_load(llvm_type, pointer, "assignment.old")
                    .map_err(compiler_diagnostic)?;
                self.emit_drop_glue(old, plan, span)
            }
            DropSource::Temporary(pointer) => {
                let value = self
                    .backend
                    .builder
                    .build_load(llvm_type, pointer, "mutation.temporary.final")
                    .map_err(compiler_diagnostic)?;
                self.emit_drop_glue(value, plan, span)
            }
            DropSource::Cell(cell) => {
                let blocks =
                    self.backend
                        .begin_conditional_cell_drop(cell, llvm_type, span.clone())?;
                self.emit_drop_glue(blocks.value, plan, span)?;
                self.backend.end_conditional_cell_drop(&blocks)
            }
        }
    }

    /// Expand one `DropGlueBody` inline at its site, recursing through each
    /// nested planned glue. No function is emitted.
    fn emit_drop_glue(
        &self,
        value: BasicValueEnum<'context>,
        plan: &DropGluePlan,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<()> {
        match &plan.body {
            DropGlueBody::Unexpanded => Err(Diagnostic::new(
                span.clone(),
                "lowered emitter: drop glue plan was never expanded",
            )),
            DropGlueBody::UserDrop {
                method,
                representation,
            } => {
                let instance = method.instance.ok_or_else(|| {
                    Diagnostic::new(span.clone(), "selected Drop method has no instance")
                })?;
                let function = self.instances.get(&instance).copied().ok_or_else(|| {
                    Diagnostic::new(span.clone(), "Drop method instance is not declared")
                })?;
                let null_environment = self
                    .backend
                    .context
                    .ptr_type(AddressSpace::default())
                    .const_null();
                let pointer = self
                    .backend
                    .entry_builder()
                    .build_alloca(value.get_type(), "drop.borrow")
                    .map_err(compiler_diagnostic)?;
                self.backend
                    .builder
                    .build_store(pointer, value)
                    .map_err(compiler_diagnostic)?;
                self.backend
                    .builder
                    .build_direct_call(
                        function,
                        &[null_environment.into(), pointer.into()],
                        "drop.call",
                    )
                    .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
                if let Some(representation) = representation {
                    let plan = self.planned_drop_glue(representation, span)?;
                    self.emit_drop_glue(value, plan, span)?;
                }
                Ok(())
            }
            DropGlueBody::CoroutineCleanup => {
                let BasicValueEnum::PointerValue(frame) = value else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "coroutine value is not a frame pointer",
                    ));
                };
                self.backend
                    .build_coroutine_frame_cleanup(frame, span.clone())
            }
            DropGlueBody::RuntimeRelease(release) => {
                let BasicValueEnum::PointerValue(record) = value else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "runtime value is not a pointer",
                    ));
                };
                self.backend
                    .build_runtime_release(*release, record, span.clone())
            }
            DropGlueBody::Buffer { element, glue } => {
                let BasicValueEnum::PointerValue(buffer) = value else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "Buffer has an invalid representation",
                    ));
                };
                if let Some(glue) = glue {
                    self.emit_buffer_element_drops(buffer, element, glue, span)?;
                }
                self.backend.build_unique_free(buffer, span.clone())
            }

            DropGlueBody::Product { fields } => {
                let BasicValueEnum::StructValue(product) = value else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "product has an invalid representation",
                    ));
                };
                for field in fields {
                    let element =
                        self.backend
                            .extract_product_element(product, field.index, "drop.field")?;
                    let plan = self.planned_drop_glue(&field.glue, span)?;
                    self.emit_drop_glue(element, plan, span)?;
                }
                Ok(())
            }
            DropGlueBody::Sum { alternatives } => {
                let BasicValueEnum::StructValue(sum_value) = value else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "sum has an invalid representation",
                    ));
                };
                let CheckedType::Sum(sum) = &plan.value_type else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "drop glue sum plan does not name a sum type",
                    ));
                };
                let tag = self
                    .backend
                    .builder
                    .build_extract_value(sum_value, 0, "drop.tag")
                    .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?
                    .into_int_value();
                let function = self
                    .backend
                    .builder
                    .get_insert_block()
                    .and_then(|block| block.get_parent())
                    .ok_or_else(|| {
                        Diagnostic::new(span.clone(), "drop glue is not in a function")
                    })?;
                let merge = self
                    .backend
                    .context
                    .append_basic_block(function, "drop.sum.done");
                let mut cases = Vec::with_capacity(sum.alternatives.len());
                for index in 0..sum.alternatives.len() {
                    cases.push((
                        self.backend
                            .context
                            .i32_type()
                            .const_int(index as u64, false),
                        self.backend
                            .context
                            .append_basic_block(function, "drop.sum.case"),
                    ));
                }
                self.backend
                    .builder
                    .build_switch(tag, merge, &cases)
                    .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
                for (index, (_, case)) in cases.iter().enumerate() {
                    self.backend.builder.position_at_end(*case);
                    if let Some(dropped) = alternatives.iter().find(|entry| entry.index == index) {
                        let payload = self.backend.extract_sum_alternative(
                            sum_value,
                            sum,
                            index,
                            span.clone(),
                        )?;
                        let plan = self.planned_drop_glue(&dropped.glue, span)?;
                        self.emit_drop_glue(payload, plan, span)?;
                    }
                    self.backend
                        .builder
                        .build_unconditional_branch(merge)
                        .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
                }
                self.backend.builder.position_at_end(merge);
                Ok(())
            }
            DropGlueBody::Wrapper { representation } => {
                let plan = self.planned_drop_glue(representation, span)?;
                self.emit_drop_glue(value, plan, span)
            }
        }
    }

    /// The expanded drop-glue plan of one planned artifact ordinal.
    fn drop_glue_plan(
        &self,
        ordinal: ArtifactOrdinal,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<&'program DropGluePlan> {
        let artifact = self
            .view
            .artifact(ordinal)
            .ok_or_else(|| Diagnostic::new(span.clone(), "missing drop glue artifact"))?;
        match &artifact.plan {
            Some(LoweredArtifactPlan::DropGlue(plan)) => Ok(plan),
            _ => Err(Diagnostic::new(
                span.clone(),
                "drop site artifact is not a drop glue plan",
            )),
        }
    }

    /// The expanded drop-glue plan of one planned artifact callee.
    fn planned_drop_glue(
        &self,
        planned: &PlannedArtifact,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<&'program DropGluePlan> {
        let ordinal = planned.artifact.ok_or_else(|| {
            Diagnostic::new(span.clone(), "nested drop glue has no artifact ordinal")
        })?;
        self.drop_glue_plan(ordinal, span)
    }

    /// One instance body, or `Ok<()>` when the instance declares nothing
    /// emittable (no materialized body, no declaration, or no root block).
    fn emit_instance_body(&mut self, id: FunctionInstanceId) -> CodeGenerationResult<()> {
        let Some(body) = self
            .view
            .instance(id)
            .and_then(|record| record.body.as_ref())
        else {
            return Ok(());
        };
        let Some(function) = self.instances.get(&id).copied() else {
            return Ok(());
        };
        let Some(root) = body.root else {
            return Ok(());
        };
        if self.view.instance_is_dynamic(id) {
            return self.emit_dynamic_instance_body(id, function, body, root);
        }
        let entry = self.backend.context.append_basic_block(function, "entry");
        self.backend.builder.position_at_end(entry);
        let mut environment = FunctionEnvironment::default();
        self.bind_parameters(id, function, &mut environment)?;
        let owner = EmissionOwner::Instance(id);
        let value = self.emit_instance_root(owner, body, root, &mut environment)?;
        if !environment.returned {
            let result = value_as_basic(value).ok_or_else(|| {
                Diagnostic::new(
                    body.origin.span.clone(),
                    "function result is not a first-class value",
                )
            })?;
            // After the body expression's own scope drops, drop every remaining
            // owned binding (the parameters) before returning.
            self.drop_all_owned(&environment, &body.origin.span)?;
            self.backend
                .builder
                .build_return(Some(&result))
                .map_err(compiler_diagnostic)?;
        }
        Ok(())
    }

    fn emit_instance_root(
        &mut self,
        owner: EmissionOwner,
        body: &crate::LoweredInstanceBody,
        root: BlockId,
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let mut value = self.emit_block(owner, root, environment)?;
        // Apply the body expression's header after its block. Moved symbols
        // release on every path, including divergent paths.
        if !environment.returned
            && let Some(coercion) = &body.body_coercion
        {
            let Some(plan) = &body.body_coercion_plan else {
                return Err(Diagnostic::new(
                    body.origin.span.clone(),
                    "lowered emitter: coercion",
                ));
            };
            value = self.emit_coercion(
                value,
                &coercion.source,
                &coercion.target,
                plan,
                &body.origin.span,
            )?;
        }
        for symbol in &body.body_moved_symbols {
            if let Some(record) = environment.owned.get(symbol)
                && let Some(live) = record.live
            {
                self.backend
                    .builder
                    .build_store(live, self.backend.context.bool_type().const_zero())
                    .map_err(compiler_diagnostic)?;
            }
            self.clear_parameter_live(environment, *symbol)?;
            self.store_local_initialization_state(
                owner,
                environment,
                *symbol,
                0,
                &body.origin.span,
            )?;
        }
        Ok(value)
    }

    /// Strict: attempt every instance body, collecting one diagnostic per
    /// failure.
    fn emit_instance_bodies(&mut self, diagnostics: &mut Vec<Diagnostic>) {
        for (id, _) in self.view.instances() {
            // An exported function of another unit's package is only declared.
            if self.view.instance_exported(id) && !self.owns_module(self.view.instance_module(id)) {
                continue;
            }
            if let Err(diagnostic) = self.emit_instance_body(id) {
                diagnostics.push(diagnostic);
            }
        }
    }

    fn bind_parameters(
        &mut self,
        instance: FunctionInstanceId,
        function: FunctionValue<'context>,
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<()> {
        let body = self
            .view
            .instance(instance)
            .and_then(|record| record.body.as_ref())
            .ok_or_else(|| {
                internal_invariant(staple_syntax::Span::Compiler, "emitted instance has a body")
            })?;
        let parameters = function.get_params();
        let environment_pointer = parameters
            .first()
            .copied()
            .ok_or_else(|| {
                Diagnostic::new(body.origin.span.clone(), "missing closure environment")
            })?
            .into_pointer_value();
        environment.closure_environment = Some(environment_pointer);

        // Bind the concrete effect-row resources from the body's
        // `function_providers`, in row order, keeping each provider's
        // indirect/borrowed fact. Emission resolves `LoweredResourceUse` reads
        // and call `resource_bindings` against these entries.
        let resource_count = body.signature.effects.resources.len();
        if body.function_providers.len() != resource_count {
            return Err(Diagnostic::new(
                body.origin.span.clone(),
                "lowered emitter: function resource providers disagree with the effect row",
            ));
        }
        for (position, provider_id) in body.function_providers.iter().enumerate() {
            let provider = self
                .view
                .resource_provider(EmissionOwner::Instance(instance), *provider_id)
                .ok_or_else(|| {
                    Diagnostic::new(
                        body.origin.span.clone(),
                        "missing function resource provider",
                    )
                })?;
            let value = parameters.get(1 + position).ok_or_else(|| {
                Diagnostic::new(
                    body.origin.span.clone(),
                    "missing function resource parameter",
                )
            })?;
            environment.resources.insert(
                *provider_id,
                BoundResource {
                    resource: provider.resource.clone(),
                    value: value.as_any_value_enum(),
                    indirect: provider.indirect,
                },
            );
        }

        // Bind captures in the layout order shared with the planned
        // closure-environment finalizer.
        self.bind_instance_captures(body, environment_pointer, environment)?;
        let raw = parameters.get(1 + resource_count..).ok_or_else(|| {
            Diagnostic::new(body.origin.span.clone(), "missing function resources")
        })?;
        let logical_types = flattened_parameter_types(&body.signature.parameter);
        let indirect_mask = self.backend.indirect_parameter_mask(&body.signature);
        let whole = body.signature.mutations.contains(&CheckedMutation::Whole);
        // Load every indirect parameter through its pointer (or the single
        // whole-mutation pointer), and keep each pointer so place emission can
        // address the parameter.
        let mut values: Vec<BasicValueEnum<'context>> = Vec::new();
        let mut mutable_pointers: Vec<(usize, PointerValue<'context>)> = Vec::new();
        if whole {
            let pointer = raw
                .first()
                .ok_or_else(|| {
                    Diagnostic::new(body.origin.span.clone(), "missing function parameter")
                })?
                .into_pointer_value();
            let llvm_type = self.backend.compile_type(&body.signature.parameter)?;
            values.push(
                self.backend
                    .builder
                    .build_load(llvm_type, pointer, "parameter.value")
                    .map_err(compiler_diagnostic)?,
            );
            mutable_pointers.push((0, pointer));
        } else {
            for (index, parameter) in raw.iter().copied().enumerate() {
                if indirect_mask.get(index).copied().unwrap_or(false) {
                    let pointer = parameter.into_pointer_value();
                    let llvm_type = self.backend.compile_type(logical_types[index])?;
                    values.push(
                        self.backend
                            .builder
                            .build_load(llvm_type, pointer, "parameter.value")
                            .map_err(compiler_diagnostic)?,
                    );
                    mutable_pointers.push((index, pointer));
                } else {
                    values.push(parameter);
                }
            }
        }
        self.bind_mutable_parameter_pointers(
            EmissionOwner::Instance(instance),
            body.parameter_pattern,
            &body.signature.parameter,
            whole,
            &mutable_pointers,
            environment,
        )?;
        self.bind_top_level_pattern(
            EmissionOwner::Instance(instance),
            body.parameter_pattern,
            &values,
            environment,
        )
    }

    /// Every indirect parameter pointer replaces any capture cell for its
    /// top-level symbol, with a whole mutation projecting each product field.
    fn bind_mutable_parameter_pointers(
        &self,
        owner: EmissionOwner,
        pattern: PatternId,
        parameter_type: &CheckedType,
        whole: bool,
        pointers: &[(usize, PointerValue<'context>)],
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<()> {
        let symbols = self.top_level_pattern_symbols(owner, pattern);
        if whole {
            let Some((_, pointer)) = pointers.first().copied() else {
                return Ok(());
            };
            if symbols.len() == 1 {
                if let Some(Some(symbol)) = symbols.first() {
                    environment.binding_cells.remove(symbol);
                    environment.parameter_pointers.insert(*symbol, pointer);
                }
                return Ok(());
            }
            let CheckedType::Product(_) = parameter_type else {
                return Ok(());
            };
            let llvm_type = self
                .backend
                .compile_type(parameter_type)?
                .into_struct_type();
            for (index, symbol) in symbols.into_iter().enumerate() {
                if let Some(symbol) = symbol {
                    let field = self.backend.product_element_pointer(
                        llvm_type,
                        pointer,
                        index,
                        "parameter.field",
                    )?;
                    environment.binding_cells.remove(&symbol);
                    environment.parameter_pointers.insert(symbol, field);
                }
            }
            return Ok(());
        }
        if let [Some(symbol)] = symbols.as_slice()
            && let CheckedType::Product(product) = parameter_type
            && product.slotted
            && product.position_count() > 1
            && pointers.len() == product.position_count()
            && pointers
                .iter()
                .enumerate()
                .all(|(slot, (index, _))| slot == *index)
        {
            environment.binding_cells.remove(symbol);
            environment.parameter_pointers.remove(symbol);
            environment.split_parameter_pointers.insert(
                *symbol,
                pointers.iter().map(|(_, pointer)| *pointer).collect(),
            );
            return Ok(());
        }
        for (index, pointer) in pointers {
            if let Some(Some(symbol)) = symbols.get(*index) {
                environment.binding_cells.remove(symbol);
                environment.parameter_pointers.insert(*symbol, *pointer);
            }
        }
        Ok(())
    }

    /// A top-level non-product parameter pattern binds the flattened values
    /// rebuilt into one product value, a one-element product collapses, and a
    /// product element binds its own flattened slot directly.
    fn bind_top_level_pattern(
        &mut self,
        owner: EmissionOwner,
        pattern: PatternId,
        values: &[BasicValueEnum<'context>],
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<()> {
        let record = self
            .view
            .pattern(owner, pattern)
            .ok_or_else(|| {
                Diagnostic::new(staple_syntax::Span::Compiler, "missing lowered pattern")
            })?
            .clone();
        let span = record.origin.span.clone();
        match &record.kind {
            crate::LoweredPatternKind::Binding { .. }
            | crate::LoweredPatternKind::At { .. }
            | crate::LoweredPatternKind::Wildcard
            | crate::LoweredPatternKind::Nominal { .. } => {
                let value = if let CheckedType::Product(product) = &record.value_type {
                    self.backend
                        .build_checked_product_value(product, values, span)?
                } else {
                    self.backend.build_product_value(values, span)?
                };
                self.bind_pattern(owner, pattern, value.as_any_value_enum(), environment)
            }
            crate::LoweredPatternKind::Product { elements, .. } if elements.len() == 1 => {
                self.bind_top_level_pattern(owner, elements[0], values, environment)
            }
            // A rest element binds the slots the others leave: as their
            // product, or as the one value when one slot is left.
            crate::LoweredPatternKind::Product { rest: true, .. }
                if let Some((prefix, Some(rest))) = record.kind.split_product_rest()
                    && values.len() >= prefix.len() =>
            {
                for (element, value) in prefix.iter().zip(values.iter().copied()) {
                    self.bind_pattern(owner, *element, value.as_any_value_enum(), environment)?;
                }
                let remaining = &values[prefix.len()..];
                let rest_type = self
                    .view
                    .pattern(owner, rest)
                    .map(|rest| rest.value_type.clone())
                    .unwrap_or(CheckedType::Error);
                let value = match (&rest_type, remaining) {
                    (CheckedType::Product(rest_type), _) => self
                        .backend
                        .build_checked_product_value(rest_type, remaining, span)?,
                    (_, [only]) => *only,
                    _ => {
                        return Err(Diagnostic::new(
                            span,
                            "function pattern layout does not match its declared type",
                        ));
                    }
                };
                self.bind_pattern(owner, rest, value.as_any_value_enum(), environment)
            }
            crate::LoweredPatternKind::Product { elements, .. }
                if elements.len() == values.len() =>
            {
                for (element, value) in elements.iter().zip(values.iter().copied()) {
                    self.bind_pattern(owner, *element, value.as_any_value_enum(), environment)?;
                }
                Ok(())
            }
            // A whole `mut`/`move`-marked product pattern (`mut (a, b) => ...`)
            // is passed as one value and destructured from it.
            crate::LoweredPatternKind::Product { .. } if values.len() == 1 => {
                self.bind_pattern(owner, pattern, values[0].as_any_value_enum(), environment)
            }
            _ => Err(Diagnostic::new(
                span,
                "function pattern layout does not match its declared type",
            )),
        }
    }

    /// The top-level bound symbols of a parameter pattern, one entry per
    /// flattened parameter slot (`None` for a wildcard, singleton, or
    /// non-binding pattern).
    fn top_level_pattern_symbols(
        &self,
        owner: EmissionOwner,
        pattern: PatternId,
    ) -> Vec<Option<SymbolId>> {
        let Some(record) = self.view.pattern(owner, pattern) else {
            return vec![None];
        };
        match &record.kind {
            crate::LoweredPatternKind::Product { elements, .. } => elements
                .iter()
                .map(|element| self.top_level_pattern_symbol(owner, *element))
                .collect(),
            _ => vec![self.top_level_pattern_symbol(owner, pattern)],
        }
    }

    fn top_level_pattern_symbol(
        &self,
        owner: EmissionOwner,
        pattern: PatternId,
    ) -> Option<SymbolId> {
        match &self.view.pattern(owner, pattern)?.kind {
            crate::LoweredPatternKind::Binding { symbol, .. } => *symbol,
            crate::LoweredPatternKind::At { binding, .. } => {
                self.top_level_pattern_symbol(owner, *binding)
            }
            _ => None,
        }
    }

    fn bind_instance_captures(
        &self,
        body: &crate::LoweredInstanceBody,
        environment_pointer: PointerValue<'context>,
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<()> {
        if !body.captures.is_empty() {
            let fields = body
                .captures
                .iter()
                .map(|capture| self.capture_field_type(capture))
                .collect::<CodeGenerationResult<Vec<_>>>()?;
            let capture_type = self.backend.context.struct_type(&fields, false);
            let captures = self
                .backend
                .builder
                .build_load(capture_type, environment_pointer, "closure.environment")
                .map_err(compiler_diagnostic)?
                .into_struct_value();
            for (index, capture) in body.captures.iter().enumerate() {
                let value = self
                    .backend
                    .builder
                    .build_extract_value(captures, index as u32, "capture")
                    .map_err(compiler_diagnostic)?;
                let symbol = capture.capture.symbol;
                if self.capture_stores_pointer(capture) {
                    let pointer = value.into_pointer_value();
                    if self.capture_is_parameter_pointer(capture) {
                        if let CheckedType::Product(product) = &capture.value_type
                            && product.slotted
                            && product.position_count() > 1
                        {
                            let pointer_type =
                                self.backend.context.ptr_type(AddressSpace::default());
                            let list_type = self.backend.context.struct_type(
                                &vec![pointer_type.into(); product.position_count()],
                                false,
                            );
                            let list = self
                                .backend
                                .builder
                                .build_load(list_type, pointer, "capture.slots")
                                .map_err(compiler_diagnostic)?
                                .into_struct_value();
                            let pointers = (0..product.position_count())
                                .map(|slot| {
                                    self.backend
                                        .builder
                                        .build_extract_value(list, slot as u32, "capture.slot")
                                        .map(|value| value.into_pointer_value())
                                        .map_err(compiler_diagnostic)
                                })
                                .collect::<CodeGenerationResult<Vec<_>>>()?;
                            environment
                                .split_parameter_pointers
                                .insert(symbol, pointers);
                        } else {
                            environment.parameter_pointers.insert(symbol, pointer);
                        }
                    } else {
                        environment.binding_cells.insert(symbol, pointer);
                    }
                } else {
                    environment.locals.insert(symbol, value.as_any_value_enum());
                }
            }
        }
        Ok(())
    }

    /// Whether a capture stores a pointer: cells, initialization-state slots,
    /// derived cells, and borrowed parameter storage retain their pointer. Other
    /// captures store the value directly.
    fn capture_stores_pointer(&self, capture: &LoweredInstanceCapture) -> bool {
        capture.requires_initialization_state
            || capture.mutable_storage
            || capture.derived
            || capture.capture.borrowed
    }

    /// Whether a pointer-kind capture's pointer is borrowed parameter storage
    /// (a mutated or borrowed parameter) rather than a binding cell.
    fn capture_is_parameter_pointer(&self, capture: &LoweredInstanceCapture) -> bool {
        capture.capture.borrowed
            || self
                .view
                .symbol(capture.capture.symbol)
                .is_some_and(|symbol| symbol.mutated_parameter)
    }

    /// The LLVM field type of one capture, `capture_stores_pointer`'s choice.
    fn capture_field_type(
        &self,
        capture: &LoweredInstanceCapture,
    ) -> CodeGenerationResult<inkwell::types::BasicTypeEnum<'context>> {
        if self.capture_stores_pointer(capture) {
            Ok(self
                .backend
                .context
                .ptr_type(AddressSpace::default())
                .into())
        } else {
            self.backend.compile_type(&capture.value_type)
        }
    }

    /// Write a symbol's initialization state when it has one, and do nothing
    /// otherwise.
    fn store_initialization_state(&self, symbol: SymbolId, state: u64) -> CodeGenerationResult<()> {
        if let Some(slot) = self.initialization_states.get(&symbol) {
            self.backend
                .builder
                .build_store(
                    slot.as_pointer_value(),
                    self.backend.context.i8_type().const_int(state, false),
                )
                .map_err(compiler_diagnostic)?;
        }
        Ok(())
    }

    /// The binding cell layout: value and initialization state, followed by a
    /// metadata pointer for signal or derived storage.
    fn binding_cell_type(
        &self,
        owner: EmissionOwner,
        symbol: SymbolId,
    ) -> CodeGenerationResult<inkwell::types::StructType<'context>> {
        // A generic body's local symbol keeps its template type in the symbol
        // catalog; the owner's concrete binding/parameter/capture record is
        // authoritative.
        let value_type = self
            .view
            .owner_symbol_type(owner, symbol)
            .cloned()
            .ok_or_else(|| {
                Diagnostic::new(
                    staple_syntax::Span::Compiler,
                    format!(
                        "binding cell symbol {} has no concrete type in its owner",
                        symbol.0
                    ),
                )
            })?;
        let value_type = self.backend.compile_type(&value_type)?;
        let mut fields = vec![value_type, self.backend.context.i8_type().into()];
        // A signal or derived cell carries a metadata pointer in field 2.
        if self
            .view
            .symbol(symbol)
            .is_some_and(|record| record.signal || record.derived)
        {
            fields.push(
                self.backend
                    .context
                    .ptr_type(AddressSpace::default())
                    .into(),
            );
        }
        Ok(self.backend.context.struct_type(&fields, false))
    }

    /// Allocates a binding cell on the GC heap when captured, otherwise on the
    /// stack. Initializes its state to zero and creates signal metadata when
    /// required. Recorded finalizer uses supply captured-value cleanup.
    fn allocate_binding_cell(
        &mut self,
        owner: EmissionOwner,
        environment: &mut FunctionEnvironment<'context>,
        symbol: SymbolId,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<PointerValue<'context>> {
        if let Some(cell) = environment.binding_cells.get(&symbol).copied() {
            return Ok(cell);
        }
        let cell_type = self.binding_cell_type(owner, symbol)?;
        // A cell is GC-allocated exactly when some function captures it.
        let captured = self
            .view
            .symbol(symbol)
            .is_some_and(|record| record.captured && (record.mutable_storage || record.derived));
        let cell = if captured {
            self.backend.build_gc_allocation(
                self.backend
                    .size_type
                    .const_int(self.backend.target_data.get_store_size(&cell_type), false),
                "binding.cell",
                span.clone(),
            )?
        } else {
            self.backend
                .entry_builder()
                .build_alloca(cell_type, "binding.cell")
                .map_err(compiler_diagnostic)?
        };
        let state = self
            .backend
            .builder
            .build_struct_gep(cell_type, cell, 1, "binding.state")
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
        self.backend
            .builder
            .build_store(state, self.backend.context.i8_type().const_zero())
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
        // A signal cell creates its signal before the value is evaluated and
        // stores it in the metadata field.
        if self.view.symbol(symbol).is_some_and(|record| record.signal) {
            let metadata_slot = self
                .backend
                .builder
                .build_struct_gep(cell_type, cell, 2, "signal.metadata")
                .map_err(compiler_diagnostic)?;
            let signal = self.emit_signal_create(&staple_syntax::Span::Compiler)?;
            self.backend
                .builder
                .build_store(metadata_slot, signal)
                .map_err(compiler_diagnostic)?;
        }
        if captured {
            self.install_cell_finalizer(owner, symbol, cell, span)?;
        } else {
            self.register_owned_binding(owner, environment, symbol, span)?;
        }
        environment.binding_cells.insert(symbol, cell);
        Ok(cell)
    }

    /// Installs the finalizer named by a captured cell's recorded artifact use.
    /// No use means the cell requires no finalizer.
    fn install_cell_finalizer(
        &self,
        owner: EmissionOwner,
        symbol: SymbolId,
        cell: PointerValue<'context>,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<()> {
        let Some(record) = self.view.artifact_uses(owner).and_then(|uses| {
            uses.iter()
                .find(|use_| use_.site == crate::ArtifactUseSite::CellFinalizer(symbol))
        }) else {
            return Ok(());
        };
        let finalizer = self
            .artifacts
            .get(&record.artifact)
            .and_then(|functions| functions.first())
            .copied()
            .ok_or_else(|| Diagnostic::new(span.clone(), "missing cell finalizer declaration"))?;
        self.backend.set_gc_finalizer(cell, finalizer)
    }

    /// The live flag of a `mut` parameter, allocated on first request when
    /// `create` is set. Other symbols have none: locals keep their state in a
    /// binding cell or an owned-value flag.
    fn parameter_live_flag(
        &self,
        environment: &FunctionEnvironment<'context>,
        symbol: SymbolId,
        create: bool,
    ) -> CodeGenerationResult<Option<PointerValue<'context>>> {
        if !environment.parameter_pointers.contains_key(&symbol)
            && !environment.split_parameter_pointers.contains_key(&symbol)
        {
            return Ok(None);
        }
        if let Some(flag) = environment.parameter_live.borrow().get(&symbol).copied() {
            return Ok(Some(flag));
        }
        if !create {
            return Ok(None);
        }
        // One entry builder places the store after the alloca and before any
        // body code, so the flag reads true on every path into the body.
        let bool_type = self.backend.context.bool_type();
        let entry = self.backend.entry_builder();
        let flag = entry
            .build_alloca(bool_type, "parameter.live")
            .map_err(compiler_diagnostic)?;
        entry
            .build_store(flag, bool_type.const_int(1, false))
            .map_err(compiler_diagnostic)?;
        environment.parameter_live.borrow_mut().insert(symbol, flag);
        Ok(Some(flag))
    }

    /// Records that a `mut` parameter's caller storage no longer owns a value.
    fn clear_parameter_live(
        &self,
        environment: &FunctionEnvironment<'context>,
        symbol: SymbolId,
    ) -> CodeGenerationResult<()> {
        if let Some(flag) = self.parameter_live_flag(environment, symbol, true)? {
            self.backend
                .builder
                .build_store(flag, self.backend.context.bool_type().const_zero())
                .map_err(compiler_diagnostic)?;
        }
        Ok(())
    }

    /// Write a cell-backed symbol's
    /// state byte, and do nothing when the symbol has no cell.
    fn store_local_initialization_state(
        &self,
        owner: EmissionOwner,
        environment: &FunctionEnvironment<'context>,
        symbol: SymbolId,
        state: u64,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<()> {
        let Some(cell) = environment.binding_cells.get(&symbol).copied() else {
            return Ok(());
        };
        let state_slot = if self.view.initialization_state_only(owner, symbol) {
            cell
        } else {
            let cell_type = self.binding_cell_type(owner, symbol)?;
            self.backend
                .builder
                .build_struct_gep(cell_type, cell, 1, "binding.state")
                .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?
        };
        self.backend
            .builder
            .build_store(
                state_slot,
                self.backend.context.i8_type().const_int(state, false),
            )
            .map_err(compiler_diagnostic)?;
        Ok(())
    }

    /// Registers an owned binding from the owner's recorded cleanup facts.
    /// Values get a fresh live flag set to true; cells use their initialization state.
    fn register_owned_binding(
        &self,
        owner: EmissionOwner,
        environment: &mut FunctionEnvironment<'context>,
        symbol: SymbolId,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<()> {
        let Some(record) = self
            .view
            .owned_bindings(owner)
            .and_then(|bindings| bindings.iter().find(|record| record.symbol == symbol))
        else {
            return Ok(());
        };
        let Some(glue) = record.glue else {
            return Err(Diagnostic::new(
                span.clone(),
                "owned binding has no bound drop glue",
            ));
        };
        let newly_owned = !environment.owned_order.contains(&symbol);
        match record.storage {
            OwnedStorage::Value => {
                let Some(value) = environment.locals.get(&symbol).copied() else {
                    return Ok(());
                };
                let live = self
                    .backend
                    .entry_builder()
                    .build_alloca(self.backend.context.bool_type(), "drop.live")
                    .map_err(compiler_diagnostic)?;
                self.backend
                    .builder
                    .build_store(live, self.backend.context.bool_type().const_int(1, false))
                    .map_err(compiler_diagnostic)?;
                environment.owned.insert(
                    symbol,
                    OwnedValue {
                        storage: OwnedStorage::Value,
                        glue,
                        value: Some(value),
                        live: Some(live),
                    },
                );
            }
            OwnedStorage::Cell => {
                environment.owned.insert(
                    symbol,
                    OwnedValue {
                        storage: OwnedStorage::Cell,
                        glue,
                        value: None,
                        live: None,
                    },
                );
            }
        }
        if newly_owned {
            environment.owned_order.push(symbol);
        }
        Ok(())
    }

    /// Emit the conditional drop of every owned binding registered since
    /// `start`, in reverse registration order, and remove them from the
    /// environment.
    fn drop_owned_since(
        &self,
        environment: &mut FunctionEnvironment<'context>,
        start: usize,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<()> {
        let symbols = environment.owned_order[start..].to_vec();
        for symbol in symbols.into_iter().rev() {
            if let Some(record) = environment.owned.remove(&symbol) {
                self.emit_owned_binding_drop(environment, symbol, &record, span)?;
            }
        }
        environment.owned_order.truncate(start);
        Ok(())
    }

    /// Conditionally drops every owned binding in reverse registration order.
    /// Registrations remain available for other emitted control-flow paths.
    fn drop_all_owned(
        &self,
        environment: &FunctionEnvironment<'context>,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<()> {
        for symbol in environment.owned_order.iter().rev() {
            if let Some(record) = environment.owned.get(symbol) {
                self.emit_owned_binding_drop(environment, *symbol, record, span)?;
            }
        }
        Ok(())
    }

    /// The emitter's compile-time-only cleanup on a diverged branch: forget the
    /// owned bindings registered since `start` without emitting a drop.
    fn forget_owned_since(environment: &mut FunctionEnvironment<'context>, start: usize) {
        let cleanup_start = start.min(environment.owned_order.len());
        for symbol in &environment.owned_order[cleanup_start..] {
            environment.owned.remove(symbol);
        }
        environment.owned_order.truncate(cleanup_start);
    }

    /// One owned binding's conditional drop: the live-flag skeleton around a
    /// value, or the cell-state skeleton around a cell.
    fn emit_owned_binding_drop(
        &self,
        environment: &FunctionEnvironment<'context>,
        symbol: SymbolId,
        record: &OwnedValue<'context>,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<()> {
        let plan = self.drop_glue_plan(record.glue, span)?;
        match record.storage {
            OwnedStorage::Value => {
                let value = record.value.and_then(value_as_basic).ok_or_else(|| {
                    Diagnostic::new(span.clone(), "owned value is not first-class")
                })?;
                let live = record
                    .live
                    .ok_or_else(|| Diagnostic::new(span.clone(), "owned value has no live flag"))?;
                let (_drop_block, done_block) =
                    self.backend.begin_conditional_drop(live, span.clone())?;
                self.emit_drop_glue(value, plan, span)?;
                self.backend.end_conditional_drop(done_block)
            }
            OwnedStorage::Cell => {
                let cell = environment
                    .binding_cells
                    .get(&symbol)
                    .copied()
                    .ok_or_else(|| Diagnostic::new(span.clone(), "owned cell is not available"))?;
                let llvm_type = self.backend.compile_type(&plan.value_type)?;
                let blocks =
                    self.backend
                        .begin_conditional_cell_drop(cell, llvm_type, span.clone())?;
                self.emit_drop_glue(blocks.value, plan, span)?;
                self.backend.end_conditional_cell_drop(&blocks)
            }
        }
    }

    /// One module initializer body: entry IO/reactive resources, the lowered
    /// body, then reactive-scope disposal and return.
    fn emit_initializer_body(&mut self, id: InitializerId) -> CodeGenerationResult<()> {
        let function = self.initializers[&id];
        let initializer = self.view.initializer(id).ok_or_else(|| {
            Diagnostic::new(staple_syntax::Span::Compiler, "missing lowered initializer")
        })?;
        let entry = self.backend.context.append_basic_block(function, "entry");
        self.backend.builder.position_at_end(entry);
        let mut environment = FunctionEnvironment::default();
        let providers = self.view.initializer_entry_providers(id).ok_or_else(|| {
            Diagnostic::new(
                initializer.origin.span.clone(),
                "lowered emitter: entry resource providers disagree with the initializer resources",
            )
        })?;
        for (resource, provider_id) in initializer.resources.iter().zip(providers) {
            let provider = self
                .view
                .resource_provider(EmissionOwner::Initializer(id), provider_id)
                .ok_or_else(|| {
                    Diagnostic::new(initializer.origin.span.clone(), "missing entry provider")
                })?;
            if provider.resource != resource.resource {
                return Err(Diagnostic::new(
                    initializer.origin.span.clone(),
                    "lowered emitter: entry provider disagrees with its entry resource",
                ));
            }
            let indirect = provider.indirect;
            match resource.kind {
                LoweredEntryResourceKind::Io => {
                    let ty = self.backend.compile_type(&resource.resource.value_type)?;
                    let slot = self
                        .backend
                        .entry_builder()
                        .build_alloca(ty, "io.resource")
                        .map_err(compiler_diagnostic)?;
                    self.backend
                        .builder
                        .build_store(slot, ty.const_zero())
                        .map_err(compiler_diagnostic)?;
                    environment.resources.insert(
                        provider_id,
                        BoundResource {
                            resource: resource.resource.clone(),
                            value: slot.as_any_value_enum(),
                            indirect,
                        },
                    );
                }
                LoweredEntryResourceKind::Reactive => {
                    let scope = self
                        .backend
                        .build_reactive_runtime_call(
                            "__staple_reactive_scope_create",
                            &[],
                            Some(
                                self.backend
                                    .context
                                    .ptr_type(AddressSpace::default())
                                    .into(),
                            ),
                            "reactive.scope",
                            initializer.origin.span.clone(),
                        )?
                        .ok_or_else(|| {
                            Diagnostic::new(
                                initializer.origin.span.clone(),
                                "reactive scope creation returned no value",
                            )
                        })?
                        .into_pointer_value();
                    environment.resources.insert(
                        provider_id,
                        BoundResource {
                            resource: resource.resource.clone(),
                            value: scope.as_any_value_enum(),
                            indirect,
                        },
                    );
                    environment.reactive_scopes.push(scope);
                }
            }
        }
        self.emit_block(
            EmissionOwner::Initializer(id),
            initializer.body,
            &mut environment,
        )?;
        if !environment.returned {
            for scope in environment.reactive_scopes.iter().rev() {
                self.backend.build_reactive_runtime_call(
                    "__staple_reactive_scope_dispose",
                    &[(*scope).into()],
                    None,
                    "reactive.dispose",
                    initializer.origin.span.clone(),
                )?;
            }
            self.backend
                .builder
                .build_return(None)
                .map_err(compiler_diagnostic)?;
        }
        Ok(())
    }

    /// Strict: attempt every initializer body, collecting one diagnostic per
    /// failure.
    fn emit_initializers(&mut self, diagnostics: &mut Vec<Diagnostic>) {
        for (id, initializer) in self.view.initializers() {
            if !self.owns_module(Some(initializer.module)) {
                continue;
            }
            if let Err(diagnostic) = self.emit_initializer_body(id) {
                diagnostics.push(diagnostic);
            }
        }
    }

    /// One artifact family that is a call shim. A constructor adapter rebuilds
    /// its product (or GC-allocates the managed reference and sets the planned
    /// payload finalizer); an extern adapter forwards the closure parameters to
    /// the foreign symbol. Every other family has no body to emit here.
    fn emit_artifact_body(&mut self, ordinal: ArtifactOrdinal) -> CodeGenerationResult<()> {
        let Some(artifact) = self.view.artifact(ordinal) else {
            return Ok(());
        };
        let Some(plan) = artifact.plan.as_ref() else {
            return Ok(());
        };
        match plan {
            LoweredArtifactPlan::ConstructorAdapter(plan) => {
                self.emit_constructor_adapter_body(ordinal, plan, &artifact.origin.span)
            }
            LoweredArtifactPlan::ExternAdapter(plan) => {
                self.emit_extern_adapter_body(ordinal, plan, &artifact.origin.span)
            }
            LoweredArtifactPlan::StructuralMethod(plan) => {
                self.emit_structural_body(ordinal, plan, &artifact.origin.span)
            }
            LoweredArtifactPlan::GcFinalizer(plan) => {
                self.emit_gc_finalizer_body(ordinal, plan, &artifact.origin.span)
            }
            LoweredArtifactPlan::TraitDictionary(plan) => {
                self.emit_trait_dictionary(ordinal, plan, &artifact.origin.span)
            }
            LoweredArtifactPlan::TypeDescriptor(plan) => {
                self.emit_type_descriptor(ordinal, plan, &artifact.origin.span)
            }
            LoweredArtifactPlan::CompoundDescriptorDrop(plan) => {
                self.emit_compound_descriptor_drop(ordinal, plan, &artifact.origin.span)
            }
            LoweredArtifactPlan::TraitMemberEntry(plan) => {
                self.emit_trait_member_entry(ordinal, plan, &artifact.origin.span)
            }
            LoweredArtifactPlan::DescriptorBoundEntry(plan) => {
                self.emit_descriptor_bound_entry(ordinal, plan, &artifact.origin.span)
            }
            LoweredArtifactPlan::DynamicStructural(plan) => {
                self.emit_dynamic_structural(ordinal, plan, &artifact.origin.span)
            }
            LoweredArtifactPlan::InstantiationAdapter(plan) => {
                self.emit_instantiation_adapter(ordinal, plan, &artifact.origin.span)
            }
            LoweredArtifactPlan::ValueConversion(plan) => {
                self.emit_value_conversion(ordinal, plan, &artifact.origin.span)
            }
            LoweredArtifactPlan::ReabstractionThunk(plan) => {
                self.emit_reabstraction_thunk(ordinal, plan, &artifact.origin.span)
            }
            LoweredArtifactPlan::DescriptorDrop(plan) => {
                let function = self
                    .artifacts
                    .get(&ordinal)
                    .and_then(|functions| functions.first())
                    .copied()
                    .ok_or_else(|| {
                        Diagnostic::new(
                            artifact.origin.span.clone(),
                            "missing descriptor drop declaration",
                        )
                    })?;
                let body = self
                    .backend
                    .enter_finalizer_function(function, artifact.origin.span.clone())?;
                let payload = function
                    .get_nth_param(1)
                    .expect("descriptor drop has two parameters")
                    .into_pointer_value();
                let ty = self.backend.compile_type(&plan.value_type)?;
                let value = self
                    .backend
                    .builder
                    .build_load(ty, payload, "descriptor.drop.value")
                    .map_err(compiler_diagnostic)?;
                let glue = self.finalizer_glue(&plan.glue, &artifact.origin.span)?;
                self.emit_drop_glue(value, glue, &artifact.origin.span)?;
                self.backend.finish_finalizer_function(&body)
            }
            // Drop glue expands inline at recorded use sites.
            LoweredArtifactPlan::DropGlue(_) => Ok(()),
            LoweredArtifactPlan::CoroutineCodes(plan) => {
                self.emit_coroutine_pair(ordinal, plan, &artifact.origin.span)
            }
            LoweredArtifactPlan::ReactionRunner(plan)
            | LoweredArtifactPlan::UntilRunner(plan)
            | LoweredArtifactPlan::DerivedRunner(plan) => {
                self.emit_runner_body(ordinal, plan, &artifact.origin.span)
            }
        }
    }

    fn descriptor_global(
        &self,
        ordinal: ArtifactOrdinal,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<GlobalValue<'context>> {
        let name = self
            .view
            .planned_artifact_name(ordinal)
            .ok_or_else(|| Diagnostic::new(span.clone(), "missing descriptor name"))?;
        self.backend
            .llvm_module
            .get_global(name)
            .ok_or_else(|| Diagnostic::new(span.clone(), "missing descriptor declaration"))
    }

    fn emit_type_descriptor(
        &self,
        ordinal: ArtifactOrdinal,
        plan: &crate::TypeDescriptorPlan,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<()> {
        let layout = self.backend.descriptor_layout(&plan.value_type)?;
        let pointer = self.backend.context.ptr_type(AddressSpace::default());
        let mut components = Vec::new();
        for component in &plan.components {
            let ordinal = component
                .artifact
                .ok_or_else(|| Diagnostic::new(span.clone(), "unbound component descriptor"))?;
            components.push(self.descriptor_global(ordinal, span)?.as_pointer_value());
        }
        let drop = match &plan.drop {
            Some(drop) => {
                let ordinal = drop
                    .artifact
                    .ok_or_else(|| Diagnostic::new(span.clone(), "unbound descriptor drop"))?;
                self.artifacts
                    .get(&ordinal)
                    .and_then(|functions| functions.first())
                    .copied()
                    .ok_or_else(|| Diagnostic::new(span.clone(), "missing descriptor drop entry"))?
                    .as_global_value()
                    .as_pointer_value()
            }
            None => pointer.const_null(),
        };
        let descriptor = self
            .backend
            .type_descriptor_type(components.len() as u32)
            .const_named_struct(&[
                self.backend
                    .size_type
                    .const_int(layout.store_size, false)
                    .into(),
                self.backend
                    .size_type
                    .const_int(layout.stride, false)
                    .into(),
                self.backend
                    .size_type
                    .const_int(layout.align as u64, false)
                    .into(),
                self.backend
                    .context
                    .i32_type()
                    .const_int(u64::from(plan.drop.is_none()), false)
                    .into(),
                drop.into(),
                self.backend
                    .context
                    .i32_type()
                    .const_int(components.len() as u64, false)
                    .into(),
                pointer.const_array(&components).into(),
            ]);
        self.descriptor_global(ordinal, span)?
            .set_initializer(&descriptor);
        Ok(())
    }

    /// Emits the recorded payload, cell, closure-environment, or buffer finalizer.
    fn emit_gc_finalizer_body(
        &mut self,
        ordinal: ArtifactOrdinal,
        plan: &GcFinalizerPlan,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<()> {
        let function = self
            .artifacts
            .get(&ordinal)
            .and_then(|functions| functions.first())
            .copied()
            .ok_or_else(|| Diagnostic::new(span.clone(), "missing finalizer declaration"))?;
        let body = self
            .backend
            .enter_finalizer_function(function, span.clone())?;
        match plan {
            GcFinalizerPlan::Payload { value_type, glue } => {
                let drop_plan = self.finalizer_glue(glue, span)?;
                let payload_type = self.backend.compile_type(value_type)?;
                let value = self
                    .backend
                    .builder
                    .build_load(payload_type, body.payload, "finalizer.value")
                    .map_err(compiler_diagnostic)?;
                self.emit_drop_glue(value, drop_plan, span)?;
            }
            GcFinalizerPlan::Cell { value_type, glue } => {
                let drop_plan = self.finalizer_glue(glue, span)?;
                let llvm_type = self.backend.compile_type(value_type)?;
                let blocks = self.backend.begin_conditional_cell_drop(
                    body.payload,
                    llvm_type,
                    span.clone(),
                )?;
                self.emit_drop_glue(blocks.value, drop_plan, span)?;
                self.backend.end_conditional_cell_drop(&blocks)?;
            }
            GcFinalizerPlan::ClosureEnvironment { closure, drops, .. } => {
                let drops = drops.as_ref().ok_or_else(|| {
                    Diagnostic::new(span.clone(), "closure finalizer plan was never expanded")
                })?;
                // The environment layout is the closure instance's own capture
                // layout recorded by the capture plan.
                let capture_body = self
                    .view
                    .instance(*closure)
                    .and_then(|record| record.body.as_ref())
                    .ok_or_else(|| {
                        Diagnostic::new(span.clone(), "closure finalizer has no capture layout")
                    })?;
                let fields = capture_body
                    .captures
                    .iter()
                    .map(|capture| self.capture_field_type(capture))
                    .collect::<CodeGenerationResult<Vec<_>>>()?;
                let environment_type = self.backend.capture_environment_type(&fields);
                let environment = self
                    .backend
                    .builder
                    .build_load(
                        environment_type,
                        body.payload,
                        "closure.finalizer.environment",
                    )
                    .map_err(compiler_diagnostic)?
                    .into_struct_value();
                for capture in drops {
                    let value = self
                        .backend
                        .builder
                        .build_extract_value(
                            environment,
                            capture.index as u32,
                            "closure.finalizer.capture",
                        )
                        .map_err(compiler_diagnostic)?;
                    let drop_plan = self.planned_drop_glue(&capture.glue, span)?;
                    self.emit_drop_glue(value, drop_plan, span)?;
                }
            }
            GcFinalizerPlan::DynamicClosureEnvironment { .. } => {
                self.emit_dynamic_closure_finalizer(plan, body.payload, span)?;
            }
            GcFinalizerPlan::DynamicBuffer => {
                self.emit_dynamic_buffer_finalizer(body.payload, span)?;
            }
            GcFinalizerPlan::DynamicCell => {
                self.emit_dynamic_cell_finalizer(body.payload, span)?;
            }
            GcFinalizerPlan::Buffer { element, glue } => {
                let drop_plan = self.finalizer_glue(glue, span)?;
                let llvm_element = self.backend.compile_type(element)?;
                let header = self.backend.buffer_header_type(llvm_element);
                let length = self.backend.build_buffer_length(
                    body.payload,
                    header,
                    "buffer.length.slot",
                    "buffer.length",
                )?;
                let index_slot = self
                    .backend
                    .entry_builder()
                    .build_alloca(self.backend.size_type, "buffer.finalize.index")
                    .map_err(compiler_diagnostic)?;
                self.backend
                    .builder
                    .build_store(index_slot, self.backend.size_type.const_zero())
                    .map_err(compiler_diagnostic)?;
                let check = self
                    .backend
                    .context
                    .append_basic_block(function, "buffer.finalize.check");
                let element_block = self
                    .backend
                    .context
                    .append_basic_block(function, "buffer.finalize.element");
                let done = self
                    .backend
                    .context
                    .append_basic_block(function, "buffer.finalize.done");
                self.backend
                    .builder
                    .build_unconditional_branch(check)
                    .map_err(compiler_diagnostic)?;
                self.backend.builder.position_at_end(check);
                let index = self
                    .backend
                    .builder
                    .build_load(self.backend.size_type, index_slot, "buffer.finalize.index")
                    .map_err(compiler_diagnostic)?
                    .into_int_value();
                let remaining = self
                    .backend
                    .builder
                    .build_int_compare(
                        inkwell::IntPredicate::ULT,
                        index,
                        length,
                        "buffer.finalize.remaining",
                    )
                    .map_err(compiler_diagnostic)?;
                self.backend
                    .builder
                    .build_conditional_branch(remaining, element_block, done)
                    .map_err(compiler_diagnostic)?;
                self.backend.builder.position_at_end(element_block);
                let data = self
                    .backend
                    .buffer_data_pointer(body.payload, llvm_element)?;
                let (_, value) = self.backend.build_buffer_element_load(
                    data,
                    llvm_element,
                    index,
                    "buffer.finalize.slot",
                    "buffer.finalize.value",
                )?;
                self.emit_drop_glue(value, drop_plan, span)?;
                let next = self
                    .backend
                    .builder
                    .build_int_add(
                        index,
                        self.backend.size_type.const_int(1, false),
                        "buffer.finalize.next",
                    )
                    .map_err(compiler_diagnostic)?;
                self.backend
                    .builder
                    .build_store(index_slot, next)
                    .map_err(compiler_diagnostic)?;
                self.backend
                    .builder
                    .build_unconditional_branch(check)
                    .map_err(compiler_diagnostic)?;
                self.backend.builder.position_at_end(done);
            }
        }
        self.backend.finish_finalizer_function(&body)
    }

    /// The required expanded drop glue of a `Payload`/`Cell`/`Buffer`
    /// finalizer plan.
    fn finalizer_glue(
        &self,
        glue: &Option<PlannedArtifact>,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<&'program DropGluePlan> {
        let glue = glue.as_ref().ok_or_else(|| {
            Diagnostic::new(span.clone(), "finalizer glue plan was never expanded")
        })?;
        self.planned_drop_glue(glue, span)
    }

    /// Strict: attempt every artifact body, collecting one diagnostic per
    /// failure. A family without a body emitter reports its family instead of
    /// leaving an undefined declaration behind (an unlinked artifact would
    /// otherwise make a strict compile look runnable).
    fn emit_artifact_bodies(&mut self, diagnostics: &mut Vec<Diagnostic>) {
        for (_, artifact) in self.view.artifacts() {
            if artifact.plan.is_none() {
                continue;
            }
            if let Err(diagnostic) = self.emit_artifact_body(artifact.ordinal) {
                diagnostics.push(diagnostic);
            }
        }
    }

    /// Ensure constructor adapter's body: rebuild the product from
    /// the closure parameters (after the environment) and return it, or
    /// GC-allocate it as a `Shared` payload with the planned finalizer.
    fn emit_constructor_adapter_body(
        &mut self,
        ordinal: ArtifactOrdinal,
        plan: &crate::ConstructorAdapterPlan,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<()> {
        let function = self
            .artifacts
            .get(&ordinal)
            .and_then(|functions| functions.first())
            .copied()
            .ok_or_else(|| {
                Diagnostic::new(span.clone(), "missing constructor adapter declaration")
            })?;
        if plan.scheme.is_some() || !plan.runtime_parameters().is_empty() {
            return self.emit_dynamic_constructor_adapter(function, plan, span);
        }
        let entry = self.backend.context.append_basic_block(function, "entry");
        self.backend.builder.position_at_end(entry);
        let parameters = function.get_params();
        let value = match &plan.construction {
            crate::ConstructorConstruction::Value { product, .. } => {
                if let CheckedType::Product(product) = product {
                    self.backend.build_checked_product_value(
                        product,
                        &parameters[1..],
                        span.clone(),
                    )?
                } else {
                    self.backend
                        .build_product_value(&parameters[1..], span.clone())?
                }
            }
            crate::ConstructorConstruction::Unexpanded => {
                return Err(Diagnostic::new(
                    span.clone(),
                    "constructor adapter plan was never expanded",
                ));
            }
        };
        let result = match &plan.construction {
            crate::ConstructorConstruction::Value { .. } => value,
            crate::ConstructorConstruction::Unexpanded => {
                return Err(Diagnostic::new(
                    span.clone(),
                    "constructor adapter plan was never expanded",
                ));
            }
        };
        // A syntax node's value is a box holding its representation and origin.
        let result: BasicValueEnum<'context> = if self.view.is_syntax_node_id(plan.type_id) {
            self.backend
                .build_syntax_node_box(result, None, span.clone())?
                .into()
        } else {
            result
        };
        self.backend
            .builder
            .build_return(Some(&result))
            .map_err(compiler_diagnostic)?;
        Ok(())
    }

    /// Declare external functions's adapter body: forward the closure
    /// parameters (after the environment) to the foreign symbol. emission
    /// gives the adapter the closure ABI's parameter shapes, so every
    /// by-pointer parameter is loaded before the native call.
    fn emit_extern_adapter_body(
        &mut self,
        ordinal: ArtifactOrdinal,
        plan: &crate::ExternAdapterPlan,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<()> {
        let function = self
            .artifacts
            .get(&ordinal)
            .and_then(|functions| functions.first())
            .copied()
            .ok_or_else(|| Diagnostic::new(span.clone(), "missing extern adapter declaration"))?;
        let foreign =
            self.externs.get(&plan.symbol).copied().ok_or_else(|| {
                Diagnostic::new(span.clone(), "missing foreign symbol declaration")
            })?;
        if plan
            .callable_type
            .mutations
            .contains(&CheckedMutation::Whole)
        {
            return Err(Diagnostic::new(
                span.clone(),
                "extern adapter cannot forward a whole-mutation parameter",
            ));
        }
        let entry = self.backend.context.append_basic_block(function, "entry");
        self.backend.builder.position_at_end(entry);
        let arguments = self.adapter_foreign_arguments(plan, function, span)?;
        let call = self
            .backend
            .builder
            .build_direct_call(foreign, &arguments, "extern.call")
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
        let result = call.try_as_basic_value().basic().unwrap_or_else(|| {
            self.backend
                .context
                .struct_type(&[], false)
                .const_zero()
                .into()
        });
        self.backend
            .builder
            .build_return(Some(&result))
            .map_err(compiler_diagnostic)?;
        Ok(())
    }

    /// The adapter's foreign-call arguments: the closure parameters loaded
    /// where the recorded pass mode says the caller passed a pointer.
    fn adapter_foreign_arguments(
        &self,
        plan: &crate::ExternAdapterPlan,
        function: FunctionValue<'context>,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<Vec<BasicMetadataValueEnum<'context>>> {
        let parameter_types = flattened_parameter_types(&plan.callable_type.parameter);
        let parameters = function.get_params();
        let parameters = parameters.get(1..).unwrap_or_default();
        if parameters.len() != parameter_types.len()
            || plan.indirect_parameters.len() != parameter_types.len()
        {
            return Err(Diagnostic::new(
                span.clone(),
                "extern adapter parameter layout does not match its recorded ABI",
            ));
        }
        let mut arguments = Vec::with_capacity(parameters.len());
        for (index, parameter) in parameters.iter().enumerate() {
            if plan.indirect_parameters[index] {
                let loaded = self
                    .backend
                    .builder
                    .build_load(
                        self.backend.compile_type(parameter_types[index])?,
                        (*parameter).into_pointer_value(),
                        "extern.argument",
                    )
                    .map_err(compiler_diagnostic)?;
                arguments.push(loaded.into());
            } else {
                arguments.push((*parameter).into());
            }
        }
        Ok(arguments)
    }

    fn emit_main(&mut self) -> CodeGenerationResult<()> {
        let integer = self.backend.context.i32_type();
        let function =
            self.backend
                .llvm_module
                .add_function("main", integer.fn_type(&[], false), None);
        let entry = self.backend.context.append_basic_block(function, "entry");
        self.backend.builder.position_at_end(entry);
        self.emit_set_stack_bottom()?;
        self.emit_program_setup()?;
        self.backend
            .builder
            .build_return(Some(&integer.const_zero()))
            .map_err(compiler_diagnostic)?;
        Ok(())
    }

    /// Records the current function's frame as the GC stack bottom.
    fn emit_set_stack_bottom(&mut self) -> CodeGenerationResult<()> {
        let stack_bottom = self
            .backend
            .entry_builder()
            .build_alloca(self.backend.context.i8_type(), "gc.stack.bottom")
            .map_err(compiler_diagnostic)?;
        let set_stack_bottom = self
            .backend
            .llvm_module
            .get_function("__staple_gc_set_stack_bottom")
            .ok_or_else(|| {
                internal_invariant(
                    staple_syntax::Span::Compiler,
                    "GC stack initializer runtime is linked before entry emission",
                )
            })?;
        self.backend
            .builder
            .build_direct_call(set_stack_bottom, &[stack_bottom.into()], "")
            .map_err(compiler_diagnostic)?;
        Ok(())
    }

    /// Registers the global GC roots and runs every initializer in order.
    fn emit_program_setup(&mut self) -> CodeGenerationResult<()> {
        for (id, symbol) in self.view.symbols() {
            if !symbol.global_root {
                continue;
            }
            let global = self.storage.get(&id).ok_or_else(|| {
                Diagnostic::new(symbol.origin.span.clone(), "missing GC root global")
            })?;
            let llvm_type = self.backend.compile_type(&symbol.value_type)?;
            self.backend.register_gc_root_region(
                global.as_pointer_value(),
                self.backend.target_data.get_store_size(&llvm_type),
                symbol.origin.span.clone(),
            )?;
        }
        for (id, _) in self.view.initializers() {
            self.backend
                .builder
                .build_direct_call(self.initializers[&id], &[], "initialize")
                .map_err(compiler_diagnostic)?;
        }
        Ok(())
    }

    /// Emits a library's `__staple_library_init`, its host bindings, its
    /// `exit` trap, and its entry shims.
    fn emit_library(&mut self, library: &super::LibrarySpec) -> CodeGenerationResult<()> {
        let context = self.backend.context;
        let void = context.void_type();

        let word = context.i64_type();
        let int = context.i32_type();
        let pointer = context.ptr_type(inkwell::AddressSpace::default());
        let builder = &self.backend.builder;

        // Host symbols: each foreign declaration becomes a hidden thunk that
        // calls through a pointer `__staple_library_bind` fills in. Binding
        // returns the name of the first symbol the resolver has no address
        // for, or null when every symbol is bound.
        let bind = self.backend.llvm_module.add_function(
            "__staple_library_bind",
            pointer.fn_type(&[pointer.into()], false),
            None,
        );
        let mut bind_block = context.append_basic_block(bind, "entry");
        let resolve = bind
            .get_nth_param(0)
            .expect("bind has one parameter")
            .into_pointer_value();
        let mut bound_hosts = std::collections::HashSet::new();
        for name in &library.host_symbols {
            if !bound_hosts.insert(name.as_str()) {
                continue;
            }
            let Some(function) = self.backend.llvm_module.get_function(name) else {
                continue;
            };
            if function.count_basic_blocks() != 0 {
                if function.get_linkage() == Linkage::Internal {
                    continue;
                }
                return Err(Diagnostic::new(
                    staple_syntax::Span::Compiler,
                    format!("host symbol `{name}` is defined in the library"),
                ));
            }
            let slot = self.backend.llvm_module.add_global(
                pointer,
                None,
                &format!("__staple_host.{name}"),
            );
            slot.set_linkage(inkwell::module::Linkage::Internal);
            slot.set_initializer(&pointer.const_null());
            builder.position_at_end(bind_block);
            let spelled = builder
                .build_global_string_ptr(name, &format!("__staple_host_name.{name}"))
                .map_err(compiler_diagnostic)?;
            let resolved = builder
                .build_indirect_call(
                    pointer.fn_type(&[pointer.into()], false),
                    resolve,
                    &[spelled.as_pointer_value().into()],
                    "resolved",
                )
                .map_err(compiler_diagnostic)?
                .try_as_basic_value()
                .basic()
                .expect("resolver returns a pointer")
                .into_pointer_value();
            let missing = builder
                .build_is_null(resolved, "missing")
                .map_err(compiler_diagnostic)?;
            let unresolved = context.append_basic_block(bind, "unresolved");
            let bound = context.append_basic_block(bind, "bound");
            builder
                .build_conditional_branch(missing, unresolved, bound)
                .map_err(compiler_diagnostic)?;
            builder.position_at_end(unresolved);
            builder
                .build_return(Some(&spelled.as_pointer_value()))
                .map_err(compiler_diagnostic)?;
            builder.position_at_end(bound);
            builder
                .build_store(slot.as_pointer_value(), resolved)
                .map_err(compiler_diagnostic)?;
            bind_block = bound;

            let body = context.append_basic_block(function, "entry");
            builder.position_at_end(body);
            let target = builder
                .build_load(pointer, slot.as_pointer_value(), "host")
                .map_err(compiler_diagnostic)?
                .into_pointer_value();
            let arguments = function
                .get_params()
                .into_iter()
                .map(Into::into)
                .collect::<Vec<_>>();
            let call = builder
                .build_indirect_call(function.get_type(), target, &arguments, "")
                .map_err(compiler_diagnostic)?;
            match call.try_as_basic_value().basic() {
                Some(value) => builder.build_return(Some(&value)),
                None => builder.build_return(None),
            }
            .map_err(compiler_diagnostic)?;
            // Hidden, so references from other objects in the library bind
            // to the thunk too.
            function
                .as_global_value()
                .set_visibility(inkwell::GlobalVisibility::Hidden);
        }
        builder.position_at_end(bind_block);
        builder
            .build_return(Some(&pointer.const_null()))
            .map_err(compiler_diagnostic)?;

        // The `exit` trap: `exit` longjmps back into the active entry shim.
        // Staple code has no unwinding, so the frames skipped are only
        // Staple frames and the shim's.
        let jump_buffer = if library.trap_exit {
            let buffer_type = word.array_type(64);
            let buffer = self.backend.llvm_module.add_global(
                buffer_type,
                None,
                "__staple_library_jump_buffer",
            );
            buffer.set_linkage(inkwell::module::Linkage::Internal);
            buffer.set_initializer(&buffer_type.const_zero());
            buffer.set_alignment(16);
            let switch = self.constant_switch();
            switch.set_initializer(&context.i8_type().const_zero());
            let code = self
                .backend
                .llvm_module
                .add_global(int, None, "__staple_library_exit_code");
            code.set_initializer(&int.const_zero());
            // `_setjmp`/`_longjmp` skip saving the signal mask, which costs a
            // system call per entry call on macOS.
            let longjmp = self.backend.llvm_module.add_function(
                "_longjmp",
                void.fn_type(&[pointer.into(), int.into()], false),
                None,
            );
            // Defined even when nothing in this module calls `exit`: `panic`
            // usually lives in a prebuilt standard-library object linked into
            // the same library, and its `exit` must bind here, not to libc.
            let exit = self
                .backend
                .llvm_module
                .get_function("exit")
                .unwrap_or_else(|| {
                    self.backend.llvm_module.add_function(
                        "exit",
                        void.fn_type(&[int.into()], false),
                        None,
                    )
                });
            if exit.count_basic_blocks() == 0 {
                let body = context.append_basic_block(exit, "entry");
                builder.position_at_end(body);
                let status = exit.get_nth_param(0).expect("exit takes a status");
                builder
                    .build_store(code.as_pointer_value(), status)
                    .map_err(compiler_diagnostic)?;
                builder
                    .build_direct_call(
                        longjmp,
                        &[
                            buffer.as_pointer_value().into(),
                            int.const_int(1, false).into(),
                        ],
                        "",
                    )
                    .map_err(compiler_diagnostic)?;
                builder.build_unreachable().map_err(compiler_diagnostic)?;
                // Hidden, not internal: `panic` usually lives in a prebuilt
                // standard-library object, whose `exit` must bind here too.
                exit.as_global_value()
                    .set_visibility(inkwell::GlobalVisibility::Hidden);
            }
            let setjmp = self.backend.llvm_module.add_function(
                "_setjmp",
                int.fn_type(&[pointer.into()], false),
                None,
            );
            setjmp.add_attribute(
                inkwell::attributes::AttributeLoc::Function,
                context.create_enum_attribute(
                    inkwell::attributes::Attribute::get_named_enum_kind_id("returns_twice"),
                    0,
                ),
            );
            Some((buffer, setjmp))
        } else {
            None
        };

        // Initialization runs the program's setup, which can `panic` like any
        // other code, so it sets the jump buffer too. It returns 0 once setup
        // finishes, or 1 when setup called `exit`.
        let init = self.backend.llvm_module.add_function(
            "__staple_library_init",
            int.fn_type(&[], false),
            None,
        );
        let entry = context.append_basic_block(init, "entry");
        self.backend.builder.position_at_end(entry);
        self.emit_set_stack_bottom()?;
        if let Some((buffer, setjmp)) = jump_buffer {
            let builder = &self.backend.builder;
            let jumped = builder
                .build_direct_call(setjmp, &[buffer.as_pointer_value().into()], "jumped")
                .map_err(compiler_diagnostic)?
                .try_as_basic_value()
                .basic()
                .expect("setjmp returns an int")
                .into_int_value();
            let trapped = context.append_basic_block(init, "trapped");
            let run = context.append_basic_block(init, "run");
            let is_trap = builder
                .build_int_compare(
                    inkwell::IntPredicate::NE,
                    jumped,
                    int.const_zero(),
                    "is_trap",
                )
                .map_err(compiler_diagnostic)?;
            builder
                .build_conditional_branch(is_trap, trapped, run)
                .map_err(compiler_diagnostic)?;
            builder.position_at_end(trapped);
            builder
                .build_return(Some(&int.const_int(1, false)))
                .map_err(compiler_diagnostic)?;
            builder.position_at_end(run);
        }
        self.emit_program_setup()?;
        self.backend
            .builder
            .build_return(Some(&int.const_zero()))
            .map_err(compiler_diagnostic)?;

        for (index, symbol) in library.entries.iter().enumerate() {
            let target = self
                .backend
                .llvm_module
                .get_function(symbol)
                .ok_or_else(|| {
                    Diagnostic::new(
                        staple_syntax::Span::Compiler,
                        format!("library entry `{symbol}` is not a defined function"),
                    )
                })?;
            let expected = word.fn_type(&[pointer.into(), word.into()], false);
            if target.get_type() != expected {
                return Err(Diagnostic::new(
                    staple_syntax::Span::Compiler,
                    format!("library entry `{symbol}` does not have the type `U64 -> U64`"),
                ));
            }
            let shim = self.backend.llvm_module.add_function(
                &format!("__staple_entry.{index}"),
                word.fn_type(&[word.into()], false),
                None,
            );
            let entry = context.append_basic_block(shim, "entry");
            self.backend.builder.position_at_end(entry);
            // The host calls in on its own stack, so each call records the
            // frame the conservative scan starts from.
            self.emit_set_stack_bottom()?;
            let builder = &self.backend.builder;
            if let Some((buffer, setjmp)) = jump_buffer {
                let jumped = builder
                    .build_direct_call(setjmp, &[buffer.as_pointer_value().into()], "jumped")
                    .map_err(compiler_diagnostic)?
                    .try_as_basic_value()
                    .basic()
                    .expect("setjmp returns an int")
                    .into_int_value();
                let trapped = context.append_basic_block(shim, "trapped");
                let run = context.append_basic_block(shim, "run");
                let is_trap = builder
                    .build_int_compare(
                        inkwell::IntPredicate::NE,
                        jumped,
                        int.const_zero(),
                        "is_trap",
                    )
                    .map_err(compiler_diagnostic)?;
                builder
                    .build_conditional_branch(is_trap, trapped, run)
                    .map_err(compiler_diagnostic)?;
                builder.position_at_end(trapped);
                builder
                    .build_return(Some(&word.const_all_ones()))
                    .map_err(compiler_diagnostic)?;
                builder.position_at_end(run);
            }
            let checked = library.checked_entries.contains(&index);
            builder
                .build_store(
                    self.constant_switch().as_pointer_value(),
                    context.i8_type().const_int(u64::from(checked), false),
                )
                .map_err(compiler_diagnostic)?;
            let argument = shim.get_nth_param(0).expect("shim has one parameter");
            let result = builder
                .build_direct_call(target, &[pointer.const_null().into(), argument.into()], "")
                .map_err(compiler_diagnostic)?
                .try_as_basic_value()
                .basic()
                .expect("entry returns a value");
            builder
                .build_return(Some(&result))
                .map_err(compiler_diagnostic)?;
        }
        Ok(())
    }

    fn predeclare_checked_bindings(
        &mut self,
        owner: EmissionOwner,
        items: &[crate::ItemId],
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<()> {
        for &id in items {
            let Some(item) = self.view.item(owner, id) else {
                continue;
            };
            let LoweredItemKind::Binding(binding) = &item.kind else {
                continue;
            };
            let Some(state_only) = binding.predeclare_state_only else {
                continue;
            };
            let Some(symbol) = binding.symbol else {
                continue;
            };
            if environment.binding_cells.contains_key(&symbol) {
                continue;
            }
            let span = item.origin.span.clone();
            let (cell, state) = if state_only {
                let state = self
                    .backend
                    .builder
                    .build_malloc(self.backend.context.i8_type(), "binding.state.cell")
                    .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
                self.backend
                    .register_gc_root_region(state, 1, span.clone())?;
                (state, state)
            } else {
                let cell_type = self.binding_cell_type(owner, symbol)?;
                let cell = self
                    .backend
                    .builder
                    .build_malloc(cell_type, "binding.cell")
                    .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
                self.backend.register_gc_root_region(
                    cell,
                    self.backend.target_data.get_store_size(&cell_type),
                    span.clone(),
                )?;
                let state = self
                    .backend
                    .builder
                    .build_struct_gep(cell_type, cell, 1, "binding.state")
                    .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
                (cell, state)
            };
            self.backend
                .builder
                .build_store(state, self.backend.context.i8_type().const_zero())
                .map_err(|error| Diagnostic::new(span, error.to_string()))?;
            environment.binding_cells.insert(symbol, cell);
        }
        Ok(())
    }

    fn emit_block(
        &mut self,
        owner: EmissionOwner,
        id: BlockId,
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let block = self.view.block(owner, id).ok_or_else(|| {
            Diagnostic::new(staple_syntax::Span::Compiler, "missing lowered block")
        })?;
        // Every binding the block introduces is owned until the block's normal
        // exit.
        let owned_before = environment.owned_order.len();
        let span = block.origin.span.clone();
        let items = block.items.clone();
        let result = block.result;
        let initializer_root = matches!(owner, EmissionOwner::Initializer(initializer_id)
            if self.view.initializer(initializer_id).is_some_and(|initializer| initializer.body == id));
        if !initializer_root {
            self.predeclare_checked_bindings(owner, &items, environment)?;
        }
        for item in items {
            self.emit_item(owner, item, environment)?;
            if environment.returned {
                return Ok(self.backend.unit_value());
            }
        }
        let value = match result {
            Some(expression) => self.emit_expression(owner, expression, environment)?,
            None => self.backend.unit_value(),
        };
        if !environment.returned {
            self.drop_owned_since(environment, owned_before, &span)?;
        }
        Ok(value)
    }

    fn emit_item(
        &mut self,
        owner: EmissionOwner,
        id: crate::ItemId,
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<()> {
        let item = self
            .view
            .item(owner, id)
            .ok_or_else(|| Diagnostic::new(staple_syntax::Span::Compiler, "missing lowered item"))?
            .clone();
        let unimplemented = |family| {
            Diagnostic::new(
                item.origin.span.clone(),
                format!(
                    "lowered emitter: internal invariant violated: {family} is missing or malformed"
                ),
            )
        };
        let item_span = item.origin.span.clone();
        match item.kind {
            LoweredItemKind::Binding(binding) => {
                if binding.compile_time_only {
                    return Ok(());
                }
                // The storage-only part of a generic binding records state 1
                // then 2 and evaluates nothing; a valued binding records state
                // 1, evaluates, stores a module global when the symbol owns one
                // (a nested local stays in the environment), then records state
                // 2.
                if binding.generic {
                    if let Some(symbol) = binding.symbol {
                        self.store_local_initialization_state(
                            owner,
                            environment,
                            symbol,
                            1,
                            &item.origin.span,
                        )?;
                        self.store_local_initialization_state(
                            owner,
                            environment,
                            symbol,
                            2,
                            &item.origin.span,
                        )?;
                        self.store_initialization_state(symbol, 1)?;
                        self.store_initialization_state(symbol, 2)?;
                    }
                    return Ok(());
                }
                let Some(value_id) = binding.value else {
                    return Ok(());
                };
                if let Some(symbol) = binding.symbol {
                    if binding.cell {
                        // The cell is allocated before the state-1 store and
                        // the value evaluation.
                        self.allocate_binding_cell(owner, environment, symbol, &item.origin.span)?;
                    }
                    self.store_local_initialization_state(
                        owner,
                        environment,
                        symbol,
                        1,
                        &item.origin.span,
                    )?;
                    self.store_initialization_state(symbol, 1)?;
                }
                // A derived binding is created from its evaluator thunk, not
                // by evaluating the source initializer; a local cell or the
                // module global receives the output through the create call.
                if binding.derived {
                    let symbol = binding
                        .symbol
                        .ok_or_else(|| unimplemented("derived binding"))?;
                    let operation = binding
                        .reactive
                        .ok_or_else(|| unimplemented("derived binding"))?;
                    let (value_slot, metadata_slot) =
                        if let Some(cell) = environment.binding_cells.get(&symbol).copied() {
                            let cell_type = self.binding_cell_type(owner, symbol)?;
                            let value_slot = self
                                .backend
                                .builder
                                .build_struct_gep(cell_type, cell, 0, "derived.value")
                                .map_err(compiler_diagnostic)?;
                            let metadata_slot = self
                                .backend
                                .builder
                                .build_struct_gep(cell_type, cell, 2, "derived.metadata")
                                .map_err(compiler_diagnostic)?;
                            (value_slot, metadata_slot)
                        } else if let Some(global) = self.storage.get(&symbol).copied() {
                            let metadata = self
                                .derived_metadata
                                .get(&symbol)
                                .copied()
                                .ok_or_else(|| unimplemented("derived binding"))?;
                            (global.as_pointer_value(), metadata.as_pointer_value())
                        } else {
                            return Err(unimplemented("derived binding"));
                        };
                    self.emit_derived_create(
                        owner,
                        operation,
                        value_slot,
                        metadata_slot,
                        environment,
                        &item.origin.span,
                    )?;
                    self.store_local_initialization_state(
                        owner,
                        environment,
                        symbol,
                        2,
                        &item.origin.span,
                    )?;
                    self.store_initialization_state(symbol, 2)?;
                    return Ok(());
                }
                let value = self.emit_expression(owner, value_id, environment)?;
                // A diverging value ends the block before any store.
                if environment.returned {
                    return Ok(());
                }
                if let Some(symbol) = binding.symbol {
                    // A module-level signal creates and records its signal
                    // between the value evaluation and the global store; a
                    // local signal cell already created it at allocation.
                    if binding.signal
                        && !environment.binding_cells.contains_key(&symbol)
                        && let Some(metadata) = self.signal_metadata.get(&symbol).copied()
                    {
                        let signal = self.emit_signal_create(&item.origin.span)?;
                        self.backend
                            .builder
                            .build_store(metadata.as_pointer_value(), signal)
                            .map_err(compiler_diagnostic)?;
                    }
                    if let Some(cell) = environment.binding_cells.get(&symbol).copied() {
                        let cell_type = self.binding_cell_type(owner, symbol)?;
                        let slot = self
                            .backend
                            .builder
                            .build_struct_gep(cell_type, cell, 0, "binding.value")
                            .map_err(compiler_diagnostic)?;
                        let value =
                            value_as_basic(value).ok_or_else(|| unimplemented("binding value"))?;
                        self.backend
                            .builder
                            .build_store(slot, value)
                            .map_err(compiler_diagnostic)?;
                        self.store_local_initialization_state(
                            owner,
                            environment,
                            symbol,
                            2,
                            &item.origin.span,
                        )?;
                    } else if let Some(global) = self.storage.get(&symbol) {
                        let value =
                            value_as_basic(value).ok_or_else(|| unimplemented("binding value"))?;
                        self.backend
                            .builder
                            .build_store(global.as_pointer_value(), value)
                            .map_err(compiler_diagnostic)?;
                        self.store_initialization_state(symbol, 2)?;
                    } else {
                        environment.locals.insert(symbol, value);
                        self.register_owned_binding(owner, environment, symbol, &item.origin.span)?;
                    }
                }
                Ok(())
            }
            LoweredItemKind::Expression(statement) => {
                // Evaluate the statement, then drop its result when one was
                // recorded (the `DiscardedResult` use record is the
                // discriminant).
                let value = self.emit_expression(owner, statement.expression, environment)?;
                if !environment.returned {
                    let value =
                        value_as_basic(value).ok_or_else(|| unimplemented("statement result"))?;
                    self.emit_drop_site(
                        owner,
                        crate::ArtifactUseSite::DiscardedResult(id),
                        DropSource::Value(value),
                        &item.origin.span,
                    )?;
                }
                Ok(())
            }
            LoweredItemKind::Return(item) => {
                if matches!(owner, EmissionOwner::Initializer(_)) {
                    return Err(unimplemented("initializer return"));
                }
                let value = self.emit_expression(owner, item.value, environment)?;
                if environment.returned {
                    return Ok(());
                }
                let value = value_as_basic(value).ok_or_else(|| unimplemented("return value"))?;
                // `return` disposes every reactive scope, closes every task
                // scope, then drops every owned binding before leaving the
                // function.
                self.dispose_reactive_scopes(environment, 0, &item_span)?;
                self.close_task_scopes(environment, 0)?;
                // Inside a `coro` body, `return` finishes the coroutine.
                if environment.coroutine.is_some() {
                    self.emit_coroutine_completion(value, environment, &item_span)?;
                } else {
                    self.drop_all_owned(environment, &item_span)?;
                    self.backend
                        .builder
                        .build_return(Some(&value))
                        .map_err(compiler_diagnostic)?;
                }
                environment.returned = true;
                Ok(())
            }
            LoweredItemKind::PatternBinding(binding) => {
                // Pattern-binding order: state 1, evaluate, bind, module-global
                // stores, state 2.
                self.store_pattern_initialization_state(owner, binding.pattern, 1)?;
                let value = self.emit_expression(owner, binding.value, environment)?;
                if environment.returned {
                    return Ok(());
                }
                if binding.propagating {
                    let value = value_as_basic(value).ok_or_else(|| {
                        Diagnostic::new(
                            item.origin.span.clone(),
                            "destructured value is not first-class",
                        )
                    })?;
                    self.emit_propagating_binding(owner, &binding, value, environment)?;
                    if binding.propagating {
                        return Ok(());
                    }
                    self.store_pattern_globals(owner, binding.pattern, environment)?;
                    return self.store_pattern_initialization_state(owner, binding.pattern, 2);
                }
                self.bind_pattern(owner, binding.pattern, value, environment)?;
                self.store_pattern_globals(owner, binding.pattern, environment)?;
                self.store_pattern_initialization_state(owner, binding.pattern, 2)
            }
            LoweredItemKind::Assignment(assignment) => {
                self.emit_assignment(owner, id, &assignment, environment)
            }
            LoweredItemKind::Break(break_item) => {
                let value = if let Some(expression) = break_item.value {
                    let value = self.emit_expression(owner, expression, environment)?;
                    if environment.returned {
                        return Ok(());
                    }
                    value_as_basic(value).ok_or_else(|| {
                        Diagnostic::new(
                            item.origin.span.clone(),
                            "loop result is not a first-class value",
                        )
                    })?
                } else {
                    value_as_basic(self.backend.unit_value()).ok_or_else(|| {
                        internal_invariant(
                            staple_syntax::Span::Compiler,
                            "Unit has an LLVM basic-value representation",
                        )
                    })?
                };
                let Some((exit, owned_before, reactive_before, tasks_before)) = environment
                    .loops
                    .iter()
                    .rev()
                    .find(|context| context.depth == break_item.loop_depth)
                    .map(|context| {
                        (
                            context.exit,
                            context.owned_before,
                            context.reactive_before,
                            context.tasks_before,
                        )
                    })
                else {
                    return Err(unimplemented("break target"));
                };
                // `break` disposes the reactive scopes, closes the task scopes,
                // and drops every binding owned since the loop's marks.
                self.dispose_reactive_scopes(environment, reactive_before, &item_span)?;
                self.close_task_scopes(environment, tasks_before)?;
                self.drop_owned_since(environment, owned_before, &item_span)?;
                self.backend
                    .builder
                    .build_unconditional_branch(exit)
                    .map_err(compiler_diagnostic)?;
                let predecessor = self.backend.builder.get_insert_block().ok_or_else(|| {
                    internal_invariant(
                        staple_syntax::Span::Compiler,
                        "break emission has a current LLVM block",
                    )
                })?;
                environment
                    .loops
                    .iter_mut()
                    .rev()
                    .find(|context| context.depth == break_item.loop_depth)
                    .ok_or_else(|| {
                        internal_invariant(
                            staple_syntax::Span::Compiler,
                            "break depth names an active loop context",
                        )
                    })?
                    .incoming
                    .push((value, predecessor));
                environment.returned = true;
                Ok(())
            }
            LoweredItemKind::Continue(item) => {
                let Some((header, owned_before, reactive_before, tasks_before)) = environment
                    .loops
                    .iter()
                    .rev()
                    .find(|context| context.depth == item.loop_depth)
                    .map(|context| {
                        (
                            context.header,
                            context.owned_before,
                            context.reactive_before,
                            context.tasks_before,
                        )
                    })
                else {
                    return Err(unimplemented("continue target"));
                };
                // `continue` disposes the reactive scopes, closes the task
                // scopes, and drops every binding owned since the loop's marks.
                self.dispose_reactive_scopes(environment, reactive_before, &item_span)?;
                self.close_task_scopes(environment, tasks_before)?;
                self.drop_owned_since(environment, owned_before, &item_span)?;
                self.backend
                    .builder
                    .build_unconditional_branch(header)
                    .map_err(compiler_diagnostic)?;
                environment.returned = true;
                Ok(())
            }
        }
    }

    fn bind_pattern(
        &mut self,
        owner: EmissionOwner,
        id: crate::PatternId,
        value: AnyValueEnum<'context>,
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<()> {
        let pattern = self
            .view
            .pattern(owner, id)
            .ok_or_else(|| {
                Diagnostic::new(staple_syntax::Span::Compiler, "missing lowered pattern")
            })?
            .clone();
        let unsupported = |family| {
            Diagnostic::new(
                pattern.origin.span.clone(),
                format!(
                    "lowered emitter: internal invariant violated: {family} is missing or malformed"
                ),
            )
        };
        let span = pattern.origin.span.clone();
        match &pattern.kind {
            LoweredPatternKind::Wildcard => {
                // A wildcard pattern drops the discarded subject when lowering
                // recorded a `WildcardDiscard` use.
                let value = value_as_basic(value).ok_or_else(|| unsupported("wildcard cleanup"))?;
                self.emit_drop_site(
                    owner,
                    crate::ArtifactUseSite::WildcardDiscard(id),
                    DropSource::Value(value),
                    &span,
                )
            }
            // A name-like pattern that selects a singleton binds nothing.
            LoweredPatternKind::Binding { symbol: None, .. } => Ok(()),
            LoweredPatternKind::Binding {
                symbol: Some(symbol),
                name,
                ..
            } => {
                // The emitter names every ordinary binding; singleton patterns
                // above bind no value. LLVM value names are not ABI symbols.
                if let Some(value) = value_as_basic(value) {
                    value.set_name(name);
                }
                self.bind_symbol(owner, *symbol, value, environment, &span)
            }
            LoweredPatternKind::Product { rest: true, .. } => {
                let Some(BasicValueEnum::StructValue(product)) = value_as_basic(value) else {
                    return Err(Diagnostic::new(
                        span,
                        "a product pattern with a rest element requires a product value",
                    ));
                };
                let positions = match &pattern.test.subject {
                    CheckedType::Product(subject) => subject.position_count(),
                    _ => return Err(unsupported("rest pattern subject")),
                };
                let Some((prefix, Some(rest))) = pattern.kind.split_product_rest() else {
                    return Err(unsupported("rest pattern"));
                };
                for (index, element) in prefix.iter().enumerate() {
                    let extracted =
                        self.backend
                            .extract_product_element(product, index, "pattern.element")?;
                    self.bind_pattern(owner, *element, extracted.as_any_value_enum(), environment)?;
                }
                let mut values = Vec::with_capacity(positions - prefix.len());
                for index in prefix.len()..positions {
                    values.push(self.backend.extract_product_element(
                        product,
                        index,
                        "pattern.rest",
                    )?);
                }
                let rest_type = self
                    .view
                    .pattern(owner, rest)
                    .map(|rest| rest.value_type.clone())
                    .unwrap_or(CheckedType::Error);
                let value = match (&rest_type, values.as_slice()) {
                    (CheckedType::Product(rest_type), _) => self
                        .backend
                        .build_checked_product_value(rest_type, &values, span)?,
                    (_, [only]) => *only,
                    _ => return Err(unsupported("rest pattern layout")),
                };
                self.bind_pattern(owner, rest, value.as_any_value_enum(), environment)
            }
            LoweredPatternKind::Product { elements, .. } => match elements.len() {
                0 => Ok(()),
                1 => self.bind_pattern(owner, elements[0], value, environment),
                _ => {
                    let Some(BasicValueEnum::StructValue(product)) = value_as_basic(value) else {
                        return Err(Diagnostic::new(
                            span,
                            "nested product pattern requires a product value",
                        ));
                    };
                    for (index, element) in elements.iter().enumerate() {
                        let extracted = self.backend.extract_product_element(
                            product,
                            index,
                            "pattern.element",
                        )?;
                        self.bind_pattern(
                            owner,
                            *element,
                            extracted.as_any_value_enum(),
                            environment,
                        )?;
                    }
                    Ok(())
                }
            },
            LoweredPatternKind::Nominal { argument, .. } => {
                // A nominal pattern loads the payload only for a `Shared` pattern;
                // every other nominal form binds its argument transparently.
                let value = if matches!(
                    pattern.test.identity,
                    crate::LoweredPatternIdentity::Shared | crate::LoweredPatternIdentity::Unique
                ) {
                    let payload = self
                        .view
                        .pattern(owner, *argument)
                        .map(|argument| argument.test.subject.clone())
                        .unwrap_or(CheckedType::Error);
                    if pattern.take_unique {
                        self.emit_unique_take(
                            owner,
                            crate::ArtifactUseSite::UniquePattern(id),
                            value,
                            &span,
                        )?
                    } else {
                        self.backend
                            .load_shared_payloads(
                                value,
                                std::slice::from_ref(&payload),
                                span.clone(),
                            )?
                            .as_any_value_enum()
                    }
                } else if let CheckedType::Wrapper { representation, .. } = &pattern.test.subject
                    && pattern.test.identity == crate::LoweredPatternIdentity::SyntaxNode
                {
                    // A boxed syntax node binds what its box holds, as a match
                    // arm does.
                    let Some(BasicValueEnum::PointerValue(pointer)) = value_as_basic(value) else {
                        return Err(unsupported("syntax node pattern value"));
                    };
                    let representation = self
                        .view
                        .pattern(owner, *argument)
                        .map(|argument| argument.test.subject.clone())
                        .unwrap_or_else(|| representation.as_ref().clone());
                    let representation_type = self.backend.compile_type(&representation)?;
                    self.backend
                        .load_syntax_node_representation(pointer, representation_type)?
                        .as_any_value_enum()
                } else {
                    value
                };
                self.bind_pattern(owner, *argument, value, environment)?;
                Ok(())
            }
            LoweredPatternKind::Literal { .. } => Ok(()),
            LoweredPatternKind::At {
                binding,
                pattern: nested,
            } => {
                self.bind_pattern(owner, *binding, value, environment)?;
                self.bind_pattern(owner, *nested, value, environment)
            }
        }
    }

    /// Binds a pattern symbol. Parameter pointers retain the value in locals;
    /// mutable local symbols get a binding cell with initialized state, and
    /// other symbols are plain locals. Owned bindings register their cleanup.
    fn bind_symbol(
        &mut self,
        owner: EmissionOwner,
        symbol: SymbolId,
        value: AnyValueEnum<'context>,
        environment: &mut FunctionEnvironment<'context>,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<()> {
        if environment.parameter_pointers.contains_key(&symbol) {
            environment.locals.insert(symbol, value);
            return Ok(());
        }
        let mutable = self
            .view
            .symbol(symbol)
            .is_some_and(|symbol| symbol.mutable_storage)
            && !self.storage.contains_key(&symbol);
        if mutable {
            let cell = self.allocate_binding_cell(owner, environment, symbol, span)?;
            let cell_type = self.binding_cell_type(owner, symbol)?;
            let slot = self
                .backend
                .builder
                .build_struct_gep(cell_type, cell, 0, "binding.value")
                .map_err(compiler_diagnostic)?;
            let value = value_as_basic(value)
                .ok_or_else(|| Diagnostic::new(span.clone(), "pattern value is not storable"))?;
            self.backend
                .builder
                .build_store(slot, value)
                .map_err(compiler_diagnostic)?;
            return self.store_local_initialization_state(owner, environment, symbol, 2, span);
        }
        environment.locals.insert(symbol, value);
        self.register_owned_binding(owner, environment, symbol, span)
    }

    /// After a module-level pattern binding has bound its symbols, write each
    /// symbol's local value into its module global.
    fn store_pattern_globals(
        &mut self,
        owner: EmissionOwner,
        pattern: PatternId,
        environment: &FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<()> {
        let Some(record) = self.view.pattern(owner, pattern).cloned() else {
            return Ok(());
        };
        match record.kind {
            LoweredPatternKind::Binding {
                symbol: Some(symbol),
                ..
            } => {
                let Some(global) = self.storage.get(&symbol) else {
                    return Ok(());
                };
                let value = environment.locals.get(&symbol).copied().ok_or_else(|| {
                    Diagnostic::new(record.origin.span.clone(), "unbound destructuring pattern")
                })?;
                let value = value_as_basic(value).ok_or_else(|| {
                    Diagnostic::new(record.origin.span.clone(), "pattern value is not storable")
                })?;
                self.backend
                    .builder
                    .build_store(global.as_pointer_value(), value)
                    .map_err(compiler_diagnostic)?;
                Ok(())
            }
            LoweredPatternKind::At {
                binding,
                pattern: nested,
            } => {
                self.store_pattern_globals(owner, binding, environment)?;
                self.store_pattern_globals(owner, nested, environment)
            }
            LoweredPatternKind::Product { elements, .. } => {
                for element in elements {
                    self.store_pattern_globals(owner, element, environment)?;
                }
                Ok(())
            }
            LoweredPatternKind::Nominal { argument, .. } => {
                self.store_pattern_globals(owner, argument, environment)
            }
            LoweredPatternKind::Wildcard | LoweredPatternKind::Literal { .. } => Ok(()),
            LoweredPatternKind::Binding { symbol: None, .. } => Ok(()),
        }
    }

    /// Write the module
    /// initialization state of every symbol a pattern binds.
    fn store_pattern_initialization_state(
        &mut self,
        owner: EmissionOwner,
        pattern: PatternId,
        state: u64,
    ) -> CodeGenerationResult<()> {
        let Some(record) = self.view.pattern(owner, pattern).cloned() else {
            return Ok(());
        };
        match record.kind {
            LoweredPatternKind::Binding {
                symbol: Some(symbol),
                ..
            } => self.store_initialization_state(symbol, state),
            LoweredPatternKind::At {
                binding,
                pattern: nested,
            } => {
                self.store_pattern_initialization_state(owner, binding, state)?;
                self.store_pattern_initialization_state(owner, nested, state)
            }
            LoweredPatternKind::Product { elements, .. } => {
                for element in elements {
                    self.store_pattern_initialization_state(owner, element, state)?;
                }
                Ok(())
            }
            LoweredPatternKind::Nominal { argument, .. } => {
                self.store_pattern_initialization_state(owner, argument, state)
            }
            LoweredPatternKind::Wildcard | LoweredPatternKind::Literal { .. } => Ok(()),
            LoweredPatternKind::Binding { symbol: None, .. } => Ok(()),
        }
    }

    fn emit_expression(
        &mut self,
        owner: EmissionOwner,
        id: ExpressionId,
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let expression = self
            .view
            .expression(owner, id)
            .ok_or_else(|| {
                Diagnostic::new(staple_syntax::Span::Compiler, "missing lowered expression")
            })?
            .clone();
        let value = self.emit_expression_value(owner, id, &expression, environment)?;
        // A diverged body releases moved ownership and returns without
        // coercing.
        if environment.returned {
            self.release_moved_ownership(owner, environment, &expression)?;
            return Ok(value);
        }
        // An expression of type `Never` (or one coerced from `Never`) ends the
        // block. The `unreachable` instruction precedes the moved-ownership
        // release.
        let diverges = expression.value_type == CheckedType::Never
            || expression
                .coercion
                .as_ref()
                .is_some_and(|coercion| coercion.source == CheckedType::Never)
            // A call whose own result is `Never` diverges even when its
            // surrounding expression was checked at the expected type.
            || match &expression.kind {
                LoweredExpressionKind::Call(call) => self
                    .view
                    .call(owner, *call)
                    .is_some_and(|call| call.result_type == CheckedType::Never),
                _ => false,
            };
        if diverges {
            self.backend
                .builder
                .build_unreachable()
                .map_err(compiler_diagnostic)?;
            environment.returned = true;
            self.release_moved_ownership(owner, environment, &expression)?;
            return Ok(value);
        }
        // Apply the recorded coercion plan. Lowering already selected the
        // alternatives, so emission never re-selects one.
        let instantiation = match (&expression.coercion, &expression.coercion_plan) {
            (Some(coercion), Some(plan)) => plan.split_instantiation(&coercion.target),
            _ => None,
        };
        // A polymorphic value is instantiated (or adapted) first; any wrapper
        // introduction or sum injection then applies to the produced closure.
        let (value, coercion_plan) = match (&expression.coercion, instantiation) {
            (Some(_), Some((leaf, _, rest))) => {
                let types = match leaf {
                    crate::LoweredCoercionPlan::Instantiate { types } => types.as_slice(),
                    _ => &[],
                };
                let instantiated =
                    self.emit_instantiation(owner, id, value, types, &expression.origin.span)?;
                (instantiated, Some(rest))
            }
            _ => (value, expression.coercion_plan.clone()),
        };
        let produced = match (&expression.coercion, &expression.coercion_plan) {
            (Some(coercion), Some(plan)) => plan
                .split_instantiation(&coercion.target)
                .map(|(_, produced, _)| produced),
            _ => None,
        };
        let value = match (&expression.coercion, &coercion_plan) {
            (Some(coercion), Some(plan)) => self.emit_coercion(
                value,
                produced.as_ref().unwrap_or(&coercion.source),
                &coercion.target,
                plan,
                &expression.origin.span,
            )?,
            (Some(_), None) => {
                return Err(Diagnostic::new(
                    expression.origin.span.clone(),
                    "lowered emitter: coercion",
                ));
            }
            (None, _) => value,
        };
        self.release_moved_ownership(owner, environment, &expression)?;
        Ok(value)
    }

    /// Compile expression's `release_moved_ownership`: clear the
    /// live flag of every moved owned value, then the initialization state of
    /// every symbol the expression moved out of a binding cell.
    fn release_moved_ownership(
        &mut self,
        owner: EmissionOwner,
        environment: &mut FunctionEnvironment<'context>,
        expression: &crate::LoweredExpression,
    ) -> CodeGenerationResult<()> {
        for symbol in &expression.moved_symbols {
            if let Some(record) = environment.owned.get(symbol)
                && let Some(live) = record.live
            {
                self.backend
                    .builder
                    .build_store(live, self.backend.context.bool_type().const_zero())
                    .map_err(compiler_diagnostic)?;
            }
            self.clear_parameter_live(environment, *symbol)?;
            // Clear the binding cell's state for a symbol with mutable storage
            // and for a coroutine frame binding. Completion drops live frame
            // cells, so a moved-out frame binding must read as uninitialized;
            // otherwise the completion or cancel drop would drop it twice.
            let frame_binding = environment
                .coroutine
                .as_ref()
                .is_some_and(|coroutine| coroutine.frame_bindings.contains(symbol));
            if frame_binding
                || self
                    .view
                    .symbol(*symbol)
                    .is_some_and(|symbol| symbol.mutable_storage)
            {
                self.store_local_initialization_state(
                    owner,
                    environment,
                    *symbol,
                    0,
                    &expression.origin.span,
                )?;
            }
        }
        Ok(())
    }

    /// Executes a recorded coercion plan. Source and target types follow the
    /// plan's recursive payload projections so nested layouts stay in lockstep.
    fn emit_coercion(
        &mut self,
        value: AnyValueEnum<'context>,
        source: &CheckedType,
        target: &CheckedType,
        plan: &crate::LoweredCoercionPlan,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        match plan {
            crate::LoweredCoercionPlan::Identity => Ok(value),
            crate::LoweredCoercionPlan::Instantiate { .. }
            | crate::LoweredCoercionPlan::AdaptScheme { .. } => Err(Diagnostic::new(
                span.clone(),
                "polymorphic value adapters are emitted with their expression",
            )),
            crate::LoweredCoercionPlan::Wrap { payload } => {
                // A wrapper shares its representation's runtime value.
                let Some(representation) =
                    crate::typecheck::implicit_wrapper_representation(target)
                else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "invalid `from` coercion target",
                    ));
                };
                self.emit_coercion(value, source, representation, payload, span)
            }
            crate::LoweredCoercionPlan::SumInject {
                alternative,
                payload,
            } => {
                let CheckedType::Sum(target_sum) = target else {
                    return Err(Diagnostic::new(span.clone(), "invalid sum coercion target"));
                };
                let storage = self.backend.begin_sum_storage(target_sum, span)?;
                let target_alternative = &target_sum.alternatives[*alternative];
                let value = self.emit_coercion(value, source, target_alternative, payload, span)?;
                self.backend.store_sum_payload(
                    value,
                    target_alternative,
                    *alternative,
                    &storage.storage,
                    span.clone(),
                )?;
                self.backend.load_sum_storage(&storage, span)
            }
            crate::LoweredCoercionPlan::SumWiden { arms } => {
                let CheckedType::Sum(source_sum) = source else {
                    return Err(Diagnostic::new(span.clone(), "invalid sum coercion source"));
                };
                let CheckedType::Sum(target_sum) = target else {
                    return Err(Diagnostic::new(span.clone(), "invalid sum coercion target"));
                };
                let storage = self.backend.begin_sum_storage(target_sum, span)?;
                let Some(BasicValueEnum::StructValue(source_value)) = value_as_basic(value) else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "sum value has an invalid representation",
                    ));
                };
                let source_tag = self.backend.build_sum_tag(source_value, "sum.source.tag")?;
                let function = self
                    .backend
                    .builder
                    .get_insert_block()
                    .and_then(|block| block.get_parent())
                    .ok_or_else(|| {
                        Diagnostic::new(span.clone(), "sum coercion is not in a function")
                    })?;
                let merge = self
                    .backend
                    .context
                    .append_basic_block(function, "sum.coerce.done");
                let cases = source_sum
                    .alternatives
                    .iter()
                    .enumerate()
                    .map(|(index, _)| {
                        (
                            self.backend
                                .context
                                .i32_type()
                                .const_int(index as u64, false),
                            self.backend
                                .context
                                .append_basic_block(function, "sum.coerce.case"),
                        )
                    })
                    .collect::<Vec<_>>();
                self.backend
                    .builder
                    .build_switch(source_tag, merge, &cases)
                    .map_err(compiler_diagnostic)?;
                for (source_index, alternative) in source_sum.alternatives.iter().enumerate() {
                    self.backend.builder.position_at_end(cases[source_index].1);
                    let Some(arm) = arms.get(source_index).and_then(Option::as_ref) else {
                        // Propagating bindings narrow away their selected
                        // success tag before widening the residual variants.
                        self.backend
                            .builder
                            .build_unreachable()
                            .map_err(compiler_diagnostic)?;
                        continue;
                    };
                    let payload = self.backend.extract_sum_alternative(
                        source_value,
                        source_sum,
                        source_index,
                        span.clone(),
                    )?;
                    let target_alternative = &target_sum.alternatives[arm.target];
                    let payload = self.emit_coercion(
                        payload.as_any_value_enum(),
                        alternative,
                        target_alternative,
                        &arm.payload,
                        span,
                    )?;
                    self.backend.store_sum_payload(
                        payload,
                        target_alternative,
                        arm.target,
                        &storage.storage,
                        span.clone(),
                    )?;
                    self.backend
                        .builder
                        .build_unconditional_branch(merge)
                        .map_err(compiler_diagnostic)?;
                }
                self.backend.builder.position_at_end(merge);
                self.backend.load_sum_storage(&storage, span)
            }
        }
    }

    fn emit_expression_value(
        &mut self,
        owner: EmissionOwner,
        id: ExpressionId,
        expression: &crate::LoweredExpression,
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        match &expression.kind {
            LoweredExpressionKind::Integer(integer) => Ok(self
                .backend
                .compile_integer_type(integer.integer_type)
                .const_int(integer.value, false)
                .into()),
            LoweredExpressionKind::Float(float) => Ok(self
                .backend
                .compile_float_type(float.float_type)
                .const_float(float.value)
                .into()),
            LoweredExpressionKind::Block(block) => self.emit_block(owner, *block, environment),
            LoweredExpressionKind::Name(name) => {
                // A singleton name produces the unit value before any storage
                // read.
                if name.singleton.is_some() {
                    return Ok(self.backend.unit_value());
                }
                if let Some(reactive) = name.reactive {
                    let operation =
                        self.view
                            .reactive_operation(owner, reactive)
                            .ok_or_else(|| {
                                Diagnostic::new(
                                    expression.origin.span.clone(),
                                    "missing reactive read record",
                                )
                            })?;
                    match operation.kind {
                        // A signal or derived read tracks its dependency
                        // through `load_symbol_value`, using the recorded
                        // layout.
                        LoweredReactiveOperationKind::SignalRead { .. }
                        | LoweredReactiveOperationKind::DerivedRead { .. } => {}
                        LoweredReactiveOperationKind::SignalCreate { .. }
                        | LoweredReactiveOperationKind::SignalNotify { .. }
                        | LoweredReactiveOperationKind::DerivedCreate { .. }
                        | LoweredReactiveOperationKind::Scope
                        | LoweredReactiveOperationKind::Reaction { .. }
                        | LoweredReactiveOperationKind::Batch { .. }
                        | LoweredReactiveOperationKind::Until { .. }
                        | LoweredReactiveOperationKind::Snapshot => {
                            return Err(Diagnostic::new(
                                expression.origin.span.clone(),
                                "invalid reactive read record",
                            ));
                        }
                    }
                }
                // A name read checks the state whenever the read requires one
                // or the symbol has mutable storage. The load reads the
                // recorded uncoerced representation; `emit_expression` applies
                // the coercion afterward.
                self.load_symbol_value(
                    owner,
                    name.symbol,
                    name.requires_initialization_check || name.mutable,
                    expression
                        .coercion
                        .as_ref()
                        .map_or(&expression.value_type, |coercion| &coercion.source),
                    &expression.origin.span,
                    environment,
                )
            }
            LoweredExpressionKind::Deferred(_) => Err(Diagnostic::new(
                expression.origin.span.clone(),
                "internal invariant: deferred expression reached lowered emission",
            )),
            LoweredExpressionKind::String(string) => {
                // Literal emission uses the common String builder.
                Ok(self
                    .backend
                    .build_string_literal(&string.value)
                    .as_any_value_enum())
            }
            LoweredExpressionKind::CString(string) => {
                let text =
                    std::str::from_utf8(&string.bytes[..string.bytes.len() - 1]).map_err(|_| {
                        Diagnostic::new(expression.origin.span.clone(), "invalid C string payload")
                    })?;
                self.backend
                    .build_owned_c_string(text, expression.origin.span.clone())
            }
            LoweredExpressionKind::Access(access) => {
                self.emit_access(owner, id, expression, access, environment)
            }
            LoweredExpressionKind::SyntaxClone { value } => {
                self.emit_expression(owner, *value, environment)
            }
            LoweredExpressionKind::SyntaxOrigin { value } => {
                let value_expression = self
                    .view
                    .expression(owner, *value)
                    .ok_or_else(|| {
                        Diagnostic::new(
                            expression.origin.span.clone(),
                            "missing syntax origin operand",
                        )
                    })?
                    .clone();
                let CheckedType::Wrapper { representation, .. } = &value_expression.value_type
                else {
                    return Err(Diagnostic::new(
                        expression.origin.span.clone(),
                        "syntax origin operand is not a boxed node",
                    ));
                };
                let representation_type = self.backend.compile_type(representation)?;
                let value = self.emit_expression(owner, *value, environment)?;
                let Some(BasicValueEnum::PointerValue(pointer)) = value_as_basic(value) else {
                    return Err(Diagnostic::new(
                        expression.origin.span.clone(),
                        "syntax origin operand is not a node pointer",
                    ));
                };
                self.backend
                    .load_syntax_node_origin(pointer, representation_type)
                    .map(|origin| origin.as_any_value_enum())
            }
            LoweredExpressionKind::SyntaxIdentSpelling { value } => {
                self.emit_expression(owner, *value, environment)
            }
            LoweredExpressionKind::SyntaxWithOrigin { value, origin } => {
                let value_expression = self
                    .view
                    .expression(owner, *value)
                    .ok_or_else(|| {
                        Diagnostic::new(
                            expression.origin.span.clone(),
                            "missing syntax node operand",
                        )
                    })?
                    .clone();
                let CheckedType::Wrapper { representation, .. } = &value_expression.value_type
                else {
                    return Err(Diagnostic::new(
                        expression.origin.span.clone(),
                        "syntax node operand is not a boxed node",
                    ));
                };
                let representation_type = self.backend.compile_type(representation)?;
                let value = self.emit_expression(owner, *value, environment)?;
                let Some(BasicValueEnum::PointerValue(pointer)) = value_as_basic(value) else {
                    return Err(Diagnostic::new(
                        expression.origin.span.clone(),
                        "syntax node operand is not a node pointer",
                    ));
                };
                let origin = self.emit_expression(owner, *origin, environment)?;
                let Some(origin) = value_as_basic(origin) else {
                    return Err(Diagnostic::new(
                        expression.origin.span.clone(),
                        "syntax origin is not a handle",
                    ));
                };
                let BasicValueEnum::IntValue(origin) = origin else {
                    return Err(Diagnostic::new(
                        expression.origin.span.clone(),
                        "syntax origin is not an integer",
                    ));
                };
                self.backend
                    .build_syntax_node_with_origin(
                        pointer,
                        representation_type,
                        origin,
                        expression.origin.span.clone(),
                    )
                    .map(|pointer| pointer.as_any_value_enum())
            }
            LoweredExpressionKind::Product(product) => {
                self.emit_product(owner, expression, product, environment)
            }
            LoweredExpressionKind::RepeatedProduct(repeated) => {
                self.emit_repeated_product(owner, expression, repeated, environment)
            }
            // Type ascription is transparent: emit the operand and let this
            // expression's own header coercion apply in `emit_expression`.
            LoweredExpressionKind::TypeAscription(ascription) => {
                self.emit_expression(owner, ascription.value, environment)
            }
            LoweredExpressionKind::Logical(logical) => {
                self.emit_logical(owner, expression, logical, environment)
            }
            LoweredExpressionKind::Loop(loop_) => {
                self.emit_loop(owner, id, expression, loop_, environment)
            }
            LoweredExpressionKind::Match(match_) => {
                self.emit_match(owner, expression, match_, environment)
            }
            LoweredExpressionKind::Index(index) => {
                self.emit_index(owner, id, expression, index, environment)
            }
            LoweredExpressionKind::StringTemplate(template) => {
                self.emit_string_template(owner, id, expression, template, environment)
            }
            LoweredExpressionKind::Call(call) => self.emit_call(owner, *call, environment),
            LoweredExpressionKind::CallableValue(callable) => {
                self.emit_callable_value(owner, *callable, environment)
            }
            LoweredExpressionKind::Resource(use_id) => {
                self.emit_resource_read(owner, *use_id, environment)
            }
            LoweredExpressionKind::With(with_id) => self.emit_with(owner, *with_id, environment),
            LoweredExpressionKind::Coro(id) => {
                self.emit_coro(owner, *id, environment, &expression.origin.span)
            }
            LoweredExpressionKind::Await(id) => {
                self.emit_await(owner, *id, environment, &expression.origin.span)
            }
        }
    }

    /// Emits a structural access: load any Shared payload chain, then project the
    /// representation, scalar, product element, or bounds-checked slice element.
    /// Adapt a Staple closure to the collector's (payload, context) callback.
    /// The context is managed storage, so descriptor-bound environments survive
    /// collections for as long as their allocation does.
    fn install_gc_closure_finalizer(
        &self,
        payload: PointerValue<'context>,
        closure: inkwell::values::StructValue<'context>,
        signature: inkwell::types::FunctionType<'context>,
        dynamic: bool,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<()> {
        let pointer = self.backend.context.ptr_type(AddressSpace::default());
        let closure_type = closure.get_type();
        let size = self.backend.target_data.get_abi_size(&closure_type);
        let context = self.backend.build_gc_allocation(
            self.backend.size_type.const_int(size, false),
            "finalize.context",
            span.clone(),
        )?;
        self.backend
            .builder
            .build_store(context, closure)
            .map_err(compiler_diagnostic)?;
        let name = format!(
            "__staple_gc_finalizer_thunk.{}",
            self.backend.llvm_module.get_functions().count()
        );
        let callback_type = self
            .backend
            .context
            .void_type()
            .fn_type(&[pointer.into(), pointer.into()], false);
        let thunk =
            self.backend
                .llvm_module
                .add_function(&name, callback_type, Some(Linkage::Internal));
        let caller = self.backend.builder.get_insert_block();
        let entry = self.backend.context.append_basic_block(thunk, "entry");
        self.backend.builder.position_at_end(entry);
        let value = thunk.get_nth_param(0).unwrap().into_pointer_value();
        let saved = thunk.get_nth_param(1).unwrap().into_pointer_value();
        let closure = self
            .backend
            .builder
            .build_load(closure_type, saved, "finalize.closure")
            .map_err(compiler_diagnostic)?
            .into_struct_value();
        let code = self
            .backend
            .builder
            .build_extract_value(closure, 0, "finalize.code")
            .map_err(compiler_diagnostic)?
            .into_pointer_value();
        let environment = self
            .backend
            .builder
            .build_extract_value(closure, 1, "finalize.environment")
            .map_err(compiler_diagnostic)?
            .into_pointer_value();
        let arguments = if dynamic {
            let argument = self
                .backend
                .builder
                .build_alloca(pointer, "finalize.argument")
                .map_err(compiler_diagnostic)?;
            self.backend
                .builder
                .build_store(argument, value)
                .map_err(compiler_diagnostic)?;
            let unit = self.backend.compile_type(&CheckedType::empty_product())?;
            let result = self
                .backend
                .builder
                .build_alloca(unit, "finalize.result")
                .map_err(compiler_diagnostic)?;
            vec![environment.into(), result.into(), argument.into()]
        } else {
            vec![environment.into(), value.into()]
        };
        self.backend
            .builder
            .build_indirect_call(signature, code, &arguments, "")
            .map_err(compiler_diagnostic)?;
        self.backend
            .builder
            .build_return(None)
            .map_err(compiler_diagnostic)?;
        if let Some(caller) = caller {
            self.backend.builder.position_at_end(caller);
        }
        let setter_type = self
            .backend
            .context
            .void_type()
            .fn_type(&[pointer.into(), pointer.into(), pointer.into()], false);
        let setter = self
            .backend
            .llvm_module
            .get_function("__staple_gc_set_finalizer_context")
            .unwrap_or_else(|| {
                self.backend.llvm_module.add_function(
                    "__staple_gc_set_finalizer_context",
                    setter_type,
                    None,
                )
            });
        self.backend
            .builder
            .build_direct_call(
                setter,
                &[
                    payload.into(),
                    thunk.as_global_value().as_pointer_value().into(),
                    context.into(),
                ],
                "",
            )
            .map_err(compiler_diagnostic)?;
        Ok(())
    }

    fn emit_unique_take(
        &self,
        owner: EmissionOwner,
        site: crate::ArtifactUseSite,
        value: AnyValueEnum<'context>,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let function = self
            .instance_use_function(owner, site)
            .ok_or_else(|| Diagnostic::new(span.clone(), "missing Unique.into_inner instance"))?;
        let pointer = value_as_basic(value)
            .ok_or_else(|| Diagnostic::new(span.clone(), "invalid Unique value"))?;
        let null = self
            .backend
            .context
            .ptr_type(AddressSpace::default())
            .const_null();
        let call = self
            .backend
            .builder
            .build_direct_call(
                function,
                &[null.into(), pointer.into()],
                "unique.into_inner",
            )
            .map_err(compiler_diagnostic)?;
        Ok(call.try_as_basic_value().basic().map_or_else(
            || self.backend.unit_value(),
            |value| value.as_any_value_enum(),
        ))
    }

    fn emit_access(
        &mut self,
        owner: EmissionOwner,
        id: ExpressionId,
        expression: &crate::LoweredExpression,
        access: &crate::LoweredAccess,
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let span = &expression.origin.span;
        let base = self.emit_expression(owner, access.base, environment)?;
        if environment.returned {
            return Ok(self.backend.unit_value());
        }
        match &access.kind {
            crate::LoweredAccessKind::Representation { dereference } => {
                if dereference.is_empty() {
                    let base_type = self.access_base_type(owner, access.base, span)?;
                    self.syntax_node_contents(base, &base_type, span)
                } else {
                    if access.take_unique {
                        return self.emit_unique_take(
                            owner,
                            crate::ArtifactUseSite::UniqueAccess(id),
                            base,
                            span,
                        );
                    }
                    let payload =
                        self.backend
                            .load_shared_payloads(base, dereference, span.clone())?;
                    let payload_type = dereference.last().cloned().unwrap_or(CheckedType::Error);
                    self.syntax_node_contents(payload.as_any_value_enum(), &payload_type, span)
                }
            }
            // A scalar access is the value itself, dereference chain included,
            // or what a syntax node's box holds.
            crate::LoweredAccessKind::Scalar { dereference } => {
                if dereference.is_empty() {
                    let base_type = self.access_base_type(owner, access.base, span)?;
                    self.syntax_node_contents(base, &base_type, span)
                } else {
                    let payload =
                        self.backend
                            .load_shared_payloads(base, dereference, span.clone())?;
                    let payload_type = dereference.last().cloned().unwrap_or(CheckedType::Error);
                    self.syntax_node_contents(payload.as_any_value_enum(), &payload_type, span)
                }
            }
            crate::LoweredAccessKind::SyntaxNodeField { index, dereference } => {
                let value = if dereference.is_empty() {
                    value_as_basic(base)
                } else {
                    Some(
                        self.backend
                            .load_shared_payloads(base, dereference, span.clone())?,
                    )
                };
                let Some(BasicValueEnum::PointerValue(pointer)) = value else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "syntax node field access requires a node value",
                    ));
                };
                let representation = self
                    .view
                    .expression(owner, access.base)
                    .and_then(|base| match &base.value_type {
                        CheckedType::Wrapper { representation, .. } => {
                            Some(representation.as_ref().clone())
                        }
                        _ => None,
                    })
                    .ok_or_else(|| {
                        Diagnostic::new(
                            span.clone(),
                            "syntax node field access has no representation",
                        )
                    })?;
                let representation_type = self.backend.compile_type(&representation)?;
                let value = self
                    .backend
                    .load_syntax_node_representation(pointer, representation_type)?;
                let BasicValueEnum::StructValue(value) = value else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "syntax node representation is not a product",
                    ));
                };
                self.backend
                    .extract_product_element(value, *index, "syntax.node.element")
                    .map(|value| value.as_any_value_enum())
            }
            crate::LoweredAccessKind::Product { index, dereference } => {
                let value = if dereference.is_empty() {
                    value_as_basic(base)
                } else {
                    Some(
                        self.backend
                            .load_shared_payloads(base, dereference, span.clone())?,
                    )
                };
                let Some(BasicValueEnum::StructValue(value)) = value else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "element access requires a product value",
                    ));
                };
                self.backend
                    .extract_product_element(value, *index, "element")
                    .map(|value| value.as_any_value_enum())
            }
            crate::LoweredAccessKind::SharedBuffer { index, dereference } => {
                let value = if dereference.is_empty() {
                    value_as_basic(base)
                } else {
                    Some(
                        self.backend
                            .load_shared_payloads(base, dereference, span.clone())?,
                    )
                };
                let Some(BasicValueEnum::PointerValue(buffer)) = value else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "SharedBuffer has an invalid representation",
                    ));
                };
                let position = self.backend.size_type.const_int(*index as u64, false);
                let element_type = self.backend.compile_type(&expression.value_type)?;
                let pointer = self.backend.build_shared_buffer_get_shared(
                    buffer,
                    position,
                    element_type,
                    span.clone(),
                )?;
                self.backend
                    .builder
                    .build_load(element_type, pointer, "index.value")
                    .map(|value| value.as_any_value_enum())
                    .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))
            }
        }
    }

    /// Replays product steps in source order; later writes replace earlier slot
    /// values. Assembles the final field layout, collapsing one-element products.
    fn emit_product(
        &mut self,
        owner: EmissionOwner,
        expression: &crate::LoweredExpression,
        product: &crate::LoweredProduct,
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let span = &expression.origin.span;
        let long_spread = product.steps.iter().any(|step| match step {
            crate::LoweredProductStep::PositionalSpread { mappings, .. } => {
                mappings.len() >= MEMORY_SPREAD_LENGTH
            }
            crate::LoweredProductStep::NamedSpread { mappings, .. } => {
                mappings.len() >= MEMORY_SPREAD_LENGTH
            }
            _ => false,
        });
        if long_spread {
            return self.emit_product_in_memory(owner, expression, product, environment);
        }
        let mut slots: Vec<Option<BasicValueEnum<'context>>> = vec![None; product.fields.len()];
        for step in &product.steps {
            let (value, slot, spread) = match step {
                crate::LoweredProductStep::Positional { expression, slot } => (
                    self.emit_expression(owner, *expression, environment)?,
                    Some(*slot),
                    None,
                ),
                crate::LoweredProductStep::Designated {
                    expression, slot, ..
                } => (
                    self.emit_expression(owner, *expression, environment)?,
                    Some(*slot),
                    None,
                ),
                crate::LoweredProductStep::Default {
                    expression, slot, ..
                } => (
                    self.emit_expression(owner, *expression, environment)?,
                    Some(*slot),
                    None,
                ),
                crate::LoweredProductStep::PositionalSpread {
                    expression,
                    mappings,
                } => (
                    self.emit_expression(owner, *expression, environment)?,
                    None,
                    Some(
                        mappings
                            .iter()
                            .map(|mapping| (mapping.source, mapping.slot))
                            .collect::<Vec<_>>(),
                    ),
                ),
                crate::LoweredProductStep::NamedSpread {
                    expression,
                    mappings,
                } => (
                    self.emit_expression(owner, *expression, environment)?,
                    None,
                    Some(
                        mappings
                            .iter()
                            .map(|mapping| (mapping.source, mapping.slot))
                            .collect::<Vec<_>>(),
                    ),
                ),
            };
            if environment.returned {
                return Ok(self.backend.unit_value());
            }
            match (slot, spread) {
                (Some(slot), _) => {
                    slots[slot] = Some(value_as_basic(value).ok_or_else(|| {
                        Diagnostic::new(span.clone(), "product element is not a first-class value")
                    })?);
                }
                (None, Some(mappings)) => {
                    if mappings.is_empty() {
                        continue;
                    }
                    let Some(BasicValueEnum::StructValue(product_value)) = value_as_basic(value)
                    else {
                        return Err(Diagnostic::new(
                            span.clone(),
                            "product spread operand has an invalid representation",
                        ));
                    };
                    for (source, slot) in mappings {
                        let element = self.backend.extract_product_element(
                            product_value,
                            source,
                            "product.spread.element",
                        )?;
                        slots[slot] = Some(element);
                    }
                }
                (None, None) => {
                    return Err(internal_invariant(
                        span.clone(),
                        "product steps always place or spread",
                    ));
                }
            }
        }
        let values = slots
            .into_iter()
            .enumerate()
            .map(|(index, value)| {
                value.ok_or_else(|| {
                    Diagnostic::new(
                        staple_syntax::Span::Compiler,
                        format!("missing product element at position {index}"),
                    )
                })
            })
            .collect::<CodeGenerationResult<Vec<_>>>()?;
        Ok(self
            .backend
            .build_checked_product_value(&product.final_type, &values, span.clone())?
            .as_any_value_enum())
    }

    /// Builds a product with a long spread in a stack slot: single elements are
    /// stored and each contiguous spread range is copied with one `memcpy`
    /// per run it crosses, so spreading `(T ^ N)` costs no per-element code.
    fn emit_product_in_memory(
        &mut self,
        owner: EmissionOwner,
        expression: &crate::LoweredExpression,
        product: &crate::LoweredProduct,
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let span = &expression.origin.span;
        let final_type = crate::normalize_checked_product_runs(product.final_type.clone());
        let llvm = self.backend.compile_product_type(&final_type)?;
        let storage = self
            .backend
            .entry_builder()
            .build_alloca(llvm, "product.storage")
            .map_err(compiler_diagnostic)?;
        for step in &product.steps {
            let (operand, single, mappings) = match step {
                crate::LoweredProductStep::Positional { expression, slot }
                | crate::LoweredProductStep::Designated {
                    expression, slot, ..
                }
                | crate::LoweredProductStep::Default {
                    expression, slot, ..
                } => (*expression, Some(*slot), Vec::new()),
                crate::LoweredProductStep::PositionalSpread {
                    expression,
                    mappings,
                } => (
                    *expression,
                    None,
                    mappings
                        .iter()
                        .map(|mapping| (mapping.source, mapping.slot))
                        .collect(),
                ),
                crate::LoweredProductStep::NamedSpread {
                    expression,
                    mappings,
                } => (
                    *expression,
                    None,
                    mappings
                        .iter()
                        .map(|mapping| (mapping.source, mapping.slot))
                        .collect(),
                ),
            };
            let value = self.emit_expression(owner, operand, environment)?;
            if environment.returned {
                return Ok(self.backend.unit_value());
            }
            let value = value_as_basic(value).ok_or_else(|| {
                Diagnostic::new(span.clone(), "product element is not a first-class value")
            })?;
            if let Some(slot) = single {
                let pointer =
                    self.backend
                        .product_element_pointer(llvm, storage, slot, "product.slot")?;
                self.backend
                    .builder
                    .build_store(pointer, value)
                    .map_err(compiler_diagnostic)?;
                continue;
            }
            if mappings.is_empty() {
                continue;
            }
            let BasicValueEnum::StructValue(source) = value else {
                return Err(Diagnostic::new(
                    span.clone(),
                    "product spread operand has an invalid representation",
                ));
            };
            let source_type = source.get_type();
            let source_storage = self
                .backend
                .entry_builder()
                .build_alloca(source_type, "product.spread.storage")
                .map_err(compiler_diagnostic)?;
            self.backend
                .builder
                .build_store(source_storage, source)
                .map_err(compiler_diagnostic)?;
            self.copy_product_ranges(llvm, storage, source_type, source_storage, &mappings, span)?;
        }
        self.backend
            .builder
            .build_load(llvm, storage, "product.value")
            .map(|value| value.as_any_value_enum())
            .map_err(compiler_diagnostic)
    }

    /// Copies spread positions `(source, destination)` between two products in
    /// memory. Consecutive positions inside one LLVM field on both sides are
    /// laid out identically, so each such piece is one copy.
    fn copy_product_ranges(
        &self,
        destination_type: inkwell::types::StructType<'context>,
        destination: inkwell::values::PointerValue<'context>,
        source_type: inkwell::types::StructType<'context>,
        source: inkwell::values::PointerValue<'context>,
        mappings: &[(usize, usize)],
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<()> {
        // Positions left in the LLVM field that holds `position`, and that
        // field's element type.
        let field_rest = |ty: inkwell::types::StructType<'context>, position: usize| {
            let (field, index) = self.backend.product_field_position(ty, position)?;
            let field_type = ty.get_field_type_at_index(field)?;
            Some(match index {
                Some(index) => {
                    let array = field_type.into_array_type();
                    (array.len() - index, array.get_element_type())
                }
                None => (1, field_type),
            })
        };
        let out_of_range = || Diagnostic::new(span.clone(), "product spread is out of range");
        let mut index = 0;
        while index < mappings.len() {
            let (source_position, destination_position) = mappings[index];
            let mut length = 1;
            while index + length < mappings.len()
                && mappings[index + length]
                    == (source_position + length, destination_position + length)
            {
                length += 1;
            }
            let (source_rest, element) =
                field_rest(source_type, source_position).ok_or_else(out_of_range)?;
            let (destination_rest, destination_element) =
                field_rest(destination_type, destination_position).ok_or_else(out_of_range)?;
            if element != destination_element {
                return Err(Diagnostic::new(
                    span.clone(),
                    "product spread element layouts differ",
                ));
            }
            let piece = length
                .min(source_rest as usize)
                .min(destination_rest as usize);
            let from = self.backend.product_element_pointer(
                source_type,
                source,
                source_position,
                "product.spread.from",
            )?;
            let to = self.backend.product_element_pointer(
                destination_type,
                destination,
                destination_position,
                "product.spread.to",
            )?;
            let align = self.backend.target_data.get_abi_alignment(&element);
            let bytes = self.backend.target_data.get_abi_size(&element) * piece as u64;
            self.backend
                .builder
                .build_memcpy(
                    to,
                    align,
                    from,
                    align,
                    self.backend.size_type.const_int(bytes, false),
                )
                .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
            index += piece;
        }
        Ok(())
    }

    /// `(value ^ count)`. The emitter evaluates the element once
    /// and replicates it across the fixed arity, or returns it directly for
    /// the collapsed (arity one or symbolic) representation.
    fn emit_repeated_product(
        &mut self,
        owner: EmissionOwner,
        expression: &crate::LoweredExpression,
        repeated: &crate::LoweredRepeatedProduct,
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let value = self.emit_expression(owner, repeated.expression, environment)?;
        if environment.returned {
            return Ok(self.backend.unit_value());
        }
        let count = if repeated.collapsed {
            1
        } else {
            match repeated.count {
                crate::LoweredRepeatCount::Fixed(count) => count,
                crate::LoweredRepeatCount::Symbolic(_) => 1,
            }
        };
        if count == 1 {
            return Ok(value);
        }
        let value = value_as_basic(value).ok_or_else(|| {
            Diagnostic::new(
                expression.origin.span.clone(),
                "repeated product element has an invalid representation",
            )
        })?;
        let span = expression.origin.span.clone();
        if let CheckedType::Product(product) = &expression.value_type
            && let [run] = product.runs.as_slice()
            && run.count == crate::RunCount::Fixed(count)
            && count > 1
        {
            let product_type = self.backend.compile_product_type(product)?;
            let function = self
                .backend
                .builder
                .get_insert_block()
                .and_then(|block| block.get_parent())
                .ok_or_else(|| {
                    Diagnostic::new(span.clone(), "repeated product outside a function")
                })?;
            let storage = self
                .backend
                .entry_builder()
                .build_alloca(product_type, "repeated.product")
                .map_err(compiler_diagnostic)?;
            let array_pointer = self
                .backend
                .builder
                .build_struct_gep(product_type, storage, 0, "repeated.array")
                .map_err(compiler_diagnostic)?;
            let array_type = product_type
                .get_field_type_at_index(0)
                .expect("repeated run field")
                .into_array_type();
            let index_slot = self
                .backend
                .entry_builder()
                .build_alloca(self.backend.size_type, "repeated.index")
                .map_err(compiler_diagnostic)?;
            self.backend
                .builder
                .build_store(index_slot, self.backend.size_type.const_zero())
                .map_err(compiler_diagnostic)?;
            let check = self
                .backend
                .context
                .append_basic_block(function, "repeated.check");
            let body = self
                .backend
                .context
                .append_basic_block(function, "repeated.body");
            let done = self
                .backend
                .context
                .append_basic_block(function, "repeated.done");
            self.backend
                .builder
                .build_unconditional_branch(check)
                .map_err(compiler_diagnostic)?;
            self.backend.builder.position_at_end(check);
            let index = self
                .backend
                .builder
                .build_load(self.backend.size_type, index_slot, "repeated.index")
                .map_err(compiler_diagnostic)?
                .into_int_value();
            let remaining = self
                .backend
                .builder
                .build_int_compare(
                    inkwell::IntPredicate::ULT,
                    index,
                    self.backend.size_type.const_int(count as u64, false),
                    "repeated.remaining",
                )
                .map_err(compiler_diagnostic)?;
            self.backend
                .builder
                .build_conditional_branch(remaining, body, done)
                .map_err(compiler_diagnostic)?;
            self.backend.builder.position_at_end(body);
            let slot = unsafe {
                self.backend.builder.build_gep(
                    array_type,
                    array_pointer,
                    &[self.backend.size_type.const_zero(), index],
                    "repeated.slot",
                )
            }
            .map_err(compiler_diagnostic)?;
            self.backend
                .builder
                .build_store(slot, value)
                .map_err(compiler_diagnostic)?;
            let next = self
                .backend
                .builder
                .build_int_add(
                    index,
                    self.backend.size_type.const_int(1, false),
                    "repeated.next",
                )
                .map_err(compiler_diagnostic)?;
            self.backend
                .builder
                .build_store(index_slot, next)
                .map_err(compiler_diagnostic)?;
            self.backend
                .builder
                .build_unconditional_branch(check)
                .map_err(compiler_diagnostic)?;
            self.backend.builder.position_at_end(done);
            return self
                .backend
                .builder
                .build_load(product_type, storage, "repeated.value")
                .map_err(compiler_diagnostic)
                .map(|value| value.as_any_value_enum());
        }
        let values = vec![value; count];
        Ok(self
            .backend
            .build_product_value(&values, span)?
            .as_any_value_enum())
    }

    /// Constructs a formatter, writes literal parts, invokes each interpolation's
    /// bound Display or Debug method, then finishes the formatted String.
    fn emit_string_template(
        &mut self,
        owner: EmissionOwner,
        id: ExpressionId,
        expression: &crate::LoweredExpression,
        template: &crate::LoweredStringTemplate,
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let span = expression.origin.span.clone();
        let constructor = self.bound_function(
            owner,
            crate::LoweredBindingSite::FormattingConstructor(id),
            &span,
        )?;
        let formatter = self
            .backend
            .builder
            .build_direct_call(
                constructor,
                &[self.null_environment()],
                "template.formatter",
            )
            .map_err(compiler_diagnostic)?
            .try_as_basic_value()
            .unwrap_basic();
        let storage = self
            .backend
            .entry_builder()
            .build_alloca(formatter.get_type(), "template.formatter.storage")
            .map_err(compiler_diagnostic)?;
        self.backend
            .builder
            .build_store(storage, formatter)
            .map_err(compiler_diagnostic)?;
        let mut write = None;
        for (part_index, part) in template.parts.iter().enumerate() {
            match part {
                crate::LoweredStringTemplatePart::Literal(literal) => {
                    let write = match write {
                        Some(write) => write,
                        None => {
                            let function = self.bound_function(
                                owner,
                                crate::LoweredBindingSite::FormattingWrite(id),
                                &span,
                            )?;
                            write = Some(function);
                            function
                        }
                    };
                    self.backend.build_formatter_write_literal(
                        write,
                        storage.into(),
                        literal,
                        span.clone(),
                    )?;
                }
                crate::LoweredStringTemplatePart::Interpolation(interpolation) => {
                    let value =
                        self.emit_expression(owner, interpolation.expression, environment)?;
                    if environment.returned {
                        return Ok(self.backend.unit_value());
                    }
                    let value = value_as_basic(value).ok_or_else(|| {
                        Diagnostic::new(
                            span.clone(),
                            "interpolation value has no runtime representation",
                        )
                    })?;
                    let function = self.bound_function(
                        owner,
                        crate::LoweredBindingSite::Interpolation {
                            template: id,
                            part: part_index,
                        },
                        &span,
                    )?;
                    self.backend
                        .builder
                        .build_direct_call(
                            function,
                            &[self.null_environment(), value.into(), storage.into()],
                            "template.fmt",
                        )
                        .map_err(compiler_diagnostic)?;
                }
            }
        }
        let finish = self.bound_function(
            owner,
            crate::LoweredBindingSite::FormattingFinish(id),
            &span,
        )?;
        let formatter = self
            .backend
            .builder
            .build_load(formatter.get_type(), storage, "template.finished.formatter")
            .map_err(compiler_diagnostic)?;
        Ok(self
            .backend
            .builder
            .build_direct_call(
                finish,
                &[self.null_environment(), formatter.into()],
                "template.finish",
            )
            .map_err(compiler_diagnostic)?
            .try_as_basic_value()
            .unwrap_basic()
            .as_any_value_enum())
    }

    /// The declared function of one binding site: a direct instance or a
    /// structural artifact.
    fn bound_function(
        &self,
        owner: EmissionOwner,
        site: crate::LoweredBindingSite,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<FunctionValue<'context>> {
        let binding = self
            .view
            .binding(owner, site)
            .ok_or_else(|| Diagnostic::new(span.clone(), "lowered site has no binding"))?;
        match binding {
            crate::LoweredBoundTarget::Instance(instance) => self
                .instances
                .get(instance)
                .copied()
                .ok_or_else(|| Diagnostic::new(span.clone(), "bound instance is not declared")),
            crate::LoweredBoundTarget::Artifact(ordinal) => self
                .artifacts
                .get(ordinal)
                .and_then(|functions| functions.first())
                .copied()
                .ok_or_else(|| Diagnostic::new(span.clone(), "bound artifact is not declared")),
            LoweredBoundTarget::Route(_) | LoweredBoundTarget::Dictionary(_) => Err(
                Diagnostic::new(span.clone(), "bound site is not a function"),
            ),
        }
    }

    fn null_environment(&self) -> BasicMetadataValueEnum<'context> {
        self.backend
            .context
            .ptr_type(AddressSpace::default())
            .const_null()
            .into()
    }

    /// Emits a loop. Normal iteration drops its discarded result before the back
    /// edge; breaks contribute value-phi inputs. An unreachable exit emits unreachable.
    fn emit_loop(
        &mut self,
        owner: EmissionOwner,
        id: ExpressionId,
        expression: &crate::LoweredExpression,
        loop_: &crate::LoweredLoop,
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let span = expression.origin.span.clone();
        let function = self
            .backend
            .builder
            .get_insert_block()
            .and_then(|block| block.get_parent())
            .ok_or_else(|| Diagnostic::new(span.clone(), "loop is not in a function"))?;
        let header = self
            .backend
            .context
            .append_basic_block(function, "loop.body");
        let exit = self
            .backend
            .context
            .append_basic_block(function, "loop.exit");
        self.backend
            .builder
            .build_unconditional_branch(header)
            .map(|_| ())
            .map_err(compiler_diagnostic)?;
        self.backend.builder.position_at_end(header);
        environment.loops.push(LoopContext {
            depth: loop_.depth,
            header,
            exit,
            owned_before: environment.owned_order.len(),
            reactive_before: environment.reactive_scopes.len(),
            tasks_before: environment.task_scopes.len(),
            incoming: Vec::new(),
        });
        environment.returned = false;
        let value = self.emit_block(owner, loop_.body, environment)?;
        if !environment.returned {
            // A droppable body result is dropped before the back edge (the
            // `LoopBodyResult` use record).
            if loop_.drops_body_result {
                let value = value_as_basic(value).ok_or_else(|| {
                    Diagnostic::new(span.clone(), "loop body result is not first-class")
                })?;
                self.emit_drop_site(
                    owner,
                    crate::ArtifactUseSite::LoopBodyResult(id),
                    DropSource::Value(value),
                    &span,
                )?;
            }
            self.backend
                .builder
                .build_unconditional_branch(header)
                .map(|_| ())
                .map_err(compiler_diagnostic)?;
        }
        let context = environment.loops.pop().ok_or_else(|| {
            internal_invariant(
                staple_syntax::Span::Compiler,
                "loop context remains active until its body is emitted",
            )
        })?;
        self.backend.builder.position_at_end(exit);
        if context.incoming.is_empty() {
            self.backend
                .builder
                .build_unreachable()
                .map_err(compiler_diagnostic)?;
            environment.returned = true;
            return Ok(self.backend.unit_value());
        }
        environment.returned = false;
        let result_type = self.backend.compile_type(&loop_.result_type)?;
        Ok(self
            .backend
            .build_phi_value(result_type, &context.incoming, "loop.value")?
            .as_any_value_enum())
    }

    /// Evaluates the subject once and emits each arm's recorded pattern test.
    /// Divergent arms contribute no phi input; fall-through emits unreachable.
    fn emit_match(
        &mut self,
        owner: EmissionOwner,
        expression: &crate::LoweredExpression,
        match_: &crate::LoweredMatch,
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let span = expression.origin.span.clone();
        let subject = self.emit_expression(owner, match_.subject, environment)?;
        if environment.returned {
            return Ok(self.backend.unit_value());
        }
        let Some(subject) = value_as_basic(subject) else {
            return Err(Diagnostic::new(
                span.clone(),
                "match subject is not first-class",
            ));
        };
        let function = self
            .backend
            .builder
            .get_insert_block()
            .and_then(|block| block.get_parent())
            .ok_or_else(|| Diagnostic::new(span.clone(), "match is not in a function"))?;
        let merge_block = self
            .backend
            .context
            .append_basic_block(function, "match.merge");
        let mut incoming: Vec<(BasicValueEnum<'context>, BasicBlock<'context>)> = Vec::new();
        let branch_base = environment.clone();
        let mut continuing_state = None;
        let mut terminating_state = None;
        for arm in &match_.arms {
            environment.restore_local_state(&branch_base);
            let owned_before = environment.owned_order.len();
            let arm_block = self
                .backend
                .context
                .append_basic_block(function, "match.arm");
            let failure_block = self
                .backend
                .context
                .append_basic_block(function, "match.next");
            self.emit_match_pattern_branch(
                owner,
                arm.pattern,
                subject,
                arm_block,
                failure_block,
                environment,
            )?;
            self.backend.builder.position_at_end(arm_block);
            environment.returned = false;
            let value = self.emit_expression(owner, arm.body, environment)?;
            if !environment.returned {
                let value = value_as_basic(value).ok_or_else(|| {
                    Diagnostic::new(
                        arm.origin.span.clone(),
                        "match arm result is not first-class",
                    )
                })?;
                // The arm's pattern bindings and locals are dropped at the
                // arm's normal exit.
                self.drop_owned_since(environment, owned_before, &arm.origin.span)?;
                self.backend
                    .builder
                    .build_unconditional_branch(merge_block)
                    .map_err(compiler_diagnostic)?;
                let predecessor = self.backend.builder.get_insert_block().ok_or_else(|| {
                    internal_invariant(
                        staple_syntax::Span::Compiler,
                        "continuing match arm has a current LLVM block",
                    )
                })?;
                incoming.push((value, predecessor));
                continuing_state = Some(environment.clone());
            } else {
                Self::forget_owned_since(environment, owned_before);
                terminating_state = Some(environment.clone());
            }
            self.backend.builder.position_at_end(failure_block);
        }
        self.backend
            .builder
            .build_unreachable()
            .map_err(compiler_diagnostic)?;
        self.backend.builder.position_at_end(merge_block);
        if incoming.is_empty() {
            self.backend
                .builder
                .build_unreachable()
                .map_err(compiler_diagnostic)?;
            environment.returned = true;
            if let Some(state) = terminating_state {
                environment.restore_local_state(&state);
            }
            return Ok(self.backend.unit_value());
        }
        if let Some(state) = &continuing_state {
            environment.restore_local_state(state);
        }
        environment.returned = false;
        let result_type = self.backend.compile_type(&expression.value_type)?;
        Ok(self
            .backend
            .build_phi_value(result_type, &incoming, "match.value")?
            .as_any_value_enum())
    }

    /// Emits one match arm's recorded conditional test.
    /// Every decision comes from the lowered test plan; the emitter only
    /// builds the blocks, compares, and payload loads around them.
    #[allow(clippy::too_many_arguments)]
    fn emit_match_pattern_branch(
        &mut self,
        owner: EmissionOwner,
        pattern_id: PatternId,
        value: BasicValueEnum<'context>,
        success: BasicBlock<'context>,
        failure: BasicBlock<'context>,
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<()> {
        let pattern = self
            .view
            .pattern(owner, pattern_id)
            .ok_or_else(|| {
                Diagnostic::new(staple_syntax::Span::Compiler, "missing lowered pattern")
            })?
            .clone();
        let span = pattern.origin.span.clone();
        let subject = pattern.test.subject.clone();
        let sum_of_subject = |span: &staple_syntax::Span| match &subject {
            CheckedType::Sum(sum) => Ok(sum.clone()),
            _ => Err(Diagnostic::new(
                span.clone(),
                "checked match pattern has a non-sum value",
            )),
        };
        match &pattern.kind {
            crate::LoweredPatternKind::At {
                binding,
                pattern: nested,
            } => {
                self.bind_pattern(owner, *binding, value.as_any_value_enum(), environment)?;
                self.emit_match_pattern_branch(owner, *nested, value, success, failure, environment)
            }
            // A typed wildcard selects its alternative exactly like a typed
            // binding, then discards the payload instead of binding it.
            crate::LoweredPatternKind::Binding { .. } | crate::LoweredPatternKind::Wildcard => {
                if pattern.test.identity == crate::LoweredPatternIdentity::Singleton {
                    // A singleton sum test compares the tag; a singleton
                    // wrapper match succeeds unconditionally.
                    if let Some(index) = pattern.test.sum_alternative {
                        let sum = sum_of_subject(&span)?;
                        let Some(BasicValueEnum::StructValue(sum_value)) =
                            value_as_basic(value.into())
                        else {
                            return Err(Diagnostic::new(
                                span.clone(),
                                "sum match value has an invalid representation",
                            ));
                        };
                        let _ = sum;
                        let tag = self.backend.build_sum_tag(sum_value, "match.tag")?;
                        let matches = self.backend.build_sum_tag_compare(
                            tag,
                            index,
                            "match.singleton.tag",
                        )?;
                        self.backend
                            .builder
                            .build_conditional_branch(matches, success, failure)
                            .map(|_| ())
                            .map_err(compiler_diagnostic)
                    } else {
                        self.backend
                            .builder
                            .build_unconditional_branch(success)
                            .map(|_| ())
                            .map_err(compiler_diagnostic)
                    }
                } else if let Some(index) = pattern.test.sum_alternative {
                    let sum = sum_of_subject(&span)?;
                    let Some(BasicValueEnum::StructValue(sum_value)) = value_as_basic(value.into())
                    else {
                        return Err(Diagnostic::new(
                            span.clone(),
                            "sum match value has an invalid representation",
                        ));
                    };
                    let tag = self.backend.build_sum_tag(sum_value, "match.tag")?;
                    let selected = self.backend.context.append_basic_block(
                        success.get_parent().ok_or_else(|| {
                            internal_invariant(
                                staple_syntax::Span::Compiler,
                                "match block belongs to an LLVM function",
                            )
                        })?,
                        "match.typed.selected",
                    );
                    let matches =
                        self.backend
                            .build_sum_tag_compare(tag, index, "match.typed.tag")?;
                    self.backend
                        .builder
                        .build_conditional_branch(matches, selected, failure)
                        .map(|_| ())
                        .map_err(compiler_diagnostic)?;
                    self.backend.builder.position_at_end(selected);
                    let payload = self.backend.extract_sum_alternative(
                        sum_value,
                        &sum,
                        index,
                        span.clone(),
                    )?;
                    if let Some(refined) = &pattern.test.refined {
                        let BasicValueEnum::PointerValue(pointer) = payload else {
                            return Err(Diagnostic::new(
                                span.clone(),
                                "refined binding value is not a syntax node",
                            ));
                        };
                        let crate::CheckedType::Wrapper { representation, .. } =
                            &pattern.value_type
                        else {
                            return Err(Diagnostic::new(
                                span.clone(),
                                "refined binding has no wrapper representation",
                            ));
                        };
                        let representation_type = self.backend.compile_type(representation)?;
                        let spelling = self
                            .backend
                            .load_syntax_node_representation(pointer, representation_type)?;
                        let BasicValueEnum::PointerValue(spelling) = spelling else {
                            return Err(Diagnostic::new(
                                span.clone(),
                                "refined binding spelling is not a string",
                            ));
                        };
                        let function = success.get_parent().ok_or_else(|| {
                            internal_invariant(
                                staple_syntax::Span::Compiler,
                                "match block belongs to an LLVM function",
                            )
                        })?;
                        let matched = self
                            .backend
                            .context
                            .append_basic_block(function, "match.refined");
                        for (index, literal) in refined.iter().enumerate() {
                            let next = if index + 1 == refined.len() {
                                failure
                            } else {
                                self.backend
                                    .context
                                    .append_basic_block(function, "match.refined.next")
                            };
                            self.backend.build_string_literal_pattern_compare(
                                spelling,
                                literal,
                                matched,
                                next,
                                span.clone(),
                            )?;
                            self.backend.builder.position_at_end(next);
                        }
                        self.backend.builder.position_at_end(matched);
                        self.bind_pattern(
                            owner,
                            pattern_id,
                            payload.as_any_value_enum(),
                            environment,
                        )?;
                    } else {
                        self.bind_pattern(
                            owner,
                            pattern_id,
                            payload.as_any_value_enum(),
                            environment,
                        )?;
                    }
                    self.backend
                        .builder
                        .build_unconditional_branch(success)
                        .map(|_| ())
                        .map_err(compiler_diagnostic)
                } else {
                    self.bind_pattern(owner, pattern_id, value.as_any_value_enum(), environment)?;
                    self.backend
                        .builder
                        .build_unconditional_branch(success)
                        .map(|_| ())
                        .map_err(compiler_diagnostic)
                }
            }
            crate::LoweredPatternKind::Literal { .. } if pattern.test.scalar.is_some() => {
                let scalar = pattern.test.scalar.expect("checked scalar literal");
                let Some(BasicValueEnum::IntValue(value)) = value_as_basic(value.into()) else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "character match value has an invalid representation",
                    ));
                };
                self.backend
                    .build_scalar_literal_pattern_compare(value, scalar, success, failure)
            }
            crate::LoweredPatternKind::Literal { .. } => {
                let Some(bytes) = &pattern.test.literal else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "string pattern has no decoded literal",
                    ));
                };
                let Ok(literal) = std::str::from_utf8(bytes) else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "string pattern literal is not UTF-8",
                    ));
                };
                let value = if let Some(index) = pattern.test.sum_alternative {
                    let sum = sum_of_subject(&span)?;
                    let Some(BasicValueEnum::StructValue(sum_value)) = value_as_basic(value.into())
                    else {
                        return Err(Diagnostic::new(
                            span.clone(),
                            "sum match value has an invalid representation",
                        ));
                    };
                    let tag = self.backend.build_sum_tag(sum_value, "match.tag")?;
                    let selected = self.backend.context.append_basic_block(
                        success.get_parent().ok_or_else(|| {
                            internal_invariant(
                                staple_syntax::Span::Compiler,
                                "match block belongs to an LLVM function",
                            )
                        })?,
                        "match.string.selected",
                    );
                    let matches =
                        self.backend
                            .build_sum_tag_compare(tag, index, "match.string.tag")?;
                    self.backend
                        .builder
                        .build_conditional_branch(matches, selected, failure)
                        .map(|_| ())
                        .map_err(compiler_diagnostic)?;
                    self.backend.builder.position_at_end(selected);
                    self.backend
                        .extract_sum_alternative(sum_value, &sum, index, span.clone())?
                        .as_any_value_enum()
                } else {
                    value.as_any_value_enum()
                };
                let Some(BasicValueEnum::PointerValue(string)) = value_as_basic(value) else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "string match value has an invalid representation",
                    ));
                };
                self.backend
                    .build_string_literal_pattern_compare(string, literal, success, failure, span)
            }
            crate::LoweredPatternKind::Product { elements, .. } if elements.len() == 1 => self
                .emit_match_pattern_branch(
                    owner,
                    elements[0],
                    value,
                    success,
                    failure,
                    environment,
                ),
            crate::LoweredPatternKind::Product { elements, .. } => {
                let product_value = match &subject {
                    CheckedType::Sum(sum) => {
                        let Some(index) = pattern.test.sum_alternative else {
                            return Err(Diagnostic::new(
                                span.clone(),
                                "product pattern does not select a sum alternative",
                            ));
                        };
                        let Some(BasicValueEnum::StructValue(sum_value)) =
                            value_as_basic(value.into())
                        else {
                            return Err(Diagnostic::new(
                                span.clone(),
                                "sum match value has an invalid representation",
                            ));
                        };
                        let tag = self.backend.build_sum_tag(sum_value, "match.tag")?;
                        let selected = self.backend.context.append_basic_block(
                            success.get_parent().ok_or_else(|| {
                                internal_invariant(
                                    staple_syntax::Span::Compiler,
                                    "match block belongs to an LLVM function",
                                )
                            })?,
                            "match.product.selected",
                        );
                        let matches =
                            self.backend
                                .build_sum_tag_compare(tag, index, "match.product.tag")?;
                        self.backend
                            .builder
                            .build_conditional_branch(matches, selected, failure)
                            .map_err(compiler_diagnostic)?;
                        self.backend.builder.position_at_end(selected);
                        let payload = self.backend.extract_sum_alternative(
                            sum_value,
                            sum,
                            index,
                            span.clone(),
                        )?;
                        let BasicValueEnum::StructValue(product) = payload else {
                            return Err(Diagnostic::new(
                                span.clone(),
                                "sum product alternative has an invalid representation",
                            ));
                        };
                        product
                    }
                    CheckedType::Product(_) => {
                        let Some(BasicValueEnum::StructValue(product)) =
                            value_as_basic(value.into())
                        else {
                            return Err(Diagnostic::new(
                                span.clone(),
                                "product match value has an invalid representation",
                            ));
                        };
                        product
                    }
                    _ => {
                        return Err(Diagnostic::new(
                            span.clone(),
                            "checked product pattern has a non-product value",
                        ));
                    }
                };
                if elements.is_empty() {
                    return self
                        .backend
                        .builder
                        .build_unconditional_branch(success)
                        .map(|_| ())
                        .map_err(compiler_diagnostic);
                }
                for (index, element_pattern) in elements.iter().enumerate() {
                    let element = self.backend.extract_product_element(
                        product_value,
                        index,
                        "match.element",
                    )?;
                    let next = if index + 1 == elements.len() {
                        success
                    } else {
                        self.backend.context.append_basic_block(
                            success.get_parent().ok_or_else(|| {
                                internal_invariant(
                                    staple_syntax::Span::Compiler,
                                    "match block belongs to an LLVM function",
                                )
                            })?,
                            "match.pattern",
                        )
                    };
                    self.emit_match_pattern_branch(
                        owner,
                        *element_pattern,
                        element,
                        next,
                        failure,
                        environment,
                    )?;
                    if next != success {
                        self.backend.builder.position_at_end(next);
                    }
                }
                Ok(())
            }
            crate::LoweredPatternKind::Nominal { argument, .. } => match &subject {
                CheckedType::Wrapper { representation, .. }
                    if pattern.test.identity == crate::LoweredPatternIdentity::SyntaxNode =>
                {
                    let Some(BasicValueEnum::PointerValue(pointer)) = value_as_basic(value.into())
                    else {
                        return Err(Diagnostic::new(
                            span.clone(),
                            "syntax node match value has an invalid representation",
                        ));
                    };
                    let representation = self
                        .view
                        .pattern(owner, *argument)
                        .map(|argument| argument.test.subject.clone())
                        .unwrap_or_else(|| representation.as_ref().clone());
                    let representation_type = self.backend.compile_type(&representation)?;
                    let representation = self
                        .backend
                        .load_syntax_node_representation(pointer, representation_type)?;
                    self.emit_match_pattern_branch(
                        owner,
                        *argument,
                        representation,
                        success,
                        failure,
                        environment,
                    )
                }
                CheckedType::String
                    if matches!(
                        pattern.test.identity,
                        crate::LoweredPatternIdentity::String
                            | crate::LoweredPatternIdentity::SyntaxNode
                    ) =>
                {
                    self.emit_match_pattern_branch(
                        owner,
                        *argument,
                        value,
                        success,
                        failure,
                        environment,
                    )
                }
                ty if ty.handle_payload().is_some()
                    && matches!(
                        pattern.test.identity,
                        crate::LoweredPatternIdentity::Shared
                            | crate::LoweredPatternIdentity::Unique
                    ) =>
                {
                    let payload = ty.handle_payload().unwrap();
                    let payload_value = self.backend.load_shared_payloads(
                        value.as_any_value_enum(),
                        std::slice::from_ref(payload),
                        span.clone(),
                    )?;
                    self.emit_match_pattern_branch(
                        owner,
                        *argument,
                        payload_value,
                        success,
                        failure,
                        environment,
                    )
                }
                CheckedType::Sum(sum) => {
                    let Some(index) = pattern.test.sum_alternative else {
                        return Err(Diagnostic::new(
                            span.clone(),
                            "match pattern does not select a sum alternative",
                        ));
                    };
                    let Some(BasicValueEnum::StructValue(sum_value)) = value_as_basic(value.into())
                    else {
                        return Err(Diagnostic::new(
                            span.clone(),
                            "sum match value has an invalid representation",
                        ));
                    };
                    let tag = self.backend.build_sum_tag(sum_value, "match.tag")?;
                    let selected = self.backend.context.append_basic_block(
                        success.get_parent().ok_or_else(|| {
                            internal_invariant(
                                staple_syntax::Span::Compiler,
                                "match block belongs to an LLVM function",
                            )
                        })?,
                        "match.selected",
                    );
                    let matches =
                        self.backend
                            .build_sum_tag_compare(tag, index, "match.tag.matches")?;
                    self.backend
                        .builder
                        .build_conditional_branch(matches, selected, failure)
                        .map(|_| ())
                        .map_err(compiler_diagnostic)?;
                    self.backend.builder.position_at_end(selected);
                    let payload = self.backend.extract_sum_alternative(
                        sum_value,
                        sum,
                        index,
                        span.clone(),
                    )?;
                    let payload =
                        if pattern.test.identity == crate::LoweredPatternIdentity::SyntaxNode {
                            let BasicValueEnum::PointerValue(pointer) = payload else {
                                return Err(Diagnostic::new(
                                    span.clone(),
                                    "syntax node match value has an invalid representation",
                                ));
                            };
                            let representation = self
                                .view
                                .pattern(owner, *argument)
                                .map(|argument| argument.test.subject.clone())
                                .ok_or_else(|| {
                                    Diagnostic::new(
                                        span.clone(),
                                        "syntax node pattern has no representation",
                                    )
                                })?;
                            let representation_type = self.backend.compile_type(&representation)?;
                            self.backend
                                .load_syntax_node_representation(pointer, representation_type)?
                        } else {
                            payload
                        };
                    self.emit_match_pattern_branch(
                        owner,
                        *argument,
                        payload,
                        success,
                        failure,
                        environment,
                    )
                }
                CheckedType::Wrapper { .. }
                    if pattern.test.identity == crate::LoweredPatternIdentity::Representation =>
                {
                    self.emit_match_pattern_branch(
                        owner,
                        *argument,
                        value,
                        success,
                        failure,
                        environment,
                    )
                }
                _ => Err(Diagnostic::new(
                    span.clone(),
                    "checked nominal pattern has an incompatible value",
                )),
            },
        }
    }

    /// Emits short-circuiting logical operators with Bool tag tests and a value phi.
    fn emit_logical(
        &mut self,
        owner: EmissionOwner,
        expression: &crate::LoweredExpression,
        logical: &crate::LoweredLogical,
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let span = expression.origin.span.clone();
        let left = self.emit_expression(owner, logical.left, environment)?;
        if environment.returned {
            return Ok(left);
        }
        let Some(left_value) = value_as_basic(left) else {
            return Err(Diagnostic::new(
                span.clone(),
                "logical operand is not first-class",
            ));
        };
        let BasicValueEnum::StructValue(left_struct) = left_value else {
            return Err(Diagnostic::new(
                span.clone(),
                "`Bool` value has an invalid representation",
            ));
        };
        if crate::typecheck::bool_sum(None, &logical.bool_type).is_none() {
            return Err(Diagnostic::new(
                span.clone(),
                "`&&`/`||` require `Bool` to be the sum `True | False`",
            ));
        }
        let tag = self.backend.build_sum_tag(left_struct, "logical.tag")?;
        let is_true =
            self.backend
                .build_sum_tag_compare(tag, logical.true_index, "logical.is_true")?;
        let function = self
            .backend
            .builder
            .get_insert_block()
            .and_then(|block| block.get_parent())
            .ok_or_else(|| Diagnostic::new(span.clone(), "`&&`/`||` is not in a function"))?;
        let merge_block = self
            .backend
            .context
            .append_basic_block(function, "logical.merge");
        let right_block = self
            .backend
            .context
            .append_basic_block(function, "logical.right");
        let short_circuit_block = self
            .backend
            .context
            .append_basic_block(function, "logical.short_circuit");
        let (true_target, false_target) = match logical.operator {
            staple_syntax::LogicalOperator::And => (right_block, short_circuit_block),
            staple_syntax::LogicalOperator::Or => (short_circuit_block, right_block),
        };
        self.backend
            .builder
            .build_conditional_branch(is_true, true_target, false_target)
            .map(|_| ())
            .map_err(compiler_diagnostic)?;
        self.backend.builder.position_at_end(short_circuit_block);
        self.backend
            .builder
            .build_unconditional_branch(merge_block)
            .map(|_| ())
            .map_err(compiler_diagnostic)?;
        let mut incoming = vec![(left_value, short_circuit_block)];
        self.backend.builder.position_at_end(right_block);
        let owned_before = environment.owned_order.len();
        environment.returned = false;
        let right = self.emit_expression(owner, logical.right, environment)?;
        if !environment.returned {
            let right_value = value_as_basic(right).ok_or_else(|| {
                Diagnostic::new(span.clone(), "logical operand is not first-class")
            })?;
            // The right operand's own bindings are dropped at the end of its
            // block.
            self.drop_owned_since(environment, owned_before, &span)?;
            self.backend
                .builder
                .build_unconditional_branch(merge_block)
                .map_err(compiler_diagnostic)?;
            let predecessor = self.backend.builder.get_insert_block().ok_or_else(|| {
                internal_invariant(
                    staple_syntax::Span::Compiler,
                    "continuing logical operand has a current LLVM block",
                )
            })?;
            incoming.push((right_value, predecessor));
        } else {
            Self::forget_owned_since(environment, owned_before);
        }
        self.backend.builder.position_at_end(merge_block);
        environment.returned = false;
        let result_type = self.backend.compile_type(&logical.bool_type)?;
        Ok(self
            .backend
            .build_phi_value(result_type, &incoming, "logical.value")?
            .as_any_value_enum())
    }

    /// Tests a propagating binding's success tag and returns its failure through
    /// the recorded residual coercion. Binds the success payload and any at bindings.
    fn emit_propagating_binding(
        &mut self,
        owner: EmissionOwner,
        binding: &crate::LoweredPatternBindingItem,
        value: BasicValueEnum<'context>,
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<()> {
        let span = self
            .view
            .pattern(owner, binding.pattern)
            .map(|pattern| pattern.origin.span.clone())
            .unwrap_or(staple_syntax::Span::Compiler);
        let Some(propagation) = &binding.propagation else {
            return Err(Diagnostic::new(span, "missing checked propagation"));
        };
        let CheckedType::Sum(source_sum) = &propagation.source else {
            return Err(Diagnostic::new(
                span.clone(),
                "propagation source is not a sum",
            ));
        };
        let BasicValueEnum::StructValue(sum_value) = value else {
            return Err(Diagnostic::new(
                span.clone(),
                "propagation source has an invalid representation",
            ));
        };
        let tag = self.backend.build_sum_tag(sum_value, "propagate.tag")?;
        let success = self.backend.build_sum_tag_compare(
            tag,
            propagation.success_index,
            "propagate.success",
        )?;
        let function = self
            .backend
            .builder
            .get_insert_block()
            .and_then(|block| block.get_parent())
            .ok_or_else(|| Diagnostic::new(span.clone(), "propagation is not inside a function"))?;
        let success_block = self
            .backend
            .context
            .append_basic_block(function, "propagate.ok");
        let failure_block = self
            .backend
            .context
            .append_basic_block(function, "propagate.return");
        self.backend
            .builder
            .build_conditional_branch(success, success_block, failure_block)
            .map_err(compiler_diagnostic)?;
        self.backend.builder.position_at_end(failure_block);
        let failure_value = if propagation.source == propagation.result {
            sum_value.as_any_value_enum()
        } else if let Some(index) = binding.propagation_residual {
            // Lowering records the residual alternative; emission never selects
            // one by comparing types.
            let residual = self
                .backend
                .extract_sum_alternative(sum_value, source_sum, index, span.clone())?
                .as_any_value_enum();
            match &binding.propagation_plan {
                Some(plan) => self.emit_coercion(
                    residual,
                    &source_sum.alternatives[index],
                    &propagation.result,
                    plan,
                    &span,
                )?,
                None => residual,
            }
        } else {
            let Some(plan) = &binding.propagation_plan else {
                return Err(Diagnostic::new(
                    span.clone(),
                    "propagation coercion has no emission plan",
                ));
            };
            self.emit_coercion(
                sum_value.as_any_value_enum(),
                &propagation.source,
                &propagation.result,
                plan,
                &span,
            )?
        };
        let failure_value = value_as_basic(failure_value)
            .ok_or_else(|| Diagnostic::new(span.clone(), "propagated result is not first-class"))?;
        // The failure path drops every owned binding before returning the
        // residual value; inside a `coro` body it finishes the coroutine.
        if environment.coroutine.is_some() {
            self.emit_coroutine_completion(failure_value, environment, &span)?;
        } else {
            self.drop_all_owned(environment, &span)?;
            self.backend
                .builder
                .build_return(Some(&failure_value))
                .map_err(compiler_diagnostic)?;
        }
        self.backend.builder.position_at_end(success_block);
        self.bind_propagated_success(
            owner,
            binding,
            sum_value,
            source_sum,
            propagation.success_index,
            &span,
            environment,
        )
    }

    /// Destructures a matched success alternative and binds any at bindings.
    #[allow(clippy::too_many_arguments)]
    fn bind_propagated_success(
        &mut self,
        owner: EmissionOwner,
        binding: &crate::LoweredPatternBindingItem,
        sum_value: inkwell::values::StructValue<'context>,
        source_sum: &crate::CheckedSumType,
        success_index: usize,
        span: &staple_syntax::Span,
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<()> {
        let span = span.clone();
        let success_value = self.backend.extract_sum_alternative(
            sum_value,
            source_sum,
            success_index,
            span.clone(),
        )?;
        let mut root = binding.pattern;
        loop {
            let Some(record) = self.view.pattern(owner, root).cloned() else {
                return Err(Diagnostic::new(
                    staple_syntax::Span::Compiler,
                    "missing lowered pattern",
                ));
            };
            match record.kind {
                crate::LoweredPatternKind::At {
                    binding: at_binding,
                    pattern,
                } => {
                    self.bind_pattern(
                        owner,
                        at_binding,
                        sum_value.as_any_value_enum(),
                        environment,
                    )?;
                    root = pattern;
                }
                crate::LoweredPatternKind::Nominal { argument, .. } => {
                    return self.bind_pattern(
                        owner,
                        argument,
                        success_value.as_any_value_enum(),
                        environment,
                    );
                }
                _ => {
                    return Err(Diagnostic::new(
                        span,
                        "checked propagating pattern is nominal",
                    ));
                }
            }
        }
    }

    /// Builds a first-class callable using its recorded environment route. Fresh
    /// captures build an environment; Stored loads an existing closure; Current
    /// reuses the enclosing environment. Adapters use a null environment.
    fn emit_callable_value(
        &mut self,
        owner: EmissionOwner,
        id: LoweredCallableValueId,
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let callable = self.view.callable_value(owner, id).ok_or_else(|| {
            Diagnostic::new(
                staple_syntax::Span::Compiler,
                "missing lowered callable value",
            )
        })?;
        let unsupported = |family| {
            Diagnostic::new(
                callable.origin.span.clone(),
                format!(
                    "lowered emitter: internal invariant violated: {family} is missing or malformed"
                ),
            )
        };
        // Run the symbol's initialization check before producing the closure
        // value.
        if callable.requires_initialization_check
            && let Some(symbol) = self.callable_symbol(callable)
        {
            self.check_symbol_initialization(owner, environment, symbol, &callable.origin.span)?;
        }
        let binding = self
            .view
            .binding(owner, LoweredBindingSite::CallableValue(id));
        if callable.scheme.is_some()
            && matches!(
                callable.target,
                LoweredCallableTarget::TraitImplementation { .. }
                    | LoweredCallableTarget::StructuralTraitMethod { .. }
            )
        {
            let code = self.callable_artifact_code(
                binding,
                &callable.origin.span,
                "trait member entry binding",
            )?;
            return self
                .backend
                .build_closure_value(
                    code,
                    self.backend
                        .context
                        .ptr_type(AddressSpace::default())
                        .const_null(),
                )
                .map(|closure| closure.as_any_value_enum());
        }
        // Constructor and extern adapter values use the declared adapter
        // artifact; both carry a null environment.
        if matches!(
            callable.adapter,
            LoweredCallableAdapter::Constructor | LoweredCallableAdapter::External
        ) {
            // A parameter pointer, a local (including a captured closure
            // value), or a binding cell takes precedence over the adapter code:
            // a thunk that captures an extern value calls the captured closure,
            // not a rebuilt one.
            if let Some(symbol) = self.callable_symbol(callable)
                && (environment.parameter_pointers.contains_key(&symbol)
                    || environment.locals.contains_key(&symbol)
                    || environment.binding_cells.contains_key(&symbol))
            {
                let value_type = CheckedType::Function(Box::new(callable.function_type.clone()));
                let span = callable.origin.span.clone();
                return self.load_symbol_value(
                    owner,
                    symbol,
                    false,
                    &value_type,
                    &span,
                    environment,
                );
            }
            let code = if callable.adapter == LoweredCallableAdapter::External {
                // An extern value keeps a `Route` binding; its adapter is
                // named by the `ExternAdapterValue` artifact use.
                self.extern_adapter_code(owner, id)
                    .ok_or_else(|| unsupported("callable adapter binding"))?
            } else {
                self.callable_artifact_code(
                    binding,
                    &callable.origin.span,
                    "callable adapter binding",
                )?
            };
            return self
                .backend
                .build_closure_value(
                    code,
                    self.backend
                        .context
                        .ptr_type(AddressSpace::default())
                        .const_null(),
                )
                .map(|closure| closure.as_any_value_enum());
        }
        let code = match &callable.target {
            LoweredCallableTarget::DirectFunction { .. }
            | LoweredCallableTarget::TraitImplementation { .. } => {
                let Some(LoweredBoundTarget::Instance(instance)) = binding else {
                    return Err(unsupported("callable instance binding"));
                };
                self.instances
                    .get(instance)
                    .copied()
                    .ok_or_else(|| unsupported("callable instance declaration"))?
            }
            LoweredCallableTarget::Constructor { .. }
            | LoweredCallableTarget::StructuralTraitMethod { .. }
            | LoweredCallableTarget::ExternalFunction { .. } => self.callable_artifact_code(
                binding,
                &callable.origin.span,
                "callable artifact binding",
            )?,
            LoweredCallableTarget::IndirectClosure { callee } => {
                return self.emit_expression(owner, *callee, environment);
            }
            LoweredCallableTarget::Intrinsic { .. } => {
                return Err(internal_invariant(
                    callable.origin.span.clone(),
                    "intrinsics cannot be callable values",
                ));
            }
        };
        if callable.scheme.is_some()
            && callable
                .closure
                .as_ref()
                .is_some_and(|closure| !closure.captures.is_empty())
        {
            let Some(LoweredBoundTarget::Instance(instance)) = binding else {
                return Err(unsupported("polymorphic capture instance"));
            };
            let callable = callable.clone();
            let pointer = self.build_polymorphic_capture_environment(
                owner,
                *instance,
                &callable,
                environment,
                &callable.origin.span,
            )?;
            return self
                .backend
                .build_closure_value(code, pointer)
                .map(|closure| closure.as_any_value_enum());
        }
        let pointer = match &callable.closure {
            Some(closure) => match closure.environment {
                LoweredClosureEnvironment::Fresh => {
                    let pointer = self.build_closure_environment_value(
                        owner,
                        closure,
                        environment,
                        &callable.origin.span,
                    )?;
                    // The emitter installs the closure-environment finalizer exactly
                    // when the recorded use exists.
                    if let Some(finalizer) = self.closure_environment_finalizer(owner, id) {
                        self.backend.set_gc_finalizer(pointer, finalizer)?;
                    }
                    pointer
                }
                LoweredClosureEnvironment::Stored => {
                    return self.load_stored_closure(owner, callable, environment);
                }
                LoweredClosureEnvironment::Current => environment
                    .closure_environment
                    .ok_or_else(|| unsupported("current closure environment"))?,
                LoweredClosureEnvironment::CallerLocation(location) => {
                    self.caller_location_pointer(location, environment, &callable.origin.span)?
                }
                LoweredClosureEnvironment::None => self
                    .backend
                    .context
                    .ptr_type(AddressSpace::default())
                    .const_null(),
            },
            None => self
                .backend
                .context
                .ptr_type(AddressSpace::default())
                .const_null(),
        };
        self.backend
            .build_closure_value(code, pointer)
            .map(|closure| closure.as_any_value_enum())
    }

    /// The closure environment a `@track_caller` reference passes: the
    /// reference's constant position, or the enclosing function's own
    /// environment when it forwards.
    fn caller_location_pointer(
        &self,
        location: crate::lower::LoweredCallerLocation,
        environment: &FunctionEnvironment<'context>,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<inkwell::values::PointerValue<'context>> {
        match location {
            crate::lower::LoweredCallerLocation::Site(id) => {
                let site = self.view.caller_site(id).ok_or_else(|| {
                    internal_invariant(span.clone(), "caller site is in the site arena")
                })?;
                Ok(self
                    .backend
                    .caller_site_global(&site.file, site.line, site.column))
            }
            crate::lower::LoweredCallerLocation::Forward => {
                environment.closure_environment.ok_or_else(|| {
                    internal_invariant(
                        span.clone(),
                        "a forwarded caller location has an enclosing closure environment",
                    )
                })
            }
        }
    }

    /// Reads one field of the current `@track_caller` function's caller site.
    fn load_caller_site_field(
        &mut self,
        environment: &FunctionEnvironment<'context>,
        index: u32,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<BasicValueEnum<'context>> {
        let site = environment.closure_environment.ok_or_else(|| {
            internal_invariant(
                span.clone(),
                "a caller location intrinsic has a closure environment",
            )
        })?;
        let site_type = self.backend.caller_site_type();
        let field = self
            .backend
            .builder
            .build_struct_gep(site_type, site, index, "caller.field")
            .map_err(compiler_diagnostic)?;
        let field_type = site_type
            .get_field_type_at_index(index)
            .ok_or_else(|| internal_invariant(span.clone(), "caller site field exists"))?;
        self.backend
            .builder
            .build_load(field_type, field, "caller.value")
            .map_err(compiler_diagnostic)
    }

    /// The catalog symbol whose initialization state a callable value checks.
    fn callable_symbol(&self, callable: &crate::LoweredCallableValue) -> Option<SymbolId> {
        match &callable.target {
            LoweredCallableTarget::DirectFunction { function, .. } => {
                self.function_symbols.get(function).copied()
            }
            LoweredCallableTarget::TraitImplementation {
                function: Some(function),
                ..
            } => self.function_symbols.get(function).copied(),
            LoweredCallableTarget::ExternalFunction { symbol }
            | LoweredCallableTarget::Constructor { symbol, .. }
            | LoweredCallableTarget::Intrinsic { symbol, .. } => Some(*symbol),
            _ => callable
                .closure
                .as_ref()
                .and_then(|closure| self.function_symbols.get(&closure.function).copied()),
        }
    }

    /// The declared adapter of one extern callable value, named by the
    /// value's `ExternAdapterValue` artifact use (the binding stays a
    /// `Route`, because the foreign symbol keeps its non-source route).
    fn extern_adapter_code(
        &self,
        owner: EmissionOwner,
        id: LoweredCallableValueId,
    ) -> Option<FunctionValue<'context>> {
        let uses = self.view.artifact_uses(owner)?;
        let ordinal = uses.iter().find_map(|use_| {
            (use_.site == crate::ArtifactUseSite::ExternAdapterValue(id)).then_some(use_.artifact)
        })?;
        self.artifacts
            .get(&ordinal)
            .and_then(|functions| functions.first())
            .copied()
    }

    /// The declared function of one callable value's artifact binding.
    fn callable_artifact_code(
        &self,
        binding: Option<&LoweredBoundTarget>,
        span: &staple_syntax::Span,
        family: &str,
    ) -> CodeGenerationResult<FunctionValue<'context>> {
        let Some(LoweredBoundTarget::Artifact(ordinal)) = binding else {
            return Err(Diagnostic::new(
                span.clone(),
                format!(
                    "lowered emitter: internal invariant violated: {family} is missing or malformed"
                ),
            ));
        };
        self.artifacts
            .get(ordinal)
            .and_then(|values| values.first())
            .copied()
            .ok_or_else(|| Diagnostic::new(span.clone(), "missing callable artifact declaration"))
    }

    /// Loads an existing closure from the function symbol's local, cell, or global.
    fn load_stored_closure(
        &mut self,
        owner: EmissionOwner,
        callable: &crate::LoweredCallableValue,
        environment: &FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let unsupported = |family| {
            Diagnostic::new(
                callable.origin.span.clone(),
                format!(
                    "lowered emitter: internal invariant violated: {family} is missing or malformed"
                ),
            )
        };
        let LoweredCallableTarget::DirectFunction { function, .. } = &callable.target else {
            return Err(unsupported("stored closure"));
        };
        let Some(symbol) = self.function_symbols.get(function).copied() else {
            return Err(unsupported("stored closure storage"));
        };
        let closure_type = self.backend.closure_type();
        if let Some(value) = environment.locals.get(&symbol) {
            return Ok(*value);
        }
        if let Some(cell) = environment.binding_cells.get(&symbol).copied() {
            let cell_type = self.binding_cell_type(owner, symbol)?;
            if !callable.requires_initialization_check {
                // The state-slot address is computed even when this read needs
                // no check (the result is unused); the caller already emitted
                // the check when one is required.
                self.backend
                    .builder
                    .build_struct_gep(cell_type, cell, 1, "binding.state")
                    .map_err(compiler_diagnostic)?;
            }
            let slot = self
                .backend
                .builder
                .build_struct_gep(cell_type, cell, 0, "binding.value")
                .map_err(compiler_diagnostic)?;
            return self
                .backend
                .builder
                .build_load(closure_type, slot, "binding")
                .map(|value| value.as_any_value_enum())
                .map_err(compiler_diagnostic);
        }
        let Some(global) = self.storage.get(&symbol).copied() else {
            return Err(unsupported("stored closure storage"));
        };
        self.backend
            .builder
            .build_load(closure_type, global.as_pointer_value(), "global")
            .map(|value| value.as_any_value_enum())
            .map_err(compiler_diagnostic)
    }

    /// The declared closure-environment finalizer of one callable value, named
    /// by the value's `ClosureEnvironment` artifact use. A closure with no
    /// droppable capture has no use.
    fn closure_environment_finalizer(
        &self,
        owner: EmissionOwner,
        id: LoweredCallableValueId,
    ) -> Option<FunctionValue<'context>> {
        self.site_finalizer(owner, crate::ArtifactUseSite::ClosureEnvironment(id))
    }

    /// The declared finalizer function one artifact use site names, if the
    /// owner recorded that use. Lowering decides whether a finalizer is
    /// installed; the emitter only reads the use.
    fn site_finalizer(
        &self,
        owner: EmissionOwner,
        site: crate::ArtifactUseSite,
    ) -> Option<FunctionValue<'context>> {
        let uses = self.view.artifact_uses(owner)?;
        let ordinal = uses
            .iter()
            .find_map(|use_| (use_.site == site).then_some(use_.artifact))?;
        self.artifacts
            .get(&ordinal)
            .and_then(|functions| functions.first())
            .copied()
    }

    /// Builds a closure plan's captures from the current scope. Empty captures
    /// produce a null environment pointer.
    fn build_closure_environment_value(
        &mut self,
        owner: EmissionOwner,
        closure: &crate::LoweredClosureConstruction,
        environment: &FunctionEnvironment<'context>,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<PointerValue<'context>> {
        if closure.captures.is_empty() {
            return Ok(self
                .backend
                .context
                .ptr_type(AddressSpace::default())
                .const_null());
        }
        let fields = closure
            .captures
            .iter()
            .map(|capture| {
                if capture.access == crate::LoweredCaptureAccess::ByValue {
                    self.backend.compile_type(&capture.value_type)
                } else {
                    Ok(self
                        .backend
                        .context
                        .ptr_type(AddressSpace::default())
                        .into())
                }
            })
            .collect::<CodeGenerationResult<Vec<_>>>()?;
        let environment_type = self.backend.capture_environment_type(&fields);
        let mut environment_value = environment_type.const_zero();
        for (index, capture) in closure.captures.iter().enumerate() {
            let stored = self.closure_capture_value(owner, capture, environment, span)?;
            environment_value = self.backend.insert_capture(
                environment_value,
                stored,
                index as u32,
                span.clone(),
            )?;
        }
        self.backend
            .allocate_capture_environment(environment_type, environment_value, span.clone())
    }

    /// Captured parameter slots retain their original addresses. The managed
    /// pointer list lives with the closure, including returned borrowed closures.
    fn split_capture_pointer(
        &self,
        symbol: SymbolId,
        value_type: &CheckedType,
        environment: &FunctionEnvironment<'context>,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<BasicValueEnum<'context>> {
        let CheckedType::Product(product) = value_type else {
            return Err(Diagnostic::new(
                span.clone(),
                "split capture requires a product",
            ));
        };
        let pointers = if let Some(pointers) = environment.split_parameter_pointers.get(&symbol) {
            pointers.clone()
        } else {
            let pointer = environment
                .parameter_pointers
                .get(&symbol)
                .copied()
                .ok_or_else(|| {
                    Diagnostic::new(span.clone(), "slotted capture storage is not available")
                })?;
            let ty = self.backend.compile_type(value_type)?.into_struct_type();
            (0..product.position_count())
                .map(|slot| {
                    self.backend
                        .product_element_pointer(ty, pointer, slot, "capture.field")
                })
                .collect::<CodeGenerationResult<Vec<_>>>()?
        };
        let fields = pointers
            .into_iter()
            .map(BasicValueEnum::from)
            .collect::<Vec<_>>();
        let pointer_type = self.backend.context.ptr_type(AddressSpace::default());
        let list_type = self
            .backend
            .context
            .struct_type(&vec![pointer_type.into(); fields.len()], false);
        let mut value = list_type.const_zero();
        for (slot, field) in fields.into_iter().enumerate() {
            value = self
                .backend
                .insert_capture(value, field, slot as u32, span.clone())?;
        }
        self.backend
            .allocate_capture_environment(list_type, value, span.clone())
            .map(Into::into)
    }

    /// Reads a capture from the current scope. Shared cells and borrowed values
    /// store pointers; by-value captures store the value itself.
    fn closure_capture_value(
        &mut self,
        owner: EmissionOwner,
        capture: &crate::LoweredClosureCapture,
        environment: &FunctionEnvironment<'context>,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<BasicValueEnum<'context>> {
        use crate::LoweredCaptureAccess;
        let symbol = capture.capture.symbol;
        if capture.access != LoweredCaptureAccess::ByValue
            && (capture.access == LoweredCaptureAccess::Borrowed
                || self
                    .view
                    .symbol(symbol)
                    .is_some_and(|symbol| symbol.mutated_parameter))
            && matches!(&capture.value_type, CheckedType::Product(product) if product.slotted && product.position_count() > 1)
        {
            return self.split_capture_pointer(symbol, &capture.value_type, environment, span);
        }
        let pointer = match capture.access {
            LoweredCaptureAccess::SharedCell => environment
                .parameter_pointers
                .get(&symbol)
                .copied()
                .or_else(|| environment.binding_cells.get(&symbol).copied()),
            LoweredCaptureAccess::Borrowed => environment.parameter_pointers.get(&symbol).copied(),
            LoweredCaptureAccess::ByValue => None,
        };
        match capture.access {
            LoweredCaptureAccess::SharedCell | LoweredCaptureAccess::Borrowed => {
                let pointer = pointer.ok_or_else(|| {
                    Diagnostic::new(span.clone(), "closure capture storage is not available")
                })?;
                Ok(pointer.into())
            }
            LoweredCaptureAccess::ByValue => {
                let value = self.load_symbol_value(
                    owner,
                    symbol,
                    false,
                    &capture.value_type,
                    span,
                    environment,
                )?;
                value_as_basic(value).ok_or_else(|| {
                    Diagnostic::new(span.clone(), "captured value is not first-class")
                })
            }
        }
    }

    fn emit_call(
        &mut self,
        owner: EmissionOwner,
        id: LoweredCallId,
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let mark = environment.split_call_writebacks.len();
        let result = self.emit_call_inner(owner, id, environment)?;
        let writebacks = environment.split_call_writebacks.split_off(mark);
        for (symbol, pointer, ty) in writebacks {
            let value = self
                .backend
                .builder
                .build_load(
                    self.backend.compile_type(&ty)?,
                    pointer,
                    "parameter.updated",
                )
                .map_err(compiler_diagnostic)?
                .into_struct_value();
            for (slot, destination) in environment.split_parameter_pointers[&symbol]
                .iter()
                .enumerate()
            {
                let field =
                    self.backend
                        .extract_product_element(value, slot, "parameter.updated.slot")?;
                self.backend
                    .builder
                    .build_store(*destination, field)
                    .map_err(compiler_diagnostic)?;
            }
        }
        Ok(result)
    }

    fn emit_call_inner(
        &mut self,
        owner: EmissionOwner,
        id: LoweredCallId,
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let call = self
            .view
            .call(owner, id)
            .ok_or_else(|| Diagnostic::new(staple_syntax::Span::Compiler, "missing lowered call"))?
            .clone();
        let unsupported = |family| {
            Diagnostic::new(
                call.origin.span.clone(),
                format!(
                    "lowered emitter: internal invariant violated: {family} is missing or malformed"
                ),
            )
        };
        let native_extern = matches!(call.target, LoweredCallableTarget::ExternalFunction { .. });
        // Intrinsic and native extern calls evaluate their arguments by value,
        // never through an ABI pass mode, so the lowered records' pass modes
        // are ignored there. (A variadic extern's extra parameter slots can
        // even record an indirect mode for the variadic tail, which is never
        // materialized.)
        let by_value_route =
            matches!(call.target, LoweredCallableTarget::Intrinsic { .. }) || native_extern;
        // A reactive intrinsic call names the operation it performs. The plain
        // scope call emits through the intrinsic route (its unit argument is
        // evaluated with the other arguments below); every other operation
        // evaluates its own operands and is emitted before the generic argument
        // loop.
        let reactive_call = if let Some(reactive) = call.reactive {
            let operation = self
                .view
                .reactive_operation(owner, reactive)
                .ok_or_else(|| {
                    Diagnostic::new(call.origin.span.clone(), "missing reactive operation")
                })?;
            match &operation.kind {
                LoweredReactiveOperationKind::Scope => None,
                LoweredReactiveOperationKind::Reaction { .. }
                | LoweredReactiveOperationKind::Batch { .. }
                | LoweredReactiveOperationKind::Until { .. }
                | LoweredReactiveOperationKind::Snapshot => Some(reactive),
                other => {
                    return Err(Diagnostic::new(
                        call.origin.span.clone(),
                        format!("invalid reactive call record: {other:?}"),
                    ));
                }
            }
        } else {
            None
        };
        if let Some(reactive) = reactive_call {
            return self.emit_reactive_call(owner, &call, reactive, environment);
        }
        // The emitter checks the callee symbol's initialization before evaluating
        // any argument.
        for symbol in &call.initialization_checks {
            self.check_symbol_initialization(owner, environment, *symbol, &call.origin.span)?;
        }
        // A whole-mutation call passes one pointer whatever the logical
        // parameter's flattened arity (`compile_closure_function_type`).
        let mut parameter_count = if call
            .function_type
            .mutations
            .contains(&CheckedMutation::Whole)
        {
            1
        } else {
            flattened_parameter_types(&call.function_type.parameter).len()
        };
        let variadic = matches!(
            call.function_type.parameter.as_ref(),
            CheckedType::Product(product) if product.variadic
        );
        if variadic {
            for step in &call.steps {
                let slot = match step {
                    LoweredCallStep::Argument { argument } => call
                        .arguments
                        .get(*argument)
                        .and_then(|argument| argument.slot),
                    LoweredCallStep::ProductElement { slot, .. }
                    | LoweredCallStep::Default { slot, .. } => Some(*slot),
                    LoweredCallStep::ProductSpread { mappings, .. } => {
                        mappings.iter().map(|mapping| mapping.slot).max()
                    }
                    LoweredCallStep::NamedProductSpread { mappings, .. } => {
                        mappings.iter().map(|mapping| mapping.slot).max()
                    }
                    LoweredCallStep::Callee { .. }
                    | LoweredCallStep::Resource { .. }
                    | LoweredCallStep::Invoke => None,
                };
                if let Some(slot) = slot {
                    parameter_count = parameter_count.max(slot + 1);
                }
            }
        }
        // A constructor call evaluates its single argument whole and never runs
        // the flattened ABI argument path, so a constructor's slot count is its
        // record count.
        if matches!(call.target, LoweredCallableTarget::Constructor { .. }) {
            parameter_count = call.arguments.len();
        }
        let mut slots: Vec<Option<BasicMetadataValueEnum<'context>>> = vec![None; parameter_count];
        // Hidden effect-row resource arguments, in row order. Visible arguments
        // are evaluated first and the hidden ones appended; the call passes
        // `[environment, hidden..., visible...]`.
        let mut hidden: Vec<BasicMetadataValueEnum<'context>> = Vec::new();
        // Call temporaries whose value needs drop after the call, in
        // evaluation order with their argument record index; `emit_call_cleanup`
        // drops them in reverse.
        let mut cleanups: Vec<(usize, DropSource<'context>)> = Vec::new();
        let mut invoked = false;
        // A whole-product argument against a flattened multi-element parameter
        // records no ABI slot; the single struct is unpacked after evaluation.
        // These values are placed at the end.
        let mut unplaced: Vec<BasicMetadataValueEnum<'context>> = Vec::new();
        let mut callee_value = None;
        // The emitter extracts `closure.code`/`closure.environment` after the
        // visible arguments and before the hidden resources; the parts are
        // materialized lazily at the first resource step (or after the loop).
        let mut callee_parts: Option<(PointerValue<'context>, PointerValue<'context>)> = None;
        for step in &call.steps {
            // An argument may return from the enclosing function. Do not
            // evaluate another step or invoke the callee after its terminator.
            if environment.returned {
                return Ok(self.backend.unit_value());
            }
            match step {
                LoweredCallStep::Invoke => {
                    invoked = true;
                    break;
                }
                LoweredCallStep::Callee { expression } => {
                    let value = self.emit_expression(owner, *expression, environment)?;
                    if environment.returned {
                        return Ok(self.backend.unit_value());
                    }
                    let AnyValueEnum::StructValue(closure) = value else {
                        return Err(unsupported("indirect closure value"));
                    };
                    callee_value = Some(closure);
                    continue;
                }
                LoweredCallStep::Argument { argument } => {
                    let record = call
                        .arguments
                        .get(*argument)
                        .ok_or_else(|| unsupported("call argument"))?;
                    let value = self.assemble_call_argument(
                        owner,
                        id,
                        *argument,
                        record,
                        record.expression,
                        by_value_route,
                        environment,
                        &mut cleanups,
                        &call.origin.span,
                    )?;
                    match record.slot {
                        // An empty product parameter (`T ^ 0`) flattens to no
                        // slots; its single empty argument has nowhere to go.
                        Some(slot) if parameter_count > 0 => {
                            place_argument_slot(&mut slots, slot, value, &call.origin.span)?
                        }
                        _ => unplaced.push(value),
                    }
                }
                LoweredCallStep::ProductElement {
                    argument,
                    slot,
                    expression,
                } => {
                    let record = call
                        .arguments
                        .get(*argument)
                        .ok_or_else(|| unsupported("product argument"))?;
                    let value = self.assemble_call_argument(
                        owner,
                        id,
                        *argument,
                        record,
                        Some(*expression),
                        by_value_route,
                        environment,
                        &mut cleanups,
                        &call.origin.span,
                    )?;
                    place_argument_slot(&mut slots, *slot, value, &call.origin.span)?;
                }
                LoweredCallStep::ProductSpread {
                    expression,
                    mappings,
                    ..
                } => {
                    let mappings = mappings
                        .iter()
                        .map(|mapping| (mapping.source, mapping.slot))
                        .collect::<Vec<_>>();
                    self.emit_spread_arguments(
                        owner,
                        &call,
                        *expression,
                        &mappings,
                        by_value_route,
                        environment,
                        &mut cleanups,
                        &mut slots,
                    )?;
                }
                LoweredCallStep::NamedProductSpread {
                    expression,
                    mappings,
                    ..
                } => {
                    let mappings = mappings
                        .iter()
                        .map(|mapping| (mapping.source, mapping.slot))
                        .collect::<Vec<_>>();
                    self.emit_spread_arguments(
                        owner,
                        &call,
                        *expression,
                        &mappings,
                        by_value_route,
                        environment,
                        &mut cleanups,
                        &mut slots,
                    )?;
                }
                LoweredCallStep::Default { argument, slot, .. } => {
                    let record = call
                        .arguments
                        .get(*argument)
                        .ok_or_else(|| unsupported("default argument"))?;
                    let value = self.assemble_call_argument(
                        owner,
                        id,
                        *argument,
                        record,
                        record.expression,
                        by_value_route,
                        environment,
                        &mut cleanups,
                        &call.origin.span,
                    )?;
                    place_argument_slot(&mut slots, *slot, value, &call.origin.span)?;
                }
                LoweredCallStep::Resource { resource } => {
                    // Intrinsic resources are activation metadata, not hidden
                    // ABI arguments. The intrinsic emitter reads the records.
                    if matches!(call.target, LoweredCallableTarget::Intrinsic { .. }) {
                        continue;
                    }
                    self.ensure_callee_parts(&callee_value, &mut callee_parts)?;
                    hidden.push(self.emit_hidden_resource_argument(
                        owner,
                        &call,
                        *resource,
                        environment,
                    )?);
                }
            }
        }
        // A single argument whose expected type is the whole product parameter
        // (a `T` instantiated at a tuple) was placed in the first slot; treat it
        // as the whole product.
        if parameter_count > 1
            && unplaced.is_empty()
            && call.arguments.len() == 1
            && slots[0].is_some()
            && slots[1..].iter().all(Option::is_none)
            && crate::types_equivalent(
                &call.arguments[0].expected,
                call.function_type.parameter.as_ref(),
            )
        {
            unplaced.push(slots[0].take().expect("checked above"));
        }
        // Whole-product fallback: one argument value against a flattened
        // multi-element parameter unpacks the struct, and against a single slot
        // it is that slot's value.
        if slots.iter().all(Option::is_none) && unplaced.len() == 1 {
            let value = unplaced[0];
            if parameter_count == 1 {
                slots[0] = Some(value);
            } else if let BasicMetadataValueEnum::StructValue(product) = value
                && product.get_type().count_fields() as usize <= parameter_count
            {
                for (index, slot) in slots.iter_mut().enumerate().take(parameter_count) {
                    *slot = Some(
                        self.backend
                            .extract_product_element(product, index, "argument.element")?
                            .into(),
                    );
                }
            } else if let BasicMetadataValueEnum::PointerValue(pointer) = value
                && let CheckedType::Product(product) = call.function_type.parameter.as_ref()
                && product.position_count() == parameter_count
            {
                // The whole product arrived by pointer (a borrowed or
                // materialized argument, such as a `T` parameter instantiated
                // at a tuple): pass each element in its own mode.
                let product_type = self.backend.compile_product_type(product)?;
                let indirect = self.backend.indirect_parameter_mask(&call.function_type);
                for (index, element) in product.iter_positions().enumerate() {
                    let field = self.backend.product_element_pointer(
                        product_type,
                        pointer,
                        index,
                        "argument.element",
                    )?;
                    slots[index] = Some(if indirect.get(index).copied().unwrap_or(false) {
                        field.into()
                    } else {
                        let element_type = self.backend.compile_type(&element.value_type)?;
                        let loaded = self
                            .backend
                            .builder
                            .build_load(element_type, field, "argument.element.value")
                            .map_err(compiler_diagnostic)?;
                        use inkwell::values::BasicValue;
                        loaded
                            .as_instruction_value()
                            .expect("a load is an instruction")
                            .set_alignment(
                                self.backend.target_data.get_abi_alignment(&element_type),
                            )
                            .map_err(|error| {
                                Diagnostic::new(call.origin.span.clone(), error.to_string())
                            })?;
                        loaded.into()
                    });
                }
            }
        }
        if !invoked || slots.iter().any(Option::is_none) {
            return Err(unsupported("incomplete call"));
        }
        self.ensure_callee_parts(&callee_value, &mut callee_parts)?;
        let mut values = hidden;
        values.extend(slots.into_iter().map(Option::unwrap));
        let binding = self
            .view
            .binding(owner, LoweredBindingSite::Call(id))
            .ok_or_else(|| unsupported("call binding"))?;
        let result = match &call.target {
            LoweredCallableTarget::DirectFunction {
                environment: route, ..
            } => {
                let LoweredBoundTarget::Instance(instance) = binding else {
                    return Err(unsupported("direct call binding"));
                };
                let function = self
                    .instances
                    .get(instance)
                    .copied()
                    .ok_or_else(|| unsupported("direct function declaration"))?;
                let pointer = match route {
                    LoweredCallEnvironment::None => self
                        .backend
                        .context
                        .ptr_type(AddressSpace::default())
                        .const_null(),
                    LoweredCallEnvironment::Current => environment
                        .closure_environment
                        .ok_or_else(|| unsupported("current closure environment"))?,
                    LoweredCallEnvironment::CallerLocation(location) => {
                        self.caller_location_pointer(*location, environment, &call.origin.span)?
                    }
                };
                if self.view.instance_is_dynamic(*instance) {
                    let value = self.emit_concrete_dynamic_call(
                        owner, id, *instance, &call, pointer, &values,
                    )?;
                    self.emit_call_cleanup(owner, id, cleanups, &call.origin.span)?;
                    return Ok(value);
                }
                let mut arguments = vec![pointer.into()];
                arguments.extend(values);
                let result = self
                    .backend
                    .builder
                    .build_direct_call(function, &arguments, "call")
                    .map_err(compiler_diagnostic)?;
                Ok(result.try_as_basic_value().basic().map_or_else(
                    || self.backend.unit_value(),
                    |value| value.as_any_value_enum(),
                ))
            }
            LoweredCallableTarget::Intrinsic { intrinsic, .. } => {
                if !matches!(binding, LoweredBoundTarget::Route(_)) {
                    return Err(unsupported("intrinsic call binding"));
                }
                self.emit_intrinsic(owner, &call, id, *intrinsic, &values, environment)
            }
            LoweredCallableTarget::IndirectClosure { .. } => {
                if !matches!(binding, LoweredBoundTarget::Route(_)) {
                    return Err(unsupported("indirect call binding"));
                }
                let (code, pointer) = callee_parts.ok_or_else(|| unsupported("indirect callee"))?;
                if call.scheme.is_some() {
                    let value = self
                        .emit_concrete_polymorphic_call(owner, id, &call, code, pointer, &values)?;
                    self.emit_call_cleanup(owner, id, cleanups, &call.origin.span)?;
                    return Ok(value);
                }
                let mut arguments = vec![pointer.into()];
                arguments.extend(values);
                let signature = self
                    .backend
                    .compile_closure_function_type(&call.function_type)?;
                let result = self
                    .backend
                    .builder
                    .build_indirect_call(signature, code, &arguments, "closure.call")
                    .map_err(compiler_diagnostic)?;
                Ok(result.try_as_basic_value().basic().map_or_else(
                    || self.backend.unit_value(),
                    |value| value.as_any_value_enum(),
                ))
            }
            LoweredCallableTarget::ExternalFunction { symbol } => {
                if !matches!(binding, LoweredBoundTarget::Route(_)) {
                    return Err(unsupported("extern call binding"));
                }
                let function = self
                    .externs
                    .get(symbol)
                    .copied()
                    .or_else(|| {
                        let name = &self.view.symbol(*symbol)?.name;
                        self.backend.llvm_module.get_function(name)
                    })
                    .ok_or_else(|| unsupported("foreign symbol declaration"))?;
                let signature = self
                    .backend
                    .compile_native_function_type(&call.function_type)?;
                let result = if function.get_type() == signature {
                    self.backend
                        .builder
                        .build_direct_call(function, &values, "extern.call")
                } else {
                    let pointer = function.as_global_value().as_pointer_value();
                    let pointer_type = self.backend.context.ptr_type(AddressSpace::default());
                    let cast = self
                        .backend
                        .builder
                        .build_pointer_cast(pointer, pointer_type, "extern.cast")
                        .map_err(compiler_diagnostic)?;
                    self.backend.builder.build_indirect_call(
                        signature,
                        cast,
                        &values,
                        "extern.call",
                    )
                }
                .map_err(compiler_diagnostic)?;
                Ok(result.try_as_basic_value().basic().map_or_else(
                    || self.backend.unit_value(),
                    |value| value.as_any_value_enum(),
                ))
            }
            LoweredCallableTarget::Constructor { type_id, .. } => {
                let basic = values
                    .iter()
                    .map(|value| {
                        BasicValueEnum::try_from(*value).map_err(|_| {
                            Diagnostic::new(
                                call.origin.span.clone(),
                                "constructor argument is not first-class",
                            )
                        })
                    })
                    .collect::<CodeGenerationResult<Vec<_>>>()?;
                let mut result_type = &call.result_type;
                while let CheckedType::Wrapper { representation, .. } = result_type {
                    result_type = representation;
                }
                let value = if basic.len() > 1
                    && let CheckedType::Product(product) = result_type
                    && product.position_count() == basic.len()
                {
                    self.backend.build_checked_product_value(
                        product,
                        &basic,
                        call.origin.span.clone(),
                    )?
                } else {
                    self.backend
                        .build_product_value(&basic, call.origin.span.clone())?
                };
                let value: BasicValueEnum<'context> = if self.view.is_syntax_node_id(*type_id) {
                    self.backend
                        .build_syntax_node_box(value, None, call.origin.span.clone())?
                        .into()
                } else {
                    value
                };
                Ok(value.as_any_value_enum())
            }
            // Trait implementation selection is already closed into a catalog binding.
            LoweredCallableTarget::TraitImplementation { .. }
            | LoweredCallableTarget::StructuralTraitMethod { .. } => {
                let function =
                    self.bound_function(owner, LoweredBindingSite::Call(id), &call.origin.span)?;
                let pointer = match call.caller_location {
                    Some(location) => {
                        self.caller_location_pointer(location, environment, &call.origin.span)?
                    }
                    None => self
                        .backend
                        .context
                        .ptr_type(AddressSpace::default())
                        .const_null(),
                };
                self.emit_structural_call(owner, &call, function, pointer, &values)
            }
        };
        let value = result?;
        self.emit_call_cleanup(owner, id, cleanups, &call.origin.span)?;
        Ok(value)
    }

    /// The post-call cleanup hook. Call temporaries are dropped in reverse
    /// collection order; each drop expands the glue named by its own
    /// `CallTemporary` use record.
    fn emit_call_cleanup(
        &self,
        owner: EmissionOwner,
        call_id: LoweredCallId,
        temporaries: Vec<(usize, DropSource<'context>)>,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<()> {
        for (argument, source) in temporaries.into_iter().rev() {
            self.emit_drop_site(
                owner,
                crate::ArtifactUseSite::CallTemporary {
                    call: call_id,
                    argument,
                },
                source,
                span,
            )?;
        }
        Ok(())
    }

    /// Compile call expression's trait/structural branch: a direct call
    /// (`trait.call`) whose environment is null, or the caller location for
    /// a `@track_caller` trait member.
    fn emit_structural_call(
        &mut self,
        _owner: EmissionOwner,
        call: &crate::LoweredCall,
        function: FunctionValue<'context>,
        environment: inkwell::values::PointerValue<'context>,
        values: &[BasicMetadataValueEnum<'context>],
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let mut arguments = vec![environment.into()];
        arguments.extend(values.iter().copied());
        let result = self
            .backend
            .builder
            .build_direct_call(function, &arguments, "trait.call")
            .map_err(|error| Diagnostic::new(call.origin.span.clone(), error.to_string()))?;
        Ok(result.try_as_basic_value().basic().map_or_else(
            || self.backend.unit_value(),
            |value| value.as_any_value_enum(),
        ))
    }

    /// Check the symbol's binding cell state when it has a cell, else the
    /// module global's state when it has one, and do nothing otherwise.
    fn check_symbol_initialization(
        &self,
        owner: EmissionOwner,
        environment: &FunctionEnvironment<'context>,
        symbol: SymbolId,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<()> {
        if let Some(cell) = environment.binding_cells.get(&symbol).copied() {
            let state = if self.view.initialization_state_only(owner, symbol) {
                cell
            } else {
                let cell_type = self.binding_cell_type(owner, symbol)?;
                self.backend
                    .builder
                    .build_struct_gep(cell_type, cell, 1, "binding.state")
                    .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?
            };
            return self.backend.build_initialization_check(state, span.clone());
        }
        if let Some(state) = self.initialization_states.get(&symbol) {
            return self
                .backend
                .build_initialization_check(state.as_pointer_value(), span.clone());
        }
        Ok(())
    }

    /// One call argument's value: a place-backed pointer for the pointer pass
    /// modes, or the evaluated value materialized according to the recorded
    /// pass mode. Intrinsic routes evaluate by value using the recorded layout.
    #[allow(clippy::too_many_arguments)]
    fn assemble_call_argument(
        &mut self,
        owner: EmissionOwner,
        call_id: LoweredCallId,
        record_index: usize,
        record: &LoweredCallArgument,
        expression: Option<ExpressionId>,
        by_value_route: bool,
        environment: &mut FunctionEnvironment<'context>,
        cleanups: &mut Vec<(usize, DropSource<'context>)>,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<BasicMetadataValueEnum<'context>> {
        let Some(expression) = expression else {
            // a block argument builds the thunk's closure over the
            // current environment.
            let value =
                self.build_thunk_closure(owner, call_id, record_index, environment, span)?;
            return self.pass_computed_argument(
                record,
                record_index,
                value,
                by_value_route,
                cleanups,
            );
        };
        if !by_value_route
            && matches!(
                record.pass_mode,
                LoweredArgumentPassMode::BorrowedPointer | LoweredArgumentPassMode::MutablePlace
            )
            && let Some(place) = record.place
            // A borrowed argument rooted in a plain `let` local passes a
            // copy of the value below, as it always has; only index reads
            // need the local's stack copy as a place.
            && !(record.pass_mode == LoweredArgumentPassMode::BorrowedPointer
                && self.place_rooted_in_plain_local(owner, place, environment))
            // A place holds the value before its coercion, so a borrowed
            // argument that changes representation passes a copy as well.
            && !(record.pass_mode == LoweredArgumentPassMode::BorrowedPointer
                && self.view.expression(owner, expression).is_some_and(|record| {
                    record
                        .coercion_plan
                        .as_ref()
                        .is_some_and(|plan| !matches!(plan, crate::LoweredCoercionPlan::Identity))
                }))
        {
            match self.emit_place_pointer(owner, place, environment) {
                Ok(pointer) => {
                    if record.pass_mode == LoweredArgumentPassMode::MutablePlace
                        && let Some(place) = self.view.place(owner, place)
                        && let crate::LoweredPlaceKind::Symbol { symbol } = place.kind
                        && environment.split_parameter_pointers.contains_key(&symbol)
                    {
                        environment.split_call_writebacks.push((
                            symbol,
                            pointer,
                            place.value_type.clone(),
                        ));
                    }
                    return Ok(pointer.into());
                }
                // A borrowed argument falls back to a materialized copy when
                // its possibly place-rooted operand is not actually
                // addressable; the mutation path has no fallback. An indexed
                // place stays a diagnostic.
                Err(error) => {
                    if record.pass_mode != LoweredArgumentPassMode::BorrowedPointer
                        || is_indexed_place_error(&error)
                    {
                        return Err(error);
                    }
                }
            }
        }
        let value = self.emit_expression(owner, expression, environment)?;
        if environment.returned {
            return Ok(value_as_basic(self.backend.unit_value())
                .ok_or_else(|| {
                    internal_invariant(
                        staple_syntax::Span::Compiler,
                        "Unit has an LLVM basic-value representation",
                    )
                })?
                .into());
        }
        let value = value_as_basic(value).ok_or_else(|| {
            Diagnostic::new(
                self.view
                    .expression(owner, expression)
                    .map(|record| record.origin.span.clone())
                    .unwrap_or(staple_syntax::Span::Compiler),
                "call argument is not a first-class value",
            )
        })?;
        self.pass_computed_argument(record, record_index, value, by_value_route, cleanups)
    }

    /// One block argument's closure: the thunk instance's function
    /// paired with a fresh capture environment built from the current scope.
    fn build_thunk_closure(
        &mut self,
        owner: EmissionOwner,
        call_id: LoweredCallId,
        record_index: usize,
        environment: &FunctionEnvironment<'context>,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<BasicValueEnum<'context>> {
        let binding = self
            .view
            .binding(
                owner,
                LoweredBindingSite::CallArgumentThunk {
                    call: call_id,
                    argument: record_index,
                },
            )
            .ok_or_else(|| Diagnostic::new(span.clone(), "block argument has no binding"))?;
        let LoweredBoundTarget::Instance(instance) = binding else {
            return Err(Diagnostic::new(
                span.clone(),
                "block argument is not bound to an instance",
            ));
        };
        let instance = *instance;
        let function = self
            .instances
            .get(&instance)
            .copied()
            .ok_or_else(|| Diagnostic::new(span.clone(), "closure instance is not declared"))?;
        let body = self
            .view
            .instance(instance)
            .and_then(|record| record.body.as_ref())
            .ok_or_else(|| Diagnostic::new(span.clone(), "closure instance has no body"))?;
        let pointer = self.build_capture_environment_value(owner, body, environment, span)?;
        // The closure installs its environment finalizer exactly when lowering
        // recorded the thunk argument's environment use.
        if let Some(finalizer) = self.site_finalizer(
            owner,
            crate::ArtifactUseSite::ThunkArgumentEnvironment {
                call: call_id,
                argument: record_index,
            },
        ) {
            self.backend.set_gc_finalizer(pointer, finalizer)?;
        }
        self.backend
            .build_closure_value(function, pointer)
            .map(|closure| closure.into())
    }

    /// Builds an instance's capture environment from the current scope.
    /// Empty captures produce a null pointer. Capture order, storage kinds,
    /// and finalizer uses come from the lowered body and artifact plans.
    fn build_capture_environment_value(
        &mut self,
        owner: EmissionOwner,
        body: &crate::LoweredInstanceBody,
        environment: &FunctionEnvironment<'context>,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<PointerValue<'context>> {
        if body.captures.is_empty() {
            return Ok(self
                .backend
                .context
                .ptr_type(AddressSpace::default())
                .const_null());
        }
        let fields = body
            .captures
            .iter()
            .map(|capture| self.capture_field_type(capture))
            .collect::<CodeGenerationResult<Vec<_>>>()?;
        let environment_type = self.backend.capture_environment_type(&fields);
        let mut environment_value = environment_type.const_zero();
        for (index, capture) in body.captures.iter().enumerate() {
            let stored = self.capture_value(owner, capture, environment, span)?;
            environment_value = self.backend.insert_capture(
                environment_value,
                stored,
                index as u32,
                span.clone(),
            )?;
        }
        self.backend
            .allocate_capture_environment(environment_type, environment_value, span.clone())
    }

    /// Reads an instance capture. Cell, initialization-state, derived, and borrowed
    /// captures store pointers; other captures store their values.
    fn capture_value(
        &mut self,
        owner: EmissionOwner,
        capture: &LoweredInstanceCapture,
        environment: &FunctionEnvironment<'context>,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<BasicValueEnum<'context>> {
        let symbol = capture.capture.symbol;
        if self.capture_stores_pointer(capture)
            && self.capture_is_parameter_pointer(capture)
            && matches!(&capture.value_type, CheckedType::Product(product) if product.slotted && product.position_count() > 1)
        {
            return self.split_capture_pointer(symbol, &capture.value_type, environment, span);
        }
        if capture.requires_initialization_state || capture.mutable_storage || capture.derived {
            let pointer = environment
                .parameter_pointers
                .get(&symbol)
                .copied()
                .or_else(|| environment.binding_cells.get(&symbol).copied())
                .ok_or_else(|| {
                    Diagnostic::new(span.clone(), "captured binding cell is not available")
                })?;
            return Ok(pointer.into());
        }
        if capture.capture.borrowed {
            let pointer = environment
                .parameter_pointers
                .get(&symbol)
                .copied()
                .ok_or_else(|| {
                    Diagnostic::new(span.clone(), "borrowed parameter storage is not available")
                })?;
            return Ok(pointer.into());
        }
        let value =
            self.load_symbol_value(owner, symbol, false, &capture.value_type, span, environment)?;
        value_as_basic(value)
            .ok_or_else(|| Diagnostic::new(span.clone(), "captured value is not first-class"))
    }

    /// Materialize an already-evaluated value according to its recorded pass
    /// mode. Spread elements are evaluated once, so they cannot re-evaluate
    /// their expression; their placements never have a source place.
    fn pass_computed_argument(
        &self,
        record: &LoweredCallArgument,
        record_index: usize,
        value: BasicValueEnum<'context>,
        by_value_route: bool,
        cleanups: &mut Vec<(usize, DropSource<'context>)>,
    ) -> CodeGenerationResult<BasicMetadataValueEnum<'context>> {
        if by_value_route || record.pass_mode == LoweredArgumentPassMode::Value {
            // A native extern borrows its arguments as call-scoped views.
            if record.drops_after_call {
                cleanups.push((record_index, DropSource::Value(value)));
            }
            return Ok(value.into());
        }
        let llvm_type = self.backend.compile_type(&record.expected)?;
        let name = match record.pass_mode {
            LoweredArgumentPassMode::MutablePlace => "mutation.temporary",
            _ => "borrow.temporary",
        };
        let pointer = self.backend.build_argument_temporary(
            value,
            llvm_type,
            name,
            staple_syntax::Span::Compiler,
        )?;
        if record.drops_after_call {
            cleanups.push((record_index, DropSource::Temporary(pointer)));
        }
        Ok(pointer.into())
    }

    /// One spread step: evaluate the operand once and extract each mapped
    /// element into its destination slot per the slot's recorded pass mode.
    #[allow(clippy::too_many_arguments)]
    fn emit_spread_arguments(
        &mut self,
        owner: EmissionOwner,
        call: &crate::LoweredCall,
        expression: ExpressionId,
        mappings: &[(usize, usize)],
        by_value_route: bool,
        environment: &mut FunctionEnvironment<'context>,
        cleanups: &mut Vec<(usize, DropSource<'context>)>,
        slots: &mut [Option<BasicMetadataValueEnum<'context>>],
    ) -> CodeGenerationResult<()> {
        let base_place = if !by_value_route {
            mappings.iter().find_map(|(_, slot)| {
                let record = call.arguments.get(*slot)?;
                let place = self.view.place(owner, record.place?)?;
                match place.kind {
                    crate::LoweredPlaceKind::ProductElement { base, .. } => Some(base),
                    _ => None,
                }
            })
        } else {
            None
        };
        let split_pointers = base_place.and_then(|place| {
            let place = self.view.place(owner, place)?;
            let crate::LoweredPlaceKind::Symbol { symbol } = place.kind else {
                return None;
            };
            environment.split_parameter_pointers.get(&symbol).cloned()
        });
        // A split mutable parameter already supplies each slot's storage.
        // Forward those places directly rather than rebuilding an aggregate.
        if let Some(pointers) = &split_pointers
            && mappings.iter().all(|(_, slot)| {
                call.arguments
                    .get(*slot)
                    .is_some_and(|record| record.pass_mode == LoweredArgumentPassMode::MutablePlace)
            })
        {
            for (source, slot) in mappings {
                let pointer = pointers.get(*source).copied().ok_or_else(|| {
                    Diagnostic::new(
                        call.origin.span.clone(),
                        "split spread field is out of range",
                    )
                })?;
                place_argument_slot(slots, *slot, pointer.into(), &call.origin.span)?;
            }
            return Ok(());
        }
        let base_pointer = base_place
            .map(|place| self.emit_place_pointer(owner, place, environment))
            .transpose()?;
        let value = if let (Some(place), Some(pointer)) = (base_place, base_pointer) {
            let value_type = &self
                .view
                .place(owner, place)
                .expect("recorded spread base")
                .value_type;
            self.backend
                .builder
                .build_load(
                    self.backend.compile_type(value_type)?,
                    pointer,
                    "product.spread.value",
                )
                .map_err(compiler_diagnostic)?
                .as_any_value_enum()
        } else {
            self.emit_expression(owner, expression, environment)?
        };
        if base_pointer.is_some() {
            let operand = self
                .view
                .expression(owner, expression)
                .expect("recorded spread operand")
                .clone();
            self.release_moved_ownership(owner, environment, &operand)?;
        }
        if environment.returned {
            return Ok(());
        }
        if mappings.is_empty() {
            return Ok(());
        }
        let Some(BasicValueEnum::StructValue(product)) = value_as_basic(value) else {
            return Err(Diagnostic::new(
                call.origin.span.clone(),
                "product spread operand has an invalid representation",
            ));
        };
        for (source, slot) in mappings {
            let record = call.arguments.get(*slot).ok_or_else(|| {
                Diagnostic::new(call.origin.span.clone(), "missing spread argument record")
            })?;
            if record.pass_mode == LoweredArgumentPassMode::MutablePlace
                && let Some(pointers) = &split_pointers
            {
                let pointer = pointers.get(*source).copied().ok_or_else(|| {
                    Diagnostic::new(
                        call.origin.span.clone(),
                        "split spread field is out of range",
                    )
                })?;
                place_argument_slot(slots, *slot, pointer.into(), &call.origin.span)?;
                continue;
            }
            if let Some(pointer) = base_pointer
                && record.pass_mode == LoweredArgumentPassMode::MutablePlace
                && record.place.is_some()
            {
                let pointer = self.backend.product_element_pointer(
                    product.get_type(),
                    pointer,
                    *source,
                    "product.spread.place",
                )?;
                if record.drops_after_call {
                    cleanups.push((*slot, DropSource::Temporary(pointer)));
                }
                place_argument_slot(slots, *slot, pointer.into(), &call.origin.span)?;
                continue;
            }
            let element =
                self.backend
                    .extract_product_element(product, *source, "product.spread.element")?;
            let passed =
                self.pass_computed_argument(record, *slot, element, by_value_route, cleanups)?;
            place_argument_slot(slots, *slot, passed, &call.origin.span)?;
        }
        Ok(())
    }

    /// Emits a place pointer using recorded projections and resource providers.
    /// Symbol lookup prefers parameter pointers, then cells, then module globals.
    /// Whether a place's root is a plain `let` local: an SSA value with no
    /// parameter pointer, binding cell, or module global behind it.
    fn place_rooted_in_plain_local(
        &self,
        owner: EmissionOwner,
        id: crate::PlaceId,
        environment: &FunctionEnvironment<'context>,
    ) -> bool {
        let Some(place) = self.view.place(owner, id) else {
            return false;
        };
        match &place.kind {
            crate::LoweredPlaceKind::Symbol { symbol } => {
                environment.locals.contains_key(symbol)
                    && !environment.parameter_pointers.contains_key(symbol)
                    && !environment.binding_cells.contains_key(symbol)
                    && !self.storage.contains_key(symbol)
            }
            crate::LoweredPlaceKind::ProductElement { base, .. }
            | crate::LoweredPlaceKind::Representation { base } => {
                self.place_rooted_in_plain_local(owner, *base, environment)
            }
            _ => false,
        }
    }

    fn emit_place_pointer(
        &mut self,
        owner: EmissionOwner,
        id: crate::PlaceId,
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<PointerValue<'context>> {
        let place = self.view.place(owner, id).ok_or_else(|| {
            Diagnostic::new(staple_syntax::Span::Compiler, "missing lowered place")
        })?;
        let unsupported = |family| {
            Diagnostic::new(
                place.origin.span.clone(),
                format!(
                    "lowered emitter: internal invariant violated: {family} is missing or malformed"
                ),
            )
        };
        match &place.kind {
            crate::LoweredPlaceKind::Symbol { symbol } => {
                if environment.split_parameter_pointers.contains_key(symbol) {
                    let value = self.load_symbol_value(
                        owner,
                        *symbol,
                        false,
                        &place.value_type,
                        &place.origin.span,
                        environment,
                    )?;
                    let value = value_as_basic(value).ok_or_else(|| {
                        Diagnostic::new(place.origin.span.clone(), "invalid split parameter value")
                    })?;
                    let pointer = self
                        .backend
                        .entry_builder()
                        .build_alloca(value.get_type(), "parameter.aggregate")
                        .map_err(compiler_diagnostic)?;
                    self.backend
                        .builder
                        .build_store(pointer, value)
                        .map_err(compiler_diagnostic)?;
                    return Ok(pointer);
                }
                if let Some(pointer) = environment.parameter_pointers.get(symbol).copied() {
                    return Ok(pointer);
                }
                if let Some(cell) = environment.binding_cells.get(symbol).copied() {
                    let cell_type = self.binding_cell_type(owner, *symbol)?;
                    return self
                        .backend
                        .builder
                        .build_struct_gep(cell_type, cell, 0, "binding.value")
                        .map_err(compiler_diagnostic);
                }
                if let Some(global) = self.storage.get(symbol).copied() {
                    return Ok(global.as_pointer_value());
                }
                // A plain `let` local is an SSA value. It cannot be assigned
                // through a place, so a read-only place (the target of an
                // index read) is a stack copy of it.
                if let Some(value) = environment.locals.get(symbol).copied()
                    && let Ok(value) = BasicValueEnum::try_from(value)
                {
                    let slot = self
                        .backend
                        .entry_builder()
                        .build_alloca(value.get_type(), "borrow.temporary")
                        .map_err(compiler_diagnostic)?;
                    self.backend
                        .builder
                        .build_store(slot, value)
                        .map_err(compiler_diagnostic)?;
                    return Ok(slot);
                }
                Err(unsupported("place"))
            }
            crate::LoweredPlaceKind::CapturedCell { symbol } => {
                let cell = environment
                    .binding_cells
                    .get(symbol)
                    .copied()
                    .ok_or_else(|| {
                        Diagnostic::new(place.origin.span.clone(), "captured cell is not available")
                    })?;
                let cell_type = self.binding_cell_type(owner, *symbol)?;
                self.backend
                    .builder
                    .build_struct_gep(cell_type, cell, 0, "binding.value")
                    .map_err(compiler_diagnostic)
            }
            crate::LoweredPlaceKind::Resource { use_ } => {
                let use_record = self.view.resource_use(owner, *use_).ok_or_else(|| {
                    Diagnostic::new(place.origin.span.clone(), "missing resource use")
                })?;
                let provider = use_record.provider.ok_or_else(|| {
                    Diagnostic::new(
                        place.origin.span.clone(),
                        "resource place has no selected provider",
                    )
                })?;
                let bound = environment.resources.get(&provider).ok_or_else(|| {
                    Diagnostic::new(
                        place.origin.span.clone(),
                        format!(
                            "resource `{}` is not available",
                            use_record.resource.value_type
                        ),
                    )
                })?;
                if !bound.indirect {
                    return Err(Diagnostic::new(
                        place.origin.span.clone(),
                        format!("resource `{}` is not mutable", bound.resource.value_type),
                    ));
                }
                value_as_basic(bound.value)
                    .map(|value| value.into_pointer_value())
                    .ok_or_else(|| {
                        Diagnostic::new(
                            place.origin.span.clone(),
                            "resource address is not first-class",
                        )
                    })
            }
            // A non-place base is materialized so it can be mutated.
            crate::LoweredPlaceKind::Temporary { expression } => {
                let value = self.emit_expression(owner, *expression, environment)?;
                let value = value_as_basic(value).ok_or_else(|| {
                    Diagnostic::new(place.origin.span.clone(), "argument is not storable")
                })?;
                let llvm_type = self.backend.compile_type(&place.value_type)?;
                self.backend.build_argument_temporary(
                    value,
                    llvm_type,
                    "mutation.temporary",
                    place.origin.span.clone(),
                )
            }
            // A `Shared` payload chain: shared payload pointer leaves the
            // final payload address in place.
            crate::LoweredPlaceKind::Dereference {
                reference,
                dereference,
            } => {
                let value = self.emit_expression(owner, *reference, environment)?;
                self.backend
                    .shared_payload_pointer(value, dereference, place.origin.span.clone())
            }
            crate::LoweredPlaceKind::ProductElement { base, index, slice } => {
                let base_place = self.view.place(owner, *base).ok_or_else(|| {
                    Diagnostic::new(place.origin.span.clone(), "missing base place")
                })?;
                if !*slice
                    && let crate::LoweredPlaceKind::Symbol { symbol } = base_place.kind
                    && let Some(pointers) = environment.split_parameter_pointers.get(&symbol)
                {
                    return pointers.get(*index).copied().ok_or_else(|| {
                        Diagnostic::new(
                            place.origin.span.clone(),
                            "split parameter field is out of range",
                        )
                    });
                }
                if *slice {
                    // The emitter evaluates the SharedBuffer value, then loads its
                    // header length and bounds-checks the fixed index.
                    let value = match &base_place.kind {
                        crate::LoweredPlaceKind::Symbol { symbol }
                        | crate::LoweredPlaceKind::CapturedCell { symbol } => {
                            let check = self.view.symbol(*symbol).is_some_and(|symbol| {
                                symbol.requires_initialization_check || symbol.mutable_storage
                            });
                            self.load_symbol_value(
                                owner,
                                *symbol,
                                check,
                                &base_place.value_type,
                                &place.origin.span,
                                environment,
                            )?
                        }
                        _ => {
                            let pointer = self.emit_place_pointer(owner, *base, environment)?;
                            let llvm_type = self.backend.compile_type(&base_place.value_type)?;
                            self.backend
                                .builder
                                .build_load(llvm_type, pointer, "shared_buffer.place.value")
                                .map(|value| value.as_any_value_enum())
                                .map_err(compiler_diagnostic)?
                        }
                    };
                    let Some(BasicValueEnum::PointerValue(buffer)) = value_as_basic(value) else {
                        return Err(Diagnostic::new(
                            place.origin.span.clone(),
                            "invalid SharedBuffer place",
                        ));
                    };
                    let position = self.backend.size_type.const_int(*index as u64, false);
                    let element_type = self.backend.compile_type(&place.value_type)?;
                    return self.backend.build_shared_buffer_get_shared(
                        buffer,
                        position,
                        element_type,
                        place.origin.span.clone(),
                    );
                }
                // The emitter checks a mutable symbol base's initialization before
                // projecting a field.
                if let crate::LoweredPlaceKind::Symbol { symbol }
                | crate::LoweredPlaceKind::CapturedCell { symbol } = &base_place.kind
                    && self
                        .view
                        .symbol(*symbol)
                        .is_some_and(|symbol| symbol.mutable_storage)
                {
                    self.check_symbol_initialization(
                        owner,
                        environment,
                        *symbol,
                        &place.origin.span,
                    )?;
                }
                let pointer = self.emit_place_pointer(owner, *base, environment)?;
                let pointer = self.syntax_node_place_contents(
                    pointer,
                    &base_place.value_type,
                    &place.origin.span,
                )?;
                let container_type =
                    super::layout::strip_place_wrappers(base_place.value_type.clone());
                let BasicTypeEnum::StructType(container_llvm) =
                    self.backend.compile_type(&container_type)?
                else {
                    return Err(Diagnostic::new(
                        place.origin.span.clone(),
                        "access place is not a product",
                    ));
                };
                self.backend
                    .product_element_pointer(container_llvm, pointer, *index, "place.field")
            }
            // A wrapper representation read is the base place itself.
            crate::LoweredPlaceKind::Representation { base } => {
                let base_type = self
                    .view
                    .place(owner, *base)
                    .map(|place| place.value_type.clone())
                    .ok_or_else(|| {
                        Diagnostic::new(place.origin.span.clone(), "missing base place")
                    })?;
                let pointer = self.emit_place_pointer(owner, *base, environment)?;
                self.syntax_node_place_contents(pointer, &base_type, &place.origin.span)
            }
            // An indexed place is an assignment target dispatched through
            // `MutateIndex`, never a pointer.
            crate::LoweredPlaceKind::Indexed { .. } => Err(unsupported("indexed place")),
        }
    }

    fn access_base_type(
        &self,
        owner: EmissionOwner,
        base: ExpressionId,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<CheckedType> {
        self.view
            .expression(owner, base)
            .map(|expression| expression.value_type.clone())
            .ok_or_else(|| Diagnostic::new(span.clone(), "missing access base"))
    }

    /// What a value holds when its representation is read: the contents of the
    /// box for a syntax node, and the value itself for anything else.
    fn syntax_node_contents(
        &mut self,
        value: AnyValueEnum<'context>,
        value_type: &CheckedType,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let CheckedType::Wrapper {
            id, representation, ..
        } = value_type.desugared()
        else {
            return Ok(value);
        };
        if !self.view.is_syntax_node_id(*id) {
            return Ok(value);
        }
        let Some(BasicValueEnum::PointerValue(node)) = value_as_basic(value) else {
            return Err(Diagnostic::new(
                span.clone(),
                "syntax node value is not a box",
            ));
        };
        let representation = self.backend.compile_type(representation)?;
        self.backend
            .load_syntax_node_representation(node, representation)
            .map(|contents| contents.as_any_value_enum())
    }

    /// The address a field of `value_type` is reached from, given the place
    /// holding that value. A syntax node's place holds the pointer to its box,
    /// and its fields live inside the box, so writing one changes the node in
    /// place and leaves its origin alone. Any other value is its own contents.
    fn syntax_node_place_contents(
        &mut self,
        place: PointerValue<'context>,
        value_type: &CheckedType,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<PointerValue<'context>> {
        let value_type = value_type.desugared();
        let CheckedType::Wrapper {
            id, representation, ..
        } = value_type
        else {
            return Ok(place);
        };
        if !self.view.is_syntax_node_id(*id) {
            return Ok(place);
        }
        let pointer_type = self.backend.context.ptr_type(AddressSpace::default());
        let node = self
            .backend
            .builder
            .build_load(pointer_type, place, "syntax.node.box")
            .map_err(compiler_diagnostic)?;
        let BasicValueEnum::PointerValue(node) = node else {
            return Err(Diagnostic::new(
                span.clone(),
                "syntax node place does not hold a box",
            ));
        };
        let representation = self.backend.compile_type(representation)?;
        self.backend
            .syntax_node_representation_pointer(node, representation)
    }

    /// Native owner allocations may be replaced while the replacement expression
    /// runs. Resolve their payload addresses only after evaluating that expression.
    fn place_crosses_unique(&self, owner: EmissionOwner, id: crate::PlaceId) -> bool {
        let Some(place) = self.view.place(owner, id) else {
            return false;
        };
        match &place.kind {
            crate::LoweredPlaceKind::Dereference {
                reference,
                dereference,
            } => {
                let Some(expression) = self.view.expression(owner, *reference) else {
                    return false;
                };
                let mut current = expression.value_type.clone();
                for payload in dereference {
                    current = super::layout::strip_place_wrappers(current);
                    if current.unique_payload().is_some() {
                        return true;
                    }
                    current = payload.clone();
                }
                false
            }
            crate::LoweredPlaceKind::ProductElement { base, .. }
            | crate::LoweredPlaceKind::Representation { base }
            | crate::LoweredPlaceKind::Indexed { base, .. } => {
                self.place_crosses_unique(owner, *base)
            }
            _ => false,
        }
    }

    /// Emits an assignment. Indexed targets use MutateIndex; other targets drop
    /// the replaced value, store through the place pointer, update initialization
    /// state, and notify the recorded signal root.
    fn emit_assignment(
        &mut self,
        owner: EmissionOwner,
        id: crate::ItemId,
        assignment: &crate::LoweredAssignmentItem,
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<()> {
        let place = self
            .view
            .place(owner, assignment.target)
            .ok_or_else(|| Diagnostic::new(staple_syntax::Span::Compiler, "missing lowered place"))?
            .clone();
        if matches!(place.kind, crate::LoweredPlaceKind::Indexed { .. }) {
            return self.emit_mutate_index_assignment(owner, id, assignment, &place, environment);
        }
        let span = place.origin.span.clone();
        let split = match &place.kind {
            crate::LoweredPlaceKind::Symbol { symbol } => {
                environment.split_parameter_pointers.get(symbol).cloned()
            }
            _ => None,
        };
        let deferred = self.place_crosses_unique(owner, assignment.target);
        let mut pointer = if split.is_some() || deferred {
            None
        } else {
            Some(self.emit_place_pointer(owner, assignment.target, environment)?)
        };
        let value = self.emit_expression(owner, assignment.value, environment)?;
        if environment.returned {
            return Ok(());
        }
        if deferred && split.is_none() {
            pointer = Some(self.emit_place_pointer(owner, assignment.target, environment)?);
        }
        let value = value_as_basic(value)
            .ok_or_else(|| Diagnostic::new(span.clone(), "assigned value is not storable"))?;
        // A `mut` parameter that may have been moved drops its old value only
        // while its live flag is set.
        let parameter_live = match &place.kind {
            crate::LoweredPlaceKind::Symbol { symbol } => {
                self.parameter_live_flag(environment, *symbol, false)?
            }
            _ => None,
        };
        // Assignment conditionally drops a binding cell's old value, or loads
        // `assignment.old` from the place; the owner's `ReplacedValue` use
        // record is the discriminant.
        if assignment.drop_previous {
            let guard = match parameter_live {
                Some(flag) => {
                    let function = self
                        .backend
                        .builder
                        .get_insert_block()
                        .and_then(|block| block.get_parent())
                        .ok_or_else(|| {
                            Diagnostic::new(span.clone(), "assignment is not in a function")
                        })?;
                    let drop_block = self
                        .backend
                        .context
                        .append_basic_block(function, "parameter.drop");
                    let done = self
                        .backend
                        .context
                        .append_basic_block(function, "parameter.drop.done");
                    let live = self
                        .backend
                        .builder
                        .build_load(self.backend.context.bool_type(), flag, "parameter.live")
                        .map_err(compiler_diagnostic)?
                        .into_int_value();
                    self.backend
                        .builder
                        .build_conditional_branch(live, drop_block, done)
                        .map_err(compiler_diagnostic)?;
                    self.backend.builder.position_at_end(drop_block);
                    Some(done)
                }
                None => None,
            };
            let cell = self
                .place_root_symbol(owner, assignment.target)
                .and_then(|symbol| environment.binding_cells.get(&symbol).copied());
            let source = match cell {
                Some(cell) => DropSource::Cell(cell),
                None => match pointer {
                    Some(pointer) => DropSource::Place(pointer),
                    None => {
                        let crate::LoweredPlaceKind::Symbol { symbol } = place.kind else {
                            unreachable!()
                        };
                        let old = self.load_symbol_value(
                            owner,
                            symbol,
                            false,
                            &place.value_type,
                            &span,
                            environment,
                        )?;
                        DropSource::Value(value_as_basic(old).ok_or_else(|| {
                            Diagnostic::new(span.clone(), "invalid split parameter value")
                        })?)
                    }
                },
            };
            self.emit_drop_site(
                owner,
                crate::ArtifactUseSite::ReplacedValue(id),
                source,
                &span,
            )?;
            if let Some(done) = guard {
                self.backend
                    .builder
                    .build_unconditional_branch(done)
                    .map_err(compiler_diagnostic)?;
                self.backend.builder.position_at_end(done);
            }
        }
        if let Some(flag) = parameter_live {
            self.backend
                .builder
                .build_store(flag, self.backend.context.bool_type().const_int(1, false))
                .map_err(compiler_diagnostic)?;
        }
        if let Some(pointers) = split {
            let product = value.into_struct_value();
            for (slot, pointer) in pointers.into_iter().enumerate() {
                let field = self
                    .backend
                    .extract_product_element(product, slot, "assigned.slot")?;
                self.backend
                    .builder
                    .build_store(pointer, field)
                    .map_err(compiler_diagnostic)?;
            }
        } else {
            self.backend
                .builder
                .build_store(pointer.expect("ordinary place pointer"), value)
                .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
        }
        // A field projection never initializes its base; the base is already
        // initialized (or the projection's own check traps). Its root symbol
        // exists here for notification only.
        if let Some(symbol) = assignment.initialization_symbol
            && !matches!(place.kind, crate::LoweredPlaceKind::ProductElement { .. })
        {
            self.store_local_initialization_state(owner, environment, symbol, 2, &span)?;
            self.store_initialization_state(symbol, 2)?;
        }
        if let Some(operation) = assignment.signal_notify {
            let symbol = self
                .view
                .reactive_operation(owner, operation)
                .and_then(|record| match &record.kind {
                    LoweredReactiveOperationKind::SignalNotify { symbol } => Some(*symbol),
                    _ => None,
                })
                .ok_or_else(|| Diagnostic::new(span.clone(), "invalid signal notify record"))?;
            if let Some(signal) = self.signal_metadata_value(owner, environment, symbol, &span)? {
                self.backend.build_reactive_runtime_call(
                    "__staple_signal_notify",
                    &[signal.into()],
                    None,
                    "signal.notify",
                    span.clone(),
                )?;
            }
        }
        Ok(())
    }

    /// The root symbol of a place, as place emission resolves it: a symbol
    /// place (direct or captured cell) or a representation base; product
    /// elements, temporaries, dereferences, resources, and indexed targets
    /// return `None`.
    fn place_root_symbol(&self, owner: EmissionOwner, id: crate::PlaceId) -> Option<SymbolId> {
        let place = self.view.place(owner, id)?;
        match &place.kind {
            crate::LoweredPlaceKind::Symbol { symbol }
            | crate::LoweredPlaceKind::CapturedCell { symbol } => Some(*symbol),
            crate::LoweredPlaceKind::Representation { base } => {
                self.place_root_symbol(owner, *base)
            }
            crate::LoweredPlaceKind::Temporary { .. }
            | crate::LoweredPlaceKind::Resource { .. }
            | crate::LoweredPlaceKind::Dereference { .. }
            | crate::LoweredPlaceKind::ProductElement { .. }
            | crate::LoweredPlaceKind::Indexed { .. } => None,
        }
    }

    /// Emits an indexed assignment through its bound MutateIndex callee. The
    /// base uses a place pointer or mutation temporary; the call passes base,
    /// position, and replacement after the null environment.
    fn emit_mutate_index_assignment(
        &mut self,
        owner: EmissionOwner,
        id: crate::ItemId,
        assignment: &crate::LoweredAssignmentItem,
        place: &crate::LoweredPlace,
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<()> {
        let span = place.origin.span.clone();
        let crate::LoweredPlaceKind::Indexed { base, index } = &place.kind else {
            return Err(internal_invariant(
                span,
                "indexed assignment dispatch requires an indexed place",
            ));
        };
        let binding = self
            .view
            .binding(owner, crate::LoweredBindingSite::IndexedAssignment(id))
            .ok_or_else(|| Diagnostic::new(span.clone(), "indexed assignment has no binding"))?;
        let function = match binding {
            crate::LoweredBoundTarget::Instance(instance) => {
                self.instances.get(instance).copied().ok_or_else(|| {
                    Diagnostic::new(span.clone(), "MutateIndex instance is not declared")
                })?
            }
            crate::LoweredBoundTarget::Artifact(ordinal) => self
                .artifacts
                .get(ordinal)
                .and_then(|functions| functions.first())
                .copied()
                .ok_or_else(|| {
                    Diagnostic::new(span.clone(), "MutateIndex artifact is not declared")
                })?,
            _ => {
                return Err(Diagnostic::new(
                    span.clone(),
                    "indexed assignment is not bound to a function",
                ));
            }
        };
        // Evaluate the position before the replacement; native payload addresses
        // are resolved afterwards because either operand may replace the owner.
        self.view.place(owner, *base).ok_or_else(|| {
            Diagnostic::new(span.clone(), "missing indexed assignment base place")
        })?;
        let deferred = self.place_crosses_unique(owner, *base);
        let pointer = if deferred {
            None
        } else {
            Some(self.emit_place_pointer(owner, *base, environment)?)
        };
        let position = self.emit_expression(owner, *index, environment)?;
        if environment.returned {
            return Ok(());
        }
        let replacement = self.emit_expression(owner, assignment.value, environment)?;
        if environment.returned {
            return Ok(());
        }
        let pointer = match pointer {
            Some(pointer) => pointer,
            None => self.emit_place_pointer(owner, *base, environment)?,
        };
        let position = value_as_basic(position).ok_or_else(|| {
            Diagnostic::new(span.clone(), "MutateIndex position is not first-class")
        })?;
        let replacement = value_as_basic(replacement).ok_or_else(|| {
            Diagnostic::new(span.clone(), "MutateIndex replacement is not first-class")
        })?;
        let arguments = [
            self.backend
                .context
                .ptr_type(AddressSpace::default())
                .const_null()
                .into(),
            pointer.into(),
            position.into(),
            replacement.into(),
        ];
        self.backend
            .builder
            .build_direct_call(function, &arguments, "mutate_index.call")
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
        // The materialized base is dropped after the call when lowering
        // recorded it.
        if assignment.drops_base_temporary {
            self.emit_drop_site(
                owner,
                crate::ArtifactUseSite::MutateIndexTemporary(id),
                DropSource::Temporary(pointer),
                &span,
            )?;
        }
        Ok(())
    }

    /// Emits an Index call. Recorded pass modes select a place pointer, mutation
    /// temporary, or borrowed temporary. Hidden resources precede visible operands.
    fn emit_index(
        &mut self,
        owner: EmissionOwner,
        id: ExpressionId,
        expression: &crate::LoweredExpression,
        index: &crate::LoweredIndex,
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let span = expression.origin.span.clone();
        let unsupported = |family| {
            Diagnostic::new(
                span.clone(),
                format!(
                    "lowered emitter: internal invariant violated: {family} is missing or malformed"
                ),
            )
        };
        let binding = self
            .view
            .binding(owner, crate::LoweredBindingSite::Index(id))
            .ok_or_else(|| unsupported("index binding"))?;
        let function = match binding {
            crate::LoweredBoundTarget::Instance(instance) => self
                .instances
                .get(instance)
                .copied()
                .ok_or_else(|| unsupported("index instance declaration"))?,
            // A structural `Index` method's body is emission; the declared
            // artifact is called like any other function.
            crate::LoweredBoundTarget::Artifact(ordinal) => self
                .artifacts
                .get(ordinal)
                .and_then(|functions| functions.first())
                .copied()
                .ok_or_else(|| unsupported("index artifact declaration"))?,
            _ => return Err(unsupported("index binding")),
        };
        let Some(method_type) = &index.method_type else {
            return Err(unsupported("index method type"));
        };
        if !method_type.effects.resources.is_empty() {
            return Err(unsupported("index resources"));
        }
        let types = flattened_parameter_types(&method_type.parameter);
        // Lowering records which operands pass by address; the
        // mutation mask is the checked method type's own fact.
        let mask = index.operands.indirect.clone();
        if mask.len() != types.len() {
            return Err(unsupported("index operand facts"));
        }
        let mutation_mask =
            super::abi::mutation_parameter_mask(types.len(), &method_type.mutations);
        let mut values: Vec<BasicMetadataValueEnum<'context>> = Vec::new();
        // Mutation temporaries are dropped after the call, in collection order;
        // the owned `IndexTemporary` use record names each site's glue.
        let mut whole_temporary: Option<PointerValue<'context>> = None;
        let mut temporaries: Vec<(usize, PointerValue<'context>)> = Vec::new();
        if !mask.iter().any(|indirect| *indirect) {
            for operand in [index.base, index.index] {
                let value = self.emit_expression(owner, operand, environment)?;
                if environment.returned {
                    return Ok(self.backend.unit_value());
                }
                values.push(
                    value_as_basic(value)
                        .ok_or_else(|| unsupported("index argument"))?
                        .into(),
                );
            }
        } else if index.whole_temporary {
            let mut elements = Vec::with_capacity(2);
            for operand in [index.base, index.index] {
                let value = self.emit_expression(owner, operand, environment)?;
                if environment.returned {
                    return Ok(self.backend.unit_value());
                }
                elements.push(value_as_basic(value).ok_or_else(|| unsupported("index argument"))?);
            }
            let product = if let CheckedType::Product(product) = method_type.parameter.as_ref() {
                self.backend
                    .build_checked_product_value(product, &elements, span.clone())?
            } else {
                self.backend.build_product_value(&elements, span.clone())?
            };
            let llvm_type = self.backend.compile_type(&method_type.parameter)?;
            let pointer = self.backend.build_argument_temporary(
                product,
                llvm_type,
                "mutation.temporary",
                span.clone(),
            )?;
            whole_temporary = Some(pointer);
            values.push(pointer.into());
        } else {
            for (element, operand) in [(0usize, index.base), (1usize, index.index)] {
                if element >= types.len() {
                    break;
                }
                let place = if element == 0 {
                    index.base_place
                } else {
                    index.index_place
                };
                if mask[element] {
                    if mutation_mask[element] {
                        if let Some(place) = place {
                            let pointer = self.emit_place_pointer(owner, place, environment)?;
                            values.push(pointer.into());
                        } else {
                            let value = self.emit_expression(owner, operand, environment)?;
                            if environment.returned {
                                return Ok(self.backend.unit_value());
                            }
                            let value = value_as_basic(value)
                                .ok_or_else(|| unsupported("index argument"))?;
                            let llvm_type = self.backend.compile_type(types[element])?;
                            let pointer = self.backend.build_argument_temporary(
                                value,
                                llvm_type,
                                "mutation.temporary",
                                span.clone(),
                            )?;
                            if index
                                .operands
                                .drops_after_call
                                .get(element)
                                .copied()
                                .unwrap_or(false)
                            {
                                temporaries.push((element, pointer));
                            }
                            values.push(pointer.into());
                        }
                    } else {
                        // A recorded place is always used; a place that
                        // cannot be emitted is a diagnostic, never a silent
                        // fallback to a borrowed copy.
                        let pointer = match place {
                            Some(place) => {
                                Some(self.emit_place_pointer(owner, place, environment)?)
                            }
                            None => None,
                        };
                        match pointer {
                            Some(pointer) => values.push(pointer.into()),
                            None => {
                                let value = self.emit_expression(owner, operand, environment)?;
                                if environment.returned {
                                    return Ok(self.backend.unit_value());
                                }
                                let value = value_as_basic(value)
                                    .ok_or_else(|| unsupported("index argument"))?;
                                let llvm_type = self.backend.compile_type(types[element])?;
                                let pointer = self.backend.build_argument_temporary(
                                    value,
                                    llvm_type,
                                    "borrow.temporary",
                                    span.clone(),
                                )?;
                                values.push(pointer.into());
                            }
                        }
                    }
                } else {
                    let value = self.emit_expression(owner, operand, environment)?;
                    if environment.returned {
                        return Ok(self.backend.unit_value());
                    }
                    values.push(
                        value_as_basic(value)
                            .ok_or_else(|| unsupported("index argument"))?
                            .into(),
                    );
                }
            }
        }
        let mut arguments = vec![
            self.backend
                .context
                .ptr_type(AddressSpace::default())
                .const_null()
                .into(),
        ];
        arguments.extend(values);
        let result = self
            .backend
            .builder
            .build_direct_call(function, &arguments, "index.call")
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?
            .try_as_basic_value()
            .basic()
            .ok_or_else(|| Diagnostic::new(span.clone(), "Index result is not first-class"))?;
        // The recorded operand temporaries are dropped after the call in
        // reverse collection order.
        if index.operands.whole_drops_after_call
            && let Some(pointer) = whole_temporary
        {
            self.emit_drop_site(
                owner,
                crate::ArtifactUseSite::IndexTemporary {
                    expression: id,
                    operand: None,
                },
                DropSource::Temporary(pointer),
                &span,
            )?;
        }
        for (operand, pointer) in temporaries.into_iter().rev() {
            self.emit_drop_site(
                owner,
                crate::ArtifactUseSite::IndexTemporary {
                    expression: id,
                    operand: Some(operand),
                },
                DropSource::Temporary(pointer),
                &span,
            )?;
        }
        Ok(result.as_any_value_enum())
    }

    /// Extracts an indirect call's code and environment pointers once, after
    /// visible argument evaluation and before hidden resources.
    fn ensure_callee_parts(
        &self,
        closure: &Option<inkwell::values::StructValue<'context>>,
        parts: &mut Option<(PointerValue<'context>, PointerValue<'context>)>,
    ) -> CodeGenerationResult<()> {
        if parts.is_some() {
            return Ok(());
        }
        let Some(closure) = closure else {
            return Ok(());
        };
        let code = self
            .backend
            .builder
            .build_extract_value(*closure, 0, "closure.code")
            .map_err(compiler_diagnostic)?
            .into_pointer_value();
        let environment = self
            .backend
            .builder
            .build_extract_value(*closure, 1, "closure.environment")
            .map_err(compiler_diagnostic)?
            .into_pointer_value();
        *parts = Some((code, environment));
        Ok(())
    }

    /// One hidden effect-row resource argument, resolved through the provider
    /// the use records.
    fn emit_hidden_resource_argument(
        &mut self,
        owner: EmissionOwner,
        call: &crate::LoweredCall,
        index: usize,
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<BasicMetadataValueEnum<'context>> {
        let use_id = *call.resource_bindings.get(index).ok_or_else(|| {
            Diagnostic::new(call.origin.span.clone(), "missing hidden resource binding")
        })?;
        let use_record = self.view.resource_use(owner, use_id).ok_or_else(|| {
            Diagnostic::new(call.origin.span.clone(), "missing hidden resource use")
        })?;
        let value = self.bound_resource_value(environment, use_record)?;
        value_as_basic(value)
            .map(Into::into)
            .ok_or_else(|| Diagnostic::new(call.origin.span.clone(), "resource is not first-class"))
    }

    /// The value one resource use passes or reads: a borrow pointer for a
    /// mutable or non-`Copy` requirement (which needs an indirect provider),
    /// else a direct value, loading `resource.copy` when the provider is
    /// indirect.
    fn bound_resource_value(
        &self,
        environment: &FunctionEnvironment<'context>,
        use_record: &crate::LoweredResourceUse,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let provider = use_record.provider.ok_or_else(|| {
            Diagnostic::new(
                use_record.origin.span.clone(),
                "resource use has no selected provider",
            )
        })?;
        let bound = environment.resources.get(&provider).ok_or_else(|| {
            Diagnostic::new(
                use_record.origin.span.clone(),
                format!(
                    "resource `{}` is not available",
                    use_record.resource.value_type
                ),
            )
        })?;
        if use_record.pass_mode != LoweredArgumentPassMode::Value {
            if !bound.indirect {
                return Err(Diagnostic::new(
                    use_record.origin.span.clone(),
                    format!(
                        "resource `{}` is not borrowable",
                        use_record.resource.value_type
                    ),
                ));
            }
            return Ok(bound.value);
        }
        if bound.indirect {
            let pointer = value_as_basic(bound.value)
                .and_then(|value| match value {
                    BasicValueEnum::PointerValue(pointer) => Some(pointer),
                    _ => None,
                })
                .ok_or_else(|| {
                    Diagnostic::new(
                        use_record.origin.span.clone(),
                        "borrowed resource pointer is not first-class",
                    )
                })?;
            let llvm_type = self.backend.compile_type(&use_record.resource.value_type)?;
            return self
                .backend
                .builder
                .build_load(llvm_type, pointer, "resource.copy")
                .map(|value| value.as_any_value_enum())
                .map_err(compiler_diagnostic);
        }
        Ok(bound.value)
    }

    /// A `resource` read. The emitter loads `resource.borrow`
    /// through an indirect provider and takes the value directly otherwise.
    fn emit_resource_read(
        &mut self,
        owner: EmissionOwner,
        id: crate::LoweredResourceUseId,
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let use_record = self.view.resource_use(owner, id).ok_or_else(|| {
            Diagnostic::new(staple_syntax::Span::Compiler, "missing resource use")
        })?;
        let provider = use_record.provider.ok_or_else(|| {
            Diagnostic::new(
                use_record.origin.span.clone(),
                "resource read has no selected provider",
            )
        })?;
        let bound = environment.resources.get(&provider).ok_or_else(|| {
            Diagnostic::new(
                use_record.origin.span.clone(),
                format!(
                    "resource `{}` is not available",
                    use_record.resource.value_type
                ),
            )
        })?;
        if bound.indirect {
            let pointer = value_as_basic(bound.value)
                .map(|value| value.into_pointer_value())
                .ok_or_else(|| {
                    Diagnostic::new(
                        use_record.origin.span.clone(),
                        "borrowed resource pointer is not first-class",
                    )
                })?;
            let llvm_type = self.backend.compile_type(&use_record.resource.value_type)?;
            return self
                .backend
                .builder
                .build_load(llvm_type, pointer, "resource.borrow")
                .map(|value| value.as_any_value_enum())
                .map_err(compiler_diagnostic);
        }
        Ok(bound.value)
    }

    /// A `with` provider and its body. The emitter evaluates the
    /// provider value, stores it in the source place (`Place`) or a
    /// `resource.provider` alloca (`Materialized`), binds it while the body
    /// runs, disposes a reactive scope and closes a `Tasks` scope on a normal
    /// exit. Task scopes close only on the normal exit.
    fn emit_with(
        &mut self,
        owner: EmissionOwner,
        id: crate::LoweredWithId,
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let with = self.view.with(owner, id).ok_or_else(|| {
            Diagnostic::new(staple_syntax::Span::Compiler, "missing lowered with")
        })?;
        let provider = self
            .view
            .resource_provider(owner, with.provider)
            .ok_or_else(|| Diagnostic::new(with.origin.span.clone(), "missing `with` provider"))?;
        let value = self.emit_expression(owner, with.value, environment)?;
        let stored = match provider.storage {
            LoweredProviderStorage::Place => {
                let place = with.place.ok_or_else(|| {
                    Diagnostic::new(
                        with.origin.span.clone(),
                        "`with` place provider has no place",
                    )
                })?;
                self.emit_place_pointer(owner, place, environment)?
                    .as_any_value_enum()
            }
            LoweredProviderStorage::Materialized => {
                let llvm_type = self.backend.compile_type(&provider.resource.value_type)?;
                let slot = self
                    .backend
                    .entry_builder()
                    .build_alloca(llvm_type, "resource.provider")
                    .map_err(compiler_diagnostic)?;
                let value = value_as_basic(value).ok_or_else(|| {
                    Diagnostic::new(
                        with.origin.span.clone(),
                        "resource provider is not first-class",
                    )
                })?;
                self.backend
                    .builder
                    .build_store(slot, value)
                    .map_err(compiler_diagnostic)?;
                slot.as_any_value_enum()
            }
        };
        environment.resources.insert(
            with.provider,
            BoundResource {
                resource: provider.resource.clone(),
                value: stored,
                indirect: true,
            },
        );
        let reactive = with.scope_exit == LoweredScopeExit::Reactive;
        if reactive {
            let scope = value_as_basic(value)
                .map(|value| value.into_pointer_value())
                .ok_or_else(|| {
                    Diagnostic::new(
                        with.origin.span.clone(),
                        "reactive scope is not first-class",
                    )
                })?;
            environment.reactive_scopes.push(scope);
        }
        let tasks = with.scope_exit == LoweredScopeExit::Tasks;
        if tasks {
            let scope = value_as_basic(value)
                .map(|value| value.into_pointer_value())
                .ok_or_else(|| {
                    Diagnostic::new(with.origin.span.clone(), "Tasks scope is not first-class")
                })?;
            environment.task_scopes.push(scope);
        }
        let result = self.emit_block(owner, with.body, environment);
        if !environment.returned && reactive {
            self.dispose_reactive_scopes(
                environment,
                environment.reactive_scopes.len().saturating_sub(1),
                &with.origin.span,
            )?;
        }
        if reactive {
            environment.reactive_scopes.pop();
        }
        if tasks {
            if !environment.returned {
                self.close_task_scopes(
                    environment,
                    environment.task_scopes.len().saturating_sub(1),
                )?;
            }
            environment.task_scopes.pop();
        }
        environment.resources.remove(&with.provider);
        result
    }

    /// Close every scope from `keep` on, in reverse order. `return`, `break`,
    /// and `continue` close abandoned scopes right after reactive disposal and
    /// before the owned drops; a `with Tasks` normal exit still closes its own
    /// scope.
    fn close_task_scopes(
        &self,
        environment: &FunctionEnvironment<'context>,
        keep: usize,
    ) -> CodeGenerationResult<()> {
        if environment.task_scopes.len() <= keep {
            return Ok(());
        }
        let pointer = self.backend.context.ptr_type(AddressSpace::default());
        let close = self.backend.declare_named_function(
            "__staple_task_scope_close",
            self.backend
                .context
                .void_type()
                .fn_type(&[pointer.into()], false),
        );
        for scope in environment.task_scopes[keep..].iter().rev() {
            self.backend
                .build_runtime_call(close, &[(*scope).into()], "")?;
        }
        Ok(())
    }

    /// Dispose every scope from `keep` on, in
    /// reverse order.
    fn dispose_reactive_scopes(
        &self,
        environment: &FunctionEnvironment<'context>,
        keep: usize,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<()> {
        for scope in environment.reactive_scopes[keep..].iter().rev() {
            self.backend.build_reactive_runtime_call(
                "__staple_reactive_scope_dispose",
                &[(*scope).into()],
                None,
                "reactive.dispose",
                span.clone(),
            )?;
        }
        Ok(())
    }

    /// A parameter pointer is reloaded on every read (the binding's own load
    /// stays behind, unused), then a local, then a binding cell, then module
    /// storage.
    fn load_symbol_value(
        &mut self,
        owner: EmissionOwner,
        symbol: SymbolId,
        check_initialization: bool,
        value_type: &CheckedType,
        span: &staple_syntax::Span,
        environment: &FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        if let Some(pointers) = environment.split_parameter_pointers.get(&symbol) {
            let types = flattened_parameter_types(value_type);
            let fields = pointers
                .iter()
                .zip(types)
                .map(|(pointer, ty)| {
                    self.backend
                        .builder
                        .build_load(self.backend.compile_type(ty)?, *pointer, "parameter.slot")
                        .map_err(compiler_diagnostic)
                })
                .collect::<CodeGenerationResult<Vec<_>>>()?;
            let value = if let CheckedType::Product(product) = value_type {
                self.backend
                    .build_checked_product_value(product, &fields, span.clone())?
            } else {
                self.backend.build_product_value(&fields, span.clone())?
            };
            return Ok(value.as_any_value_enum());
        }
        if let Some(pointer) = environment.parameter_pointers.get(&symbol).copied() {
            let llvm_type = self.backend.compile_type(value_type)?;
            return self
                .backend
                .builder
                .build_load(llvm_type, pointer, "parameter")
                .map(|value| value.as_any_value_enum())
                .map_err(compiler_diagnostic);
        }
        if let Some(value) = environment.locals.get(&symbol) {
            return Ok(*value);
        }
        if let Some(cell) = environment.binding_cells.get(&symbol).copied() {
            // The emitter's binding-cell arm: force a stale derived read, build the
            // state slot, run the shared check when the read needs one, track
            // a signal read, then load the value slot.
            self.force_derived_read(owner, environment, symbol, span)?;
            let cell_type = self.binding_cell_type(owner, symbol)?;
            let state_slot = self
                .backend
                .builder
                .build_struct_gep(cell_type, cell, 1, "binding.state")
                .map_err(compiler_diagnostic)?;
            if check_initialization {
                self.backend
                    .build_initialization_check(state_slot, span.clone())?;
            }
            let value_slot = self
                .backend
                .builder
                .build_struct_gep(cell_type, cell, 0, "binding.value")
                .map_err(compiler_diagnostic)?;
            let llvm_type = self.backend.compile_type(value_type)?;
            self.track_signal_read(owner, environment, symbol, span)?;
            return self
                .backend
                .builder
                .build_load(llvm_type, value_slot, "binding")
                .map(|value| value.as_any_value_enum())
                .map_err(compiler_diagnostic);
        }
        // An extern used as a first-class value is read as its adapter closure
        // (with a null environment).
        if let Some(code) = self.extern_adapters.get(&symbol).copied() {
            let environment_pointer = self
                .backend
                .context
                .ptr_type(AddressSpace::default())
                .const_null();
            return self
                .backend
                .build_closure_value(code, environment_pointer)
                .map(|value| value.as_any_value_enum());
        }
        let global = self.storage.get(&symbol).ok_or_else(|| {
            Diagnostic::new(
                span.clone(),
                format!(
                    "symbol storage is not available here ({})",
                    self.view
                        .symbol(symbol)
                        .map_or("?", |symbol| symbol.name.as_str())
                ),
            )
        })?;
        self.force_derived_read(owner, environment, symbol, span)?;
        if check_initialization && let Some(state) = self.initialization_states.get(&symbol) {
            self.backend
                .build_initialization_check(state.as_pointer_value(), span.clone())?;
        }
        let llvm_type = self.backend.compile_type(value_type)?;
        self.track_signal_read(owner, environment, symbol, span)?;
        self.backend
            .builder
            .build_load(llvm_type, global.as_pointer_value(), "global")
            .map(|value| value.as_any_value_enum())
            .map_err(compiler_diagnostic)
    }

    /// The library's constant switch, which each entry shim sets: on while
    /// a constant is computed. Programs never read it.
    fn constant_switch(&self) -> GlobalValue<'context> {
        let module = &self.backend.llvm_module;
        module.get_global(CONSTANT_SWITCH).unwrap_or_else(|| {
            let global = module.add_global(self.backend.context.i8_type(), None, CONSTANT_SWITCH);
            // Hidden, so the standard library's prebuilt object binds to the
            // switch of the library it is linked into.
            global.set_visibility(inkwell::GlobalVisibility::Hidden);
            global
        })
    }

    /// Whether a constant is being computed here: integer operators check
    /// for overflow (`__overflow_checks`) and float NaNs are made the same
    /// on every host. A constant false where the unit can't be a library.
    fn constant_mode(&self) -> CodeGenerationResult<inkwell::values::IntValue<'context>> {
        let context = self.backend.context;
        if !self.unit.reads_constant_switch() {
            return Ok(context.bool_type().const_zero());
        }
        let byte = self
            .backend
            .builder
            .build_load(
                context.i8_type(),
                self.constant_switch().as_pointer_value(),
                "constant.switch",
            )
            .map_err(compiler_diagnostic)?
            .into_int_value();
        self.backend
            .builder
            .build_int_compare(
                inkwell::IntPredicate::NE,
                byte,
                context.i8_type().const_zero(),
                "constant.mode",
            )
            .map_err(compiler_diagnostic)
    }

    /// Float arithmetic, with the reference's NaNs while a constant is
    /// computed. `copysign` changes only the sign, so it needs none.
    pub(super) fn emit_float_binary(
        &self,
        float: crate::FloatType,
        operation: crate::FloatBinaryOperation,
        left: inkwell::values::FloatValue<'context>,
        right: inkwell::values::FloatValue<'context>,
    ) -> CodeGenerationResult<inkwell::values::FloatValue<'context>> {
        use crate::FloatBinaryOperation;
        let value = self
            .backend
            .build_float_binary(float, operation, left, right)?;
        if !self.unit.reads_constant_switch() {
            return Ok(value);
        }
        match operation {
            FloatBinaryOperation::CopySign => Ok(value),
            FloatBinaryOperation::Min | FloatBinaryOperation::Max => {
                let enabled = self.constant_mode()?;
                self.backend
                    .build_constant_min_max(float, value, left, right, enabled)
            }
            _ => {
                let enabled = self.constant_mode()?;
                self.backend
                    .build_constant_nan(float, value, &[left, right], enabled)
            }
        }
    }

    /// A one-operand float operation, with the reference's NaNs while a
    /// constant is computed. `abs` changes only the sign, so it needs none.
    pub(super) fn emit_float_unary(
        &self,
        float: crate::FloatType,
        operation: crate::FloatUnaryOperation,
        value: inkwell::values::FloatValue<'context>,
    ) -> CodeGenerationResult<inkwell::values::FloatValue<'context>> {
        let result = self.backend.build_float_unary(float, operation, value)?;
        if !self.unit.reads_constant_switch() || operation == crate::FloatUnaryOperation::Abs {
            return Ok(result);
        }
        let enabled = self.constant_mode()?;
        self.backend
            .build_constant_nan(float, result, &[value], enabled)
    }

    /// A three-operand float operation, with the reference's NaNs while a
    /// constant is computed.
    pub(super) fn emit_float_ternary(
        &self,
        float: crate::FloatType,
        operation: crate::FloatTernaryOperation,
        first: inkwell::values::FloatValue<'context>,
        second: inkwell::values::FloatValue<'context>,
        third: inkwell::values::FloatValue<'context>,
    ) -> CodeGenerationResult<inkwell::values::FloatValue<'context>> {
        let result = self
            .backend
            .build_float_ternary(float, operation, first, second, third)?;
        if !self.unit.reads_constant_switch() {
            return Ok(result);
        }
        let enabled = self.constant_mode()?;
        self.backend
            .build_constant_nan(float, result, &[first, second, third], enabled)
    }

    /// A numeric conversion, converting a NaN between `F32` and `F64` the
    /// same way on every host while a constant is computed.
    pub(super) fn emit_numeric_conversion(
        &self,
        from: crate::NumericType,
        to: crate::NumericType,
        value: BasicValueEnum<'context>,
    ) -> CodeGenerationResult<inkwell::values::StructValue<'context>> {
        let enabled = match (from, to) {
            (crate::NumericType::Float(from), crate::NumericType::Float(to))
                if from != to && self.unit.reads_constant_switch() =>
            {
                Some(self.constant_mode()?)
            }
            _ => None,
        };
        self.backend
            .build_numeric_conversion(from, to, value, enabled)
    }

    /// Builds the lowered Bool representation of a comparison result.
    fn build_intrinsic_bool(
        &self,
        condition: inkwell::values::IntValue<'context>,
        result_type: &CheckedType,
        span: staple_syntax::Span,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let Some(sum) = crate::typecheck::bool_sum(None, result_type) else {
            return Err(Diagnostic::new(span, "comparison result must be Bool"));
        };
        let sum_type = self.backend.compile_sum_type(sum)?;
        self.backend.build_bool_value(condition, sum_type, span)
    }

    /// Concrete string kernels shared by both ABI emitters.
    fn emit_string_intrinsic(
        &mut self,
        _owner: EmissionOwner,
        call: &crate::LoweredCall,
        _call_id: LoweredCallId,
        intrinsic: IntrinsicFunction,
        arguments: &[BasicMetadataValueEnum<'context>],
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let span = call.origin.span.clone();
        let unsupported = |family| Diagnostic::new(span.clone(), format!("malformed {family}"));
        match intrinsic {
            IntrinsicFunction::ParseNumber { to } => {
                let [BasicMetadataValueEnum::PointerValue(string)] = arguments else {
                    return Err(unsupported("numeric parsing operand"));
                };
                Ok(self
                    .backend
                    .build_parse_number(to, *string, span)?
                    .as_any_value_enum())
            }
            IntrinsicFunction::ValidateUtf8 => {
                let [BasicMetadataValueEnum::PointerValue(bytes)] = arguments else {
                    return Err(unsupported("UTF-8 operand"));
                };
                Ok(self
                    .backend
                    .build_validate_utf8(*bytes)?
                    .as_any_value_enum())
            }

            IntrinsicFunction::ToString { value: numeric } => {
                let [argument] = arguments else {
                    return Err(Diagnostic::new(
                        span,
                        "numeric conversion needs one argument",
                    ));
                };
                // Use the common String conversion helper.
                let argument = BasicValueEnum::try_from(*argument).map_err(|_| {
                    Diagnostic::new(span.clone(), "numeric conversion requires a numeric value")
                })?;
                self.backend
                    .build_numeric_to_string(numeric, argument, span)
            }

            IntrinsicFunction::StringAdd => {
                let [
                    BasicMetadataValueEnum::PointerValue(left),
                    BasicMetadataValueEnum::PointerValue(right),
                ] = arguments
                else {
                    return Err(Diagnostic::new(
                        span,
                        "string concatenation requires two String values",
                    ));
                };
                self.backend.build_string_add(*left, *right, span)
            }
            _ => Err(unsupported("string intrinsic")),
        }
    }

    fn emit_intrinsic(
        &mut self,
        owner: EmissionOwner,
        call: &crate::LoweredCall,
        call_id: LoweredCallId,
        intrinsic: IntrinsicFunction,
        arguments: &[BasicMetadataValueEnum<'context>],
        environment: &mut FunctionEnvironment<'context>,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let span = call.origin.span.clone();
        let result_type = &call.result_type;
        let unsupported = |family| {
            Diagnostic::new(
                span.clone(),
                format!(
                    "lowered emitter: internal invariant violated: {family} is missing or malformed"
                ),
            )
        };
        match intrinsic {
            IntrinsicFunction::ParseNumber { .. }
            | IntrinsicFunction::ValidateUtf8
            | IntrinsicFunction::ToString { .. }
            | IntrinsicFunction::StringAdd => {
                self.emit_string_intrinsic(owner, call, call_id, intrinsic, arguments)
            }
            IntrinsicFunction::NumericConvert { from, to } => {
                let [argument] = arguments else {
                    return Err(unsupported("numeric conversion"));
                };
                let value = BasicValueEnum::try_from(*argument)
                    .map_err(|_| unsupported("numeric conversion operand"))?;
                Ok(self
                    .emit_numeric_conversion(from, to, value)?
                    .as_any_value_enum())
            }

            IntrinsicFunction::PointerLoad => {
                let [BasicMetadataValueEnum::PointerValue(pointer)] = arguments else {
                    return Err(unsupported("pointer load operands"));
                };
                let payload_type = self.backend.compile_type(result_type)?;
                Ok(self
                    .backend
                    .builder
                    .build_load(payload_type, *pointer, "pointer.load")
                    .map_err(compiler_diagnostic)?
                    .as_any_value_enum())
            }
            IntrinsicFunction::PointerStore => {
                let [BasicMetadataValueEnum::PointerValue(pointer), value] = arguments else {
                    return Err(unsupported("pointer store operands"));
                };
                let value = BasicValueEnum::try_from(*value)
                    .map_err(|_| unsupported("pointer store value"))?;
                self.backend
                    .builder
                    .build_store(*pointer, value)
                    .map_err(compiler_diagnostic)?;
                Ok(self
                    .backend
                    .compile_type(result_type)?
                    .const_zero()
                    .as_any_value_enum())
            }
            IntrinsicFunction::PointerOffset => {
                let [
                    BasicMetadataValueEnum::PointerValue(pointer),
                    BasicMetadataValueEnum::IntValue(count),
                ] = arguments
                else {
                    return Err(unsupported("pointer offset operands"));
                };
                Ok(self
                    .backend
                    .dynamic_byte_offset(*pointer, *count)?
                    .as_any_value_enum())
            }
            IntrinsicFunction::PointerCast => {
                let [BasicMetadataValueEnum::PointerValue(pointer)] = arguments else {
                    return Err(unsupported("pointer cast operand"));
                };
                Ok(pointer.as_any_value_enum())
            }
            IntrinsicFunction::PointerAddress => {
                let [BasicMetadataValueEnum::PointerValue(pointer)] = arguments else {
                    return Err(unsupported("pointer address operand"));
                };
                Ok(self
                    .backend
                    .builder
                    .build_ptr_to_int(*pointer, self.backend.size_type, "pointer.address")
                    .map_err(compiler_diagnostic)?
                    .as_any_value_enum())
            }
            IntrinsicFunction::AddressPointer => {
                let [BasicMetadataValueEnum::IntValue(address)] = arguments else {
                    return Err(unsupported("address pointer operand"));
                };
                Ok(self
                    .backend
                    .builder
                    .build_int_to_ptr(
                        *address,
                        self.backend.context.ptr_type(AddressSpace::default()),
                        "address.pointer",
                    )
                    .map_err(compiler_diagnostic)?
                    .as_any_value_enum())
            }

            IntrinsicFunction::IntegerBinary { integer, operation } => {
                let [
                    BasicMetadataValueEnum::IntValue(left),
                    BasicMetadataValueEnum::IntValue(right),
                ] = arguments
                else {
                    return Err(Diagnostic::new(
                        span,
                        "integer arithmetic operands must be integers",
                    ));
                };
                // Use the common numeric conversion helper.
                let value = self
                    .backend
                    .build_integer_binary(integer, operation, *left, *right)?;
                Ok(value.as_any_value_enum())
            }

            IntrinsicFunction::IntegerCompare { integer, operation } => {
                let [
                    BasicMetadataValueEnum::IntValue(left),
                    BasicMetadataValueEnum::IntValue(right),
                ] = arguments
                else {
                    return Err(Diagnostic::new(
                        span,
                        "integer comparison operands must be integers",
                    ));
                };
                let condition = self
                    .backend
                    .build_integer_compare(integer, operation, *left, *right)?;
                self.build_intrinsic_bool(condition, result_type, span)
            }
            IntrinsicFunction::IntegerBitwise { integer, operation } => {
                let [
                    BasicMetadataValueEnum::IntValue(left),
                    BasicMetadataValueEnum::IntValue(right),
                ] = arguments
                else {
                    return Err(Diagnostic::new(
                        span,
                        "integer bitwise operands must be integers",
                    ));
                };
                let value = self
                    .backend
                    .build_integer_bitwise(integer, operation, *left, *right)?;
                Ok(value.as_any_value_enum())
            }
            IntrinsicFunction::IntegerNot { integer } => {
                let [BasicMetadataValueEnum::IntValue(value)] = arguments else {
                    return Err(Diagnostic::new(
                        span,
                        "integer bitwise negation operand must be an integer",
                    ));
                };
                let value = self.backend.build_integer_not(integer, *value)?;
                Ok(value.as_any_value_enum())
            }
            IntrinsicFunction::IntegerOverflowing { integer, operation } => {
                let [
                    BasicMetadataValueEnum::IntValue(left),
                    BasicMetadataValueEnum::IntValue(right),
                ] = arguments
                else {
                    return Err(Diagnostic::new(
                        span,
                        "integer overflow operands must be integers",
                    ));
                };
                let value = self
                    .backend
                    .build_integer_overflowing(integer, operation, *left, *right)?;
                Ok(value.as_any_value_enum())
            }
            IntrinsicFunction::IntegerCount { integer, operation } => {
                let [BasicMetadataValueEnum::IntValue(value)] = arguments else {
                    return Err(Diagnostic::new(
                        span,
                        "integer bit count operand must be an integer",
                    ));
                };
                let value = self
                    .backend
                    .build_integer_count(integer, operation, *value)?;
                Ok(value.as_any_value_enum())
            }
            IntrinsicFunction::IntegerUnary { integer, operation } => {
                let [BasicMetadataValueEnum::IntValue(value)] = arguments else {
                    return Err(Diagnostic::new(
                        span,
                        "integer unary intrinsic operand must be an integer",
                    ));
                };
                let value = self
                    .backend
                    .build_integer_unary(integer, operation, *value)?;
                Ok(value.as_any_value_enum())
            }
            IntrinsicFunction::IntegerSignCast { integer: _ } => {
                let [BasicMetadataValueEnum::IntValue(value)] = arguments else {
                    return Err(Diagnostic::new(
                        span,
                        "integer sign cast operand must be an integer",
                    ));
                };
                // LLVM integers have no signedness, and both types have the
                // same width, so the operand already is the result.
                Ok((*value).into())
            }
            IntrinsicFunction::IntegerRotate { integer, direction } => {
                let [
                    BasicMetadataValueEnum::IntValue(value),
                    BasicMetadataValueEnum::IntValue(count),
                ] = arguments
                else {
                    return Err(Diagnostic::new(
                        span,
                        "integer rotate operands must be integers",
                    ));
                };
                let value = self
                    .backend
                    .build_integer_rotate(integer, direction, *value, *count)?;
                Ok(value.as_any_value_enum())
            }
            IntrinsicFunction::FloatBinary { float, operation } => {
                let [
                    BasicMetadataValueEnum::FloatValue(left),
                    BasicMetadataValueEnum::FloatValue(right),
                ] = arguments
                else {
                    return Err(Diagnostic::new(
                        span,
                        "float arithmetic intrinsic operands must be floats",
                    ));
                };
                let value = self.emit_float_binary(float, operation, *left, *right)?;
                Ok(value.as_any_value_enum())
            }
            IntrinsicFunction::FloatUnary { float, operation } => {
                let [BasicMetadataValueEnum::FloatValue(value)] = arguments else {
                    return Err(Diagnostic::new(
                        span,
                        "float unary intrinsic operand must be a float",
                    ));
                };
                let value = self.emit_float_unary(float, operation, *value)?;
                Ok(value.as_any_value_enum())
            }
            IntrinsicFunction::FloatTernary { float, operation } => {
                let [
                    BasicMetadataValueEnum::FloatValue(first),
                    BasicMetadataValueEnum::FloatValue(second),
                    BasicMetadataValueEnum::FloatValue(third),
                ] = arguments
                else {
                    return Err(Diagnostic::new(
                        span,
                        "float ternary intrinsic operands must be floats",
                    ));
                };
                let value = self.emit_float_ternary(float, operation, *first, *second, *third)?;
                Ok(value.as_any_value_enum())
            }
            IntrinsicFunction::FloatToBits { float } => {
                let [BasicMetadataValueEnum::FloatValue(value)] = arguments else {
                    return Err(Diagnostic::new(
                        span,
                        "float bit-cast operand must be a float",
                    ));
                };
                let value = self.backend.build_float_to_bits(float, *value)?;
                Ok(value.as_any_value_enum())
            }
            IntrinsicFunction::FloatFromBits { float } => {
                let [BasicMetadataValueEnum::IntValue(value)] = arguments else {
                    return Err(Diagnostic::new(
                        span,
                        "float from-bits operand must be an integer",
                    ));
                };
                let value = self.backend.build_float_from_bits(float, *value)?;
                Ok(value.as_any_value_enum())
            }
            IntrinsicFunction::FloatCompare { float, operation } => {
                let [
                    BasicMetadataValueEnum::FloatValue(left),
                    BasicMetadataValueEnum::FloatValue(right),
                ] = arguments
                else {
                    return Err(Diagnostic::new(
                        span,
                        "float comparison intrinsic operands must be floats",
                    ));
                };
                let condition = self
                    .backend
                    .build_float_compare(float, operation, *left, *right)?;
                self.build_intrinsic_bool(condition, result_type, span)
            }

            IntrinsicFunction::SizeOf => {
                let value_type = intrinsic_type_argument(call, 0, &span)?;
                let ty = self.backend.compile_type(&value_type)?;
                let size = self.backend.target_data.get_abi_size(&ty);
                Ok(self
                    .backend
                    .size_type
                    .const_int(size, false)
                    .as_any_value_enum())
            }
            IntrinsicFunction::AlignOf => {
                let value_type = intrinsic_type_argument(call, 0, &span)?;
                let ty = self.backend.compile_type(&value_type)?;
                let align = self.backend.target_data.get_abi_alignment(&ty);
                Ok(self
                    .backend
                    .size_type
                    .const_int(align as u64, false)
                    .as_any_value_enum())
            }
            IntrinsicFunction::SyntaxIdentSpelling => {
                let value_type = intrinsic_type_argument(call, 0, &span)?;
                let spelling = ident_type_spelling(&value_type)
                    .map_err(|message| Diagnostic::new(span, message))?;
                Ok(self
                    .backend
                    .build_string_literal(&spelling)
                    .as_any_value_enum())
            }
            IntrinsicFunction::SyntaxSpellingValue => {
                let [BasicMetadataValueEnum::PointerValue(value)] = arguments else {
                    return Err(Diagnostic::new(
                        span,
                        "an identifier spelling must be a String",
                    ));
                };
                Ok(value.as_any_value_enum())
            }
            IntrinsicFunction::NeedsDrop => {
                let value_type = intrinsic_type_argument(call, 0, &span)?;
                let needs_drop = self.view.concrete_needs_drop(&value_type);
                self.build_intrinsic_bool(
                    self.backend
                        .context
                        .bool_type()
                        .const_int(needs_drop as u64, false),
                    result_type,
                    span,
                )
            }
            IntrinsicFunction::GcAllocate => {
                let [BasicMetadataValueEnum::StructValue(layout)] = arguments else {
                    return Err(Diagnostic::new(span, "gc allocation requires a MemLayout"));
                };
                let size = self
                    .backend
                    .extract_product_element(*layout, 0, "layout.size")?
                    .into_int_value();
                let align = self
                    .backend
                    .extract_product_element(*layout, 1, "layout.align")?
                    .into_int_value();
                self.backend
                    .build_gc_layout_allocation(size, align, span)
                    .map(|pointer| pointer.as_any_value_enum())
            }
            IntrinsicFunction::GcRelease
            | IntrinsicFunction::GcPin
            | IntrinsicFunction::GcUnpin => {
                let [BasicMetadataValueEnum::PointerValue(pointer)] = arguments else {
                    return Err(Diagnostic::new(span, "gc operation requires a pointer"));
                };
                match intrinsic {
                    IntrinsicFunction::GcRelease => {
                        self.backend.build_unique_free(*pointer, span.clone())?
                    }
                    IntrinsicFunction::GcPin => {
                        self.backend.pin_unique_payload(*pointer, span.clone())?
                    }
                    IntrinsicFunction::GcUnpin => {
                        self.backend.unpin_unique_payload(*pointer, span.clone())?
                    }
                    _ => unreachable!(),
                }
                Ok(self.backend.unit_value())
            }
            IntrinsicFunction::GcFinalizeWith => {
                let [BasicMetadataValueEnum::PointerValue(pointer), closure] = arguments else {
                    return Err(Diagnostic::new(
                        span,
                        "gc finalizer requires a pointer and finalize function",
                    ));
                };
                let closure = BasicValueEnum::try_from(*closure)
                    .map_err(|_| Diagnostic::new(span.clone(), "invalid finalize function"))?
                    .into_struct_value();
                let function_type = match call.arguments.get(1).map(|argument| &argument.expected) {
                    Some(CheckedType::Function(function)) => function,
                    _ => return Err(Diagnostic::new(span, "invalid finalize function type")),
                };
                let signature = self.backend.compile_closure_function_type(function_type)?;
                self.install_gc_closure_finalizer(*pointer, closure, signature, false, &span)?;
                Ok(self.backend.unit_value())
            }
            IntrinsicFunction::OverflowChecks => {
                let checks = self.constant_mode()?;
                self.build_intrinsic_bool(checks, result_type, span)
            }
            IntrinsicFunction::Trap => {
                self.backend.build_trap(span)?;
                self.backend
                    .compile_type(result_type)
                    .map(|value_type| value_type.const_zero().as_any_value_enum())
            }
            IntrinsicFunction::CheckedMul => {
                let [
                    BasicMetadataValueEnum::IntValue(left),
                    BasicMetadataValueEnum::IntValue(right),
                ] = arguments
                else {
                    return Err(Diagnostic::new(span, "checked multiply requires integers"));
                };
                self.backend
                    .build_checked_mul(*left, *right, span)
                    .map(|value| value.as_any_value_enum())
            }
            IntrinsicFunction::PointerDropInPlace => {
                let [BasicMetadataValueEnum::PointerValue(pointer)] = arguments else {
                    return Err(Diagnostic::new(span, "pointer drop requires a pointer"));
                };
                self.emit_drop_site(
                    owner,
                    crate::ArtifactUseSite::PointerDropInPlace(call_id),
                    DropSource::Place(*pointer),
                    &span,
                )?;
                Ok(self.backend.unit_value())
            }
            IntrinsicFunction::PointerRead => {
                let [BasicMetadataValueEnum::PointerValue(pointer)] = arguments else {
                    return Err(Diagnostic::new(span, "pointer read requires a pointer"));
                };
                let value_type = self.backend.compile_type(result_type)?;
                Ok(self
                    .backend
                    .builder
                    .build_load(value_type, *pointer, "pointer.read")
                    .map_err(compiler_diagnostic)?
                    .as_any_value_enum())
            }
            IntrinsicFunction::PointerAdd => {
                let [
                    BasicMetadataValueEnum::PointerValue(pointer),
                    BasicMetadataValueEnum::IntValue(count),
                ] = arguments
                else {
                    return Err(Diagnostic::new(
                        span,
                        "pointer addition requires a pointer and an element count",
                    ));
                };
                let pointee = intrinsic_type_argument(call, 0, &span)?;
                let pointee = self.backend.compile_type(&pointee)?;
                unsafe {
                    self.backend
                        .builder
                        .build_gep(pointee, *pointer, &[*count], "pointer.add")
                }
                .map(|pointer| pointer.as_any_value_enum())
                .map_err(compiler_diagnostic)
            }
            IntrinsicFunction::PointerCopyNonoverlapping => {
                let [
                    BasicMetadataValueEnum::PointerValue(destination),
                    BasicMetadataValueEnum::PointerValue(source),
                    BasicMetadataValueEnum::IntValue(count),
                ] = arguments
                else {
                    return Err(Diagnostic::new(
                        span,
                        "pointer copy requires two pointers and an element count",
                    ));
                };
                let element = intrinsic_type_argument(call, 0, &span)?;
                let element = self.backend.compile_type(&element)?;
                let stride = self.backend.target_data.get_abi_size(&element);
                let alignment = self.backend.target_data.get_abi_alignment(&element);
                let bytes = self
                    .backend
                    .builder
                    .build_int_mul(
                        *count,
                        self.backend.size_type.const_int(stride, false),
                        "pointer.copy.bytes",
                    )
                    .map_err(compiler_diagnostic)?;
                self.backend
                    .builder
                    .build_memcpy(*destination, alignment, *source, alignment, bytes)
                    .map_err(compiler_diagnostic)?;
                Ok(self.backend.unit_value())
            }
            IntrinsicFunction::SharedBufferLength => {
                let [BasicMetadataValueEnum::PointerValue(buffer)] = arguments else {
                    return Err(Diagnostic::new(span, "length requires a SharedBuffer"));
                };
                let element = intrinsic_buffer_element(call, 0, &span)?;
                let llvm_element = self.backend.compile_type(&element)?;
                self.backend
                    .build_shared_buffer_length(*buffer, llvm_element)
                    .map(|value| value.as_any_value_enum())
            }
            IntrinsicFunction::BufferFromArray => {
                let Some(element) = crate::buffer_element(result_type).cloned() else {
                    return Err(Diagnostic::new(span, "invalid Buffer result type"));
                };
                // The array parameter is passed spread, one argument per element.
                let length = call.runtime.array_length.ok_or_else(|| {
                    Diagnostic::new(
                        span.clone(),
                        "Buffer.from_array is missing its concrete length",
                    )
                })?;
                if arguments.len() != length {
                    return Err(Diagnostic::new(
                        span,
                        "Buffer.from_array operands do not match the array length",
                    ));
                }
                let llvm_element = self.backend.compile_type(&element)?;
                let header = self.backend.buffer_header_type(llvm_element);
                let capacity = self.backend.size_type.const_int(length as u64, false);
                self.backend.trap_if_buffer_capacity_overflows(
                    capacity,
                    llvm_element,
                    header,
                    span.clone(),
                )?;
                let buffer = self.backend.build_buffer_allocation(
                    capacity,
                    llvm_element,
                    header,
                    "buffer.from_array",
                    true,
                    span.clone(),
                )?;
                self.backend.build_buffer_capacity_store(
                    buffer,
                    header,
                    capacity,
                    "buffer.capacity.slot",
                )?;
                let length_slot = self
                    .backend
                    .builder
                    .build_struct_gep(header, buffer, 0, "buffer.length.slot")
                    .map_err(compiler_diagnostic)?;
                self.backend
                    .builder
                    .build_store(length_slot, capacity)
                    .map_err(compiler_diagnostic)?;
                // The array's elements move into the buffer, which owns them.
                let data = self.backend.buffer_data_pointer(buffer, llvm_element)?;
                for (index, argument) in arguments.iter().enumerate() {
                    let value = BasicValueEnum::try_from(*argument).map_err(|_| {
                        Diagnostic::new(span.clone(), "Buffer element is not storable")
                    })?;
                    self.backend.build_buffer_element_store(
                        data,
                        llvm_element,
                        self.backend.size_type.const_int(index as u64, false),
                        value,
                        "buffer.from_array.slot",
                        span.clone(),
                    )?;
                }
                Ok(buffer.as_any_value_enum())
            }
            IntrinsicFunction::BufferWithCapacity => {
                let [BasicMetadataValueEnum::IntValue(capacity)] = arguments else {
                    return Err(Diagnostic::new(
                        span,
                        "Buffer.with_capacity requires a USize capacity",
                    ));
                };
                let Some(element) = crate::buffer_element(result_type).cloned() else {
                    return Err(Diagnostic::new(span, "invalid Buffer result type"));
                };
                let llvm_element = self.backend.compile_type(&element)?;
                let header = self.backend.buffer_header_type(llvm_element);
                self.backend.trap_if_buffer_capacity_overflows(
                    *capacity,
                    llvm_element,
                    header,
                    span.clone(),
                )?;
                let buffer = self.backend.build_buffer_allocation(
                    *capacity,
                    llvm_element,
                    header,
                    "buffer",
                    true,
                    span.clone(),
                )?;
                self.backend.build_buffer_capacity_store(
                    buffer,
                    header,
                    *capacity,
                    "buffer.capacity.slot",
                )?;
                Ok(buffer.as_any_value_enum())
            }
            IntrinsicFunction::BufferLength => {
                self.emit_buffer_metadata(call, arguments, 0, "buffer.length", &span)
            }
            IntrinsicFunction::BufferCapacity => {
                self.emit_buffer_metadata(call, arguments, 1, "buffer.capacity", &span)
            }
            IntrinsicFunction::BufferPush => {
                let [BasicMetadataValueEnum::PointerValue(buffer), replacement] = arguments else {
                    return Err(Diagnostic::new(
                        span,
                        "Buffer.push requires a buffer and value",
                    ));
                };
                let element = intrinsic_buffer_element(call, 0, &span)?;
                let llvm_element = self.backend.compile_type(&element)?;
                let header = self.backend.buffer_header_type(llvm_element);
                let length_slot = self
                    .backend
                    .builder
                    .build_struct_gep(header, *buffer, 0, "buffer.length.slot")
                    .map_err(compiler_diagnostic)?;
                let capacity_slot = self
                    .backend
                    .builder
                    .build_struct_gep(header, *buffer, 1, "buffer.capacity.slot")
                    .map_err(compiler_diagnostic)?;
                let length = self
                    .backend
                    .builder
                    .build_load(self.backend.size_type, length_slot, "buffer.length")
                    .map_err(compiler_diagnostic)?
                    .into_int_value();
                let capacity = self
                    .backend
                    .builder
                    .build_load(self.backend.size_type, capacity_slot, "buffer.capacity")
                    .map_err(compiler_diagnostic)?
                    .into_int_value();
                let full = self
                    .backend
                    .builder
                    .build_int_compare(inkwell::IntPredicate::UGE, length, capacity, "buffer.full")
                    .map_err(compiler_diagnostic)?;
                self.backend.build_trap_if(full, span.clone())?;
                let data = self.backend.buffer_data_pointer(*buffer, llvm_element)?;
                let replacement = BasicValueEnum::try_from(*replacement)
                    .map_err(|_| Diagnostic::new(span.clone(), "Buffer element is not storable"))?;
                self.backend.build_buffer_element_store(
                    data,
                    llvm_element,
                    length,
                    replacement,
                    "buffer.push.slot",
                    span.clone(),
                )?;
                let next = self
                    .backend
                    .builder
                    .build_int_add(
                        length,
                        self.backend.size_type.const_int(1, false),
                        "buffer.next.length",
                    )
                    .map_err(compiler_diagnostic)?;
                self.backend
                    .builder
                    .build_store(length_slot, next)
                    .map_err(compiler_diagnostic)?;
                Ok(self.backend.unit_value())
            }
            IntrinsicFunction::BufferGet => {
                let [
                    BasicMetadataValueEnum::PointerValue(buffer),
                    BasicMetadataValueEnum::IntValue(position),
                ] = arguments
                else {
                    return Err(Diagnostic::new(
                        span,
                        "Buffer.get_shared_unchecked requires a buffer and USize index",
                    ));
                };
                let Some(element) = result_type.shared_payload() else {
                    return Err(Diagnostic::new(
                        span,
                        "invalid Buffer.get_shared_unchecked result",
                    ));
                };
                let llvm_element = self.backend.compile_type(element)?;
                let header = self.backend.buffer_header_type(llvm_element);
                let length = self.backend.build_buffer_length(
                    *buffer,
                    header,
                    "buffer.length.slot",
                    "buffer.length",
                )?;
                let out = self
                    .backend
                    .builder
                    .build_int_compare(
                        inkwell::IntPredicate::UGE,
                        *position,
                        length,
                        "buffer.get.out_of_bounds",
                    )
                    .map_err(compiler_diagnostic)?;
                self.backend.build_trap_if(out, span.clone())?;
                let data = self.backend.buffer_data_pointer(*buffer, llvm_element)?;
                let reference = self.backend.build_buffer_element_pointer(
                    data,
                    llvm_element,
                    *position,
                    "buffer.get.reference",
                )?;
                Ok(reference.as_any_value_enum())
            }
            IntrinsicFunction::BufferPop => self.emit_buffer_pop(call, arguments, &span),
            IntrinsicFunction::BufferIntoShared => {
                let [BasicMetadataValueEnum::PointerValue(buffer)] = arguments else {
                    return Err(Diagnostic::new(span, "invalid Buffer handle"));
                };
                let element = intrinsic_buffer_element(call, 0, &span)?;
                let llvm_element = self.backend.compile_type(&element)?;
                let header = self.backend.buffer_header_type(llvm_element);
                let length = self.backend.build_buffer_length(
                    *buffer,
                    header,
                    "buffer.length.slot",
                    "buffer.length",
                )?;
                // The shared buffer owns a GC copy of the elements; the malloc-backed
                // source is released without dropping them.
                let frozen = self.backend.build_buffer_allocation(
                    length,
                    llvm_element,
                    header,
                    "buffer.into_shared_buffer",
                    false,
                    span.clone(),
                )?;
                self.backend.build_buffer_capacity_store(
                    frozen,
                    header,
                    length,
                    "buffer.into_shared_buffer.capacity.slot",
                )?;
                let length_slot = self
                    .backend
                    .builder
                    .build_struct_gep(header, frozen, 0, "buffer.into_shared_buffer.length.slot")
                    .map_err(compiler_diagnostic)?;
                self.backend
                    .builder
                    .build_store(length_slot, length)
                    .map_err(compiler_diagnostic)?;
                let source_data = self.backend.buffer_data_pointer(*buffer, llvm_element)?;
                let data = self.backend.buffer_data_pointer(frozen, llvm_element)?;
                let stride = self.backend.target_data.get_abi_size(&llvm_element);
                let bytes = self
                    .backend
                    .builder
                    .build_int_mul(
                        length,
                        self.backend.size_type.const_int(stride, false),
                        "buffer.into_shared_buffer.bytes",
                    )
                    .map_err(compiler_diagnostic)?;
                let alignment = self.backend.target_data.get_abi_alignment(&llvm_element);
                self.backend
                    .builder
                    .build_memcpy(data, alignment, source_data, alignment, bytes)
                    .map_err(compiler_diagnostic)?;
                self.backend.build_unique_free(*buffer, span.clone())?;
                // The `BufferAllocation` use records the element finalizer the
                // frozen buffer installs.
                if let Some(finalizer) = self
                    .artifact_use_function(owner, crate::ArtifactUseSite::BufferAllocation(call_id))
                {
                    self.backend.set_gc_finalizer(frozen, finalizer)?;
                }
                Ok(frozen.as_any_value_enum())
            }
            IntrinsicFunction::BufferTransfer => self.emit_buffer_transfer(call, arguments, &span),
            IntrinsicFunction::BufferClone => {
                self.emit_buffer_clone(owner, call, call_id, arguments, &span)
            }
            IntrinsicFunction::CallerFile => {
                let BasicValueEnum::PointerValue(source) =
                    self.load_caller_site_field(environment, 0, &span)?
                else {
                    return Err(unsupported("caller file bytes"));
                };
                let BasicValueEnum::IntValue(length) =
                    self.load_caller_site_field(environment, 1, &span)?
                else {
                    return Err(unsupported("caller file length"));
                };
                self.backend
                    .build_string_from_bytes(source, length, span.clone())
                    .map(|string| string.as_any_value_enum())
            }
            IntrinsicFunction::CallerLine | IntrinsicFunction::CallerColumn => {
                let index = if intrinsic == IntrinsicFunction::CallerLine {
                    2
                } else {
                    3
                };
                self.load_caller_site_field(environment, index, &span)
                    .map(|value| value.as_any_value_enum())
            }
            IntrinsicFunction::ReactiveScope => {
                // The unit argument is evaluated by the call route; then create
                // the ambient scope.
                Ok(self
                    .backend
                    .build_reactive_runtime_call(
                        "__staple_reactive_scope_create",
                        &[],
                        Some(
                            self.backend
                                .context
                                .ptr_type(AddressSpace::default())
                                .into(),
                        ),
                        "reactive.scope",
                        span.clone(),
                    )?
                    .ok_or_else(|| {
                        Diagnostic::new(
                            call.origin.span.clone(),
                            "reactive scope creation returned no value",
                        )
                    })?
                    .as_any_value_enum())
            }
            IntrinsicFunction::Reaction => Err(unsupported("reaction")),
            IntrinsicFunction::Batch => Err(unsupported("batch")),
            IntrinsicFunction::Snapshot => Err(unsupported("snapshot")),
            IntrinsicFunction::CoroutineBlockOn => {
                let [BasicMetadataValueEnum::PointerValue(frame)] = arguments else {
                    return Err(Diagnostic::new(
                        span,
                        "`block_on` operand is not a coroutine value",
                    ));
                };
                self.emit_coroutine_drive(owner, call, *frame, environment, &span)
            }
            IntrinsicFunction::SchedulerCreate
            | IntrinsicFunction::TaskScope
            | IntrinsicFunction::Spawn
            | IntrinsicFunction::Pump
            | IntrinsicFunction::YieldNow
            | IntrinsicFunction::TaskIsFinished
            | IntrinsicFunction::TaskCancel => {
                self.emit_scheduler_intrinsic(owner, call, intrinsic, arguments, environment)
            }
            IntrinsicFunction::Completion
            | IntrinsicFunction::CompletionWithCancel
            | IntrinsicFunction::CompletionToken
            | IntrinsicFunction::CompletionTokenResolve
            | IntrinsicFunction::CompletionTokenCancel
            | IntrinsicFunction::ResolverComplete
            | IntrinsicFunction::ResolverCancel => {
                self.emit_completion_intrinsic(owner, call, call_id, intrinsic, arguments)
            }
            IntrinsicFunction::Until => Err(unsupported("until")),
        }
    }

    /// The buffer handle's field 0 (`buffer.length`) or 1 (`buffer.capacity`),
    /// with the GEP and the load sharing one name.
    fn emit_buffer_metadata(
        &self,
        call: &crate::LoweredCall,
        arguments: &[BasicMetadataValueEnum<'context>],
        field: u32,
        name: &str,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let [BasicMetadataValueEnum::PointerValue(buffer)] = arguments else {
            return Err(Diagnostic::new(span.clone(), "invalid Buffer handle"));
        };
        let element = intrinsic_buffer_element(call, 0, span)?;
        let llvm_element = self.backend.compile_type(&element)?;
        let header = self.backend.buffer_header_type(llvm_element);
        let slot = self
            .backend
            .builder
            .build_struct_gep(header, *buffer, field, name)
            .map_err(compiler_diagnostic)?;
        self.backend
            .builder
            .build_load(self.backend.size_type, slot, name)
            .map(|value| value.as_any_value_enum())
            .map_err(compiler_diagnostic)
    }

    /// Empty returns `None`; otherwise the last element moves out into `Some`,
    /// the length decrements, and the vacated slot is zeroed.
    fn emit_buffer_pop(
        &self,
        call: &crate::LoweredCall,
        arguments: &[BasicMetadataValueEnum<'context>],
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let [BasicMetadataValueEnum::PointerValue(buffer)] = arguments else {
            return Err(Diagnostic::new(span.clone(), "invalid Buffer handle"));
        };
        let element = intrinsic_buffer_element(call, 0, span)?;
        let Some(option) = crate::typecheck::sum_through_implicit_wrapper(&call.result_type) else {
            return Err(Diagnostic::new(
                span.clone(),
                "Buffer.pop must return Option T",
            ));
        };
        // Lowering records the `None`/`Some` alternatives per concrete
        // instance; the emitter never searches the sum for them.
        let crate::LoweredOptionAlternatives {
            none: none_index,
            some: some_index,
        } = call.buffer_pop.ok_or_else(|| {
            Diagnostic::new(
                span.clone(),
                "Buffer.pop has no recorded Option alternatives",
            )
        })?;
        let llvm_element = self.backend.compile_type(&element)?;
        let header = self.backend.buffer_header_type(llvm_element);
        let length_slot = self
            .backend
            .builder
            .build_struct_gep(header, *buffer, 0, "buffer.length.slot")
            .map_err(compiler_diagnostic)?;
        let length = self
            .backend
            .builder
            .build_load(self.backend.size_type, length_slot, "buffer.length")
            .map_err(compiler_diagnostic)?
            .into_int_value();
        let empty = self
            .backend
            .builder
            .build_int_compare(
                inkwell::IntPredicate::EQ,
                length,
                self.backend.size_type.const_zero(),
                "buffer.empty",
            )
            .map_err(compiler_diagnostic)?;
        let function = self
            .backend
            .builder
            .get_insert_block()
            .and_then(|block| block.get_parent())
            .ok_or_else(|| Diagnostic::new(span.clone(), "Buffer.pop is in a function"))?;
        let none_block = self
            .backend
            .context
            .append_basic_block(function, "buffer.pop.none");
        let some_block = self
            .backend
            .context
            .append_basic_block(function, "buffer.pop.some");
        let merge = self
            .backend
            .context
            .append_basic_block(function, "buffer.pop.done");
        let option_type = self.backend.compile_sum_type(option)?;
        let result_slot = self
            .backend
            .entry_builder()
            .build_alloca(option_type, "buffer.pop.result")
            .map_err(compiler_diagnostic)?;
        self.backend
            .builder
            .build_store(result_slot, option_type.const_zero())
            .map_err(compiler_diagnostic)?;
        let tag_slot = self
            .backend
            .builder
            .build_struct_gep(option_type, result_slot, 0, "buffer.pop.tag")
            .map_err(compiler_diagnostic)?;
        let payload_slot = self
            .backend
            .builder
            .build_struct_gep(option_type, result_slot, 1, "buffer.pop.payload")
            .map_err(compiler_diagnostic)?;
        let payload_type = option_type.get_field_type_at_index(1).ok_or_else(|| {
            internal_invariant(
                staple_syntax::Span::Compiler,
                "Option layout has a payload field at index 1",
            )
        })?;
        let storage = super::layout::SumStorage {
            tag: tag_slot,
            payload: payload_slot,
            alignment: self.backend.target_data.get_abi_alignment(&payload_type),
        };
        self.backend
            .builder
            .build_conditional_branch(empty, none_block, some_block)
            .map_err(compiler_diagnostic)?;

        self.backend.builder.position_at_end(none_block);
        self.backend
            .builder
            .build_store(
                tag_slot,
                self.backend
                    .context
                    .i32_type()
                    .const_int(none_index as u64, false),
            )
            .map_err(compiler_diagnostic)?;
        self.backend
            .builder
            .build_unconditional_branch(merge)
            .map_err(compiler_diagnostic)?;

        self.backend.builder.position_at_end(some_block);
        let next = self
            .backend
            .builder
            .build_int_sub(
                length,
                self.backend.size_type.const_int(1, false),
                "buffer.pop.index",
            )
            .map_err(compiler_diagnostic)?;
        self.backend
            .builder
            .build_store(length_slot, next)
            .map_err(compiler_diagnostic)?;
        let data = self.backend.buffer_data_pointer(*buffer, llvm_element)?;
        let (slot, popped) = self.backend.build_buffer_element_load(
            data,
            llvm_element,
            next,
            "buffer.pop.slot",
            "buffer.pop.value",
        )?;
        self.backend.store_sum_payload(
            popped.as_any_value_enum(),
            &option.alternatives[some_index],
            some_index,
            &storage,
            span.clone(),
        )?;
        self.backend
            .builder
            .build_memset(
                slot,
                self.backend.target_data.get_abi_alignment(&llvm_element),
                self.backend.context.i8_type().const_zero(),
                self.backend.size_type.const_int(
                    self.backend.target_data.get_store_size(&llvm_element),
                    false,
                ),
            )
            .map_err(compiler_diagnostic)?;
        self.backend
            .builder
            .build_unconditional_branch(merge)
            .map_err(compiler_diagnostic)?;

        self.backend.builder.position_at_end(merge);
        self.backend
            .builder
            .build_load(option_type, result_slot, "buffer.pop.option")
            .map(|value| value.as_any_value_enum())
            .map_err(compiler_diagnostic)
    }

    /// Alias trap, capacity check, element memcpy, then length updates.
    fn emit_buffer_transfer(
        &self,
        call: &crate::LoweredCall,
        arguments: &[BasicMetadataValueEnum<'context>],
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let [
            BasicMetadataValueEnum::PointerValue(source),
            BasicMetadataValueEnum::PointerValue(destination),
        ] = arguments
        else {
            return Err(Diagnostic::new(
                span.clone(),
                "Buffer.transfer requires two buffers",
            ));
        };
        let element = intrinsic_buffer_element(call, 0, span)?;
        let llvm_element = self.backend.compile_type(&element)?;
        let header = self.backend.buffer_header_type(llvm_element);
        let aliased = self
            .backend
            .builder
            .build_int_compare(
                inkwell::IntPredicate::EQ,
                *source,
                *destination,
                "buffer.transfer.aliased",
            )
            .map_err(compiler_diagnostic)?;
        self.backend.build_trap_if(aliased, span.clone())?;
        let source_length_slot = self
            .backend
            .builder
            .build_struct_gep(header, *source, 0, "buffer.transfer.source.length.slot")
            .map_err(compiler_diagnostic)?;
        let source_length = self
            .backend
            .builder
            .build_load(
                self.backend.size_type,
                source_length_slot,
                "buffer.transfer.source.length",
            )
            .map_err(compiler_diagnostic)?
            .into_int_value();
        let dest_length_slot = self
            .backend
            .builder
            .build_struct_gep(header, *destination, 0, "buffer.transfer.dest.length.slot")
            .map_err(compiler_diagnostic)?;
        let dest_length = self
            .backend
            .builder
            .build_load(
                self.backend.size_type,
                dest_length_slot,
                "buffer.transfer.dest.length",
            )
            .map_err(compiler_diagnostic)?
            .into_int_value();
        let dest_capacity = self.backend.build_buffer_capacity(
            *destination,
            header,
            "buffer.transfer.dest.capacity.slot",
            "buffer.transfer.dest.capacity",
        )?;
        let dest_remaining = self
            .backend
            .builder
            .build_int_sub(dest_capacity, dest_length, "buffer.transfer.dest.remaining")
            .map_err(compiler_diagnostic)?;
        let insufficient = self
            .backend
            .builder
            .build_int_compare(
                inkwell::IntPredicate::ULT,
                dest_remaining,
                source_length,
                "buffer.transfer.insufficient_capacity",
            )
            .map_err(compiler_diagnostic)?;
        self.backend.build_trap_if(insufficient, span.clone())?;
        let source_data = self.backend.buffer_data_pointer(*source, llvm_element)?;
        let dest_data = self
            .backend
            .buffer_data_pointer(*destination, llvm_element)?;
        let dest_write = self.backend.build_buffer_element_pointer(
            dest_data,
            llvm_element,
            dest_length,
            "buffer.transfer.dest.write",
        )?;
        let stride = self.backend.target_data.get_abi_size(&llvm_element);
        let bytes = self
            .backend
            .builder
            .build_int_mul(
                source_length,
                self.backend.size_type.const_int(stride, false),
                "buffer.transfer.bytes",
            )
            .map_err(compiler_diagnostic)?;
        let alignment = self.backend.target_data.get_abi_alignment(&llvm_element);
        self.backend
            .builder
            .build_memcpy(dest_write, alignment, source_data, alignment, bytes)
            .map_err(compiler_diagnostic)?;
        let new_dest_length = self
            .backend
            .builder
            .build_int_add(
                dest_length,
                source_length,
                "buffer.transfer.dest.next_length",
            )
            .map_err(compiler_diagnostic)?;
        self.backend
            .builder
            .build_store(dest_length_slot, new_dest_length)
            .map_err(compiler_diagnostic)?;
        self.backend
            .builder
            .build_store(source_length_slot, self.backend.size_type.const_zero())
            .map_err(compiler_diagnostic)?;
        Ok(self.backend.unit_value())
    }

    /// Drops every live element of an owned buffer in index order, either by
    /// inline drop glue or by calling a recursive descriptor cleanup.
    fn emit_buffer_element_drops(
        &self,
        buffer: PointerValue<'context>,
        element: &CheckedType,
        glue: &crate::PlannedArtifact,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<()> {
        let llvm_element = self.backend.compile_type(element)?;
        let header = self.backend.buffer_header_type(llvm_element);
        let length = self.backend.build_buffer_length(
            buffer,
            header,
            "buffer.drop.length.slot",
            "buffer.drop.length",
        )?;
        let function = self
            .backend
            .builder
            .get_insert_block()
            .and_then(|block| block.get_parent())
            .ok_or_else(|| Diagnostic::new(span.clone(), "buffer drop outside a function"))?;
        let index_slot = self
            .backend
            .entry_builder()
            .build_alloca(self.backend.size_type, "buffer.drop.index")
            .map_err(compiler_diagnostic)?;
        self.backend
            .builder
            .build_store(index_slot, self.backend.size_type.const_zero())
            .map_err(compiler_diagnostic)?;
        let check = self
            .backend
            .context
            .append_basic_block(function, "buffer.drop.check");
        let body = self
            .backend
            .context
            .append_basic_block(function, "buffer.drop.element");
        let done = self
            .backend
            .context
            .append_basic_block(function, "buffer.drop.done");
        self.backend
            .builder
            .build_unconditional_branch(check)
            .map_err(compiler_diagnostic)?;
        self.backend.builder.position_at_end(check);
        let index = self
            .backend
            .builder
            .build_load(self.backend.size_type, index_slot, "buffer.drop.index")
            .map_err(compiler_diagnostic)?
            .into_int_value();
        let remaining = self
            .backend
            .builder
            .build_int_compare(
                inkwell::IntPredicate::ULT,
                index,
                length,
                "buffer.drop.remaining",
            )
            .map_err(compiler_diagnostic)?;
        self.backend
            .builder
            .build_conditional_branch(remaining, body, done)
            .map_err(compiler_diagnostic)?;
        self.backend.builder.position_at_end(body);
        let data = self.backend.buffer_data_pointer(buffer, llvm_element)?;
        let (slot, value) = self.backend.build_buffer_element_load(
            data,
            llvm_element,
            index,
            "buffer.drop.slot",
            "buffer.drop.value",
        )?;
        if glue.kind == crate::LoweredArtifactDependencyKind::DescriptorDrop {
            let ordinal = glue
                .artifact
                .ok_or_else(|| Diagnostic::new(span.clone(), "missing recursive Buffer cleanup"))?;
            let cleanup = self
                .artifacts
                .get(&ordinal)
                .and_then(|functions| functions.first())
                .copied()
                .ok_or_else(|| {
                    Diagnostic::new(span.clone(), "missing recursive cleanup declaration")
                })?;
            let null = self
                .backend
                .context
                .ptr_type(AddressSpace::default())
                .const_null();
            self.backend
                .builder
                .build_direct_call(cleanup, &[null.into(), slot.into()], "")
                .map_err(compiler_diagnostic)?;
        } else {
            let plan = self.planned_drop_glue(glue, span)?;
            self.emit_drop_glue(value, plan, span)?;
        }
        let next = self
            .backend
            .builder
            .build_int_add(
                index,
                self.backend.size_type.const_int(1, false),
                "buffer.drop.next",
            )
            .map_err(compiler_diagnostic)?;
        self.backend
            .builder
            .build_store(index_slot, next)
            .map_err(compiler_diagnostic)?;
        self.backend
            .builder
            .build_unconditional_branch(check)
            .map_err(compiler_diagnostic)?;
        self.backend.builder.position_at_end(done);
        Ok(())
    }

    /// Allocate an owned destination with the source's capacity, then call the
    /// recorded element `Clone` instance per live element.
    fn emit_buffer_clone(
        &self,
        owner: EmissionOwner,
        call: &crate::LoweredCall,
        call_id: LoweredCallId,
        arguments: &[BasicMetadataValueEnum<'context>],
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let [BasicMetadataValueEnum::PointerValue(source)] = arguments else {
            return Err(Diagnostic::new(span.clone(), "invalid Buffer handle"));
        };
        let element = intrinsic_buffer_element(call, 0, span)?;
        let llvm_element = self.backend.compile_type(&element)?;
        let header = self.backend.buffer_header_type(llvm_element);
        let length = self.backend.build_buffer_length(
            *source,
            header,
            "buffer.clone.source.length.slot",
            "buffer.clone.length",
        )?;
        let capacity = self.backend.build_buffer_capacity(
            *source,
            header,
            "buffer.clone.source.capacity.slot",
            "buffer.clone.capacity",
        )?;
        let destination = self.backend.build_buffer_allocation(
            capacity,
            llvm_element,
            header,
            "buffer.clone",
            true,
            span.clone(),
        )?;
        self.backend.build_buffer_capacity_store(
            destination,
            header,
            capacity,
            "buffer.clone.destination.capacity.slot",
        )?;
        let clone_function = self
            .instance_use_function(owner, crate::ArtifactUseSite::BufferCloneElement(call_id))
            .ok_or_else(|| {
                Diagnostic::new(span.clone(), "buffer clone has no element Clone instance")
            })?;
        let source_data = self.backend.buffer_data_pointer(*source, llvm_element)?;
        let destination_data = self
            .backend
            .buffer_data_pointer(destination, llvm_element)?;
        let destination_length_slot = self
            .backend
            .builder
            .build_struct_gep(
                header,
                destination,
                0,
                "buffer.clone.destination.length.slot",
            )
            .map_err(compiler_diagnostic)?;
        let index_slot = self
            .backend
            .entry_builder()
            .build_alloca(self.backend.size_type, "buffer.clone.index.slot")
            .map_err(compiler_diagnostic)?;
        self.backend
            .builder
            .build_store(index_slot, self.backend.size_type.const_zero())
            .map_err(compiler_diagnostic)?;
        let function = self
            .backend
            .builder
            .get_insert_block()
            .and_then(|block| block.get_parent())
            .ok_or_else(|| Diagnostic::new(span.clone(), "buffer clone function"))?;
        let condition = self
            .backend
            .context
            .append_basic_block(function, "buffer.clone.condition");
        let body = self
            .backend
            .context
            .append_basic_block(function, "buffer.clone.body");
        let done = self
            .backend
            .context
            .append_basic_block(function, "buffer.clone.done");
        self.backend
            .builder
            .build_unconditional_branch(condition)
            .map_err(compiler_diagnostic)?;
        self.backend.builder.position_at_end(condition);
        let index = self
            .backend
            .builder
            .build_load(self.backend.size_type, index_slot, "buffer.clone.index")
            .map_err(compiler_diagnostic)?
            .into_int_value();
        let has_element = self
            .backend
            .builder
            .build_int_compare(
                inkwell::IntPredicate::ULT,
                index,
                length,
                "buffer.clone.has.element",
            )
            .map_err(compiler_diagnostic)?;
        self.backend
            .builder
            .build_conditional_branch(has_element, body, done)
            .map_err(compiler_diagnostic)?;
        self.backend.builder.position_at_end(body);
        let source_slot = self.backend.build_buffer_element_pointer(
            source_data,
            llvm_element,
            index,
            "buffer.clone.source.slot",
        )?;
        let source_element = self
            .backend
            .builder
            .build_load(llvm_element, source_slot, "buffer.clone.source.element")
            .map_err(compiler_diagnostic)?;
        let closure_environment = self
            .backend
            .context
            .ptr_type(AddressSpace::default())
            .const_null();
        let clone_argument: BasicMetadataValueEnum<'context> = if matches!(
            clone_function.get_type().get_param_types().get(1),
            Some(inkwell::types::BasicMetadataTypeEnum::PointerType(_))
        ) {
            source_slot.into()
        } else {
            source_element.into()
        };
        let cloned = self
            .backend
            .builder
            .build_direct_call(
                clone_function,
                &[closure_environment.into(), clone_argument],
                "buffer.clone.element",
            )
            .map_err(compiler_diagnostic)?
            .try_as_basic_value()
            .basic()
            .ok_or_else(|| Diagnostic::new(span.clone(), "Clone result is not first-class"))?;
        self.backend.build_buffer_element_store(
            destination_data,
            llvm_element,
            index,
            cloned,
            "buffer.clone.destination.slot",
            span.clone(),
        )?;
        let next = self
            .backend
            .builder
            .build_int_add(
                index,
                self.backend.size_type.const_int(1, false),
                "buffer.clone.next",
            )
            .map_err(compiler_diagnostic)?;
        self.backend
            .builder
            .build_store(destination_length_slot, next)
            .map_err(compiler_diagnostic)?;
        self.backend
            .builder
            .build_store(index_slot, next)
            .map_err(compiler_diagnostic)?;
        self.backend
            .builder
            .build_unconditional_branch(condition)
            .map_err(compiler_diagnostic)?;
        self.backend.builder.position_at_end(done);
        Ok(destination.as_any_value_enum())
    }

    /// The declared function of one owner artifact-use site, when the owner
    /// records it.
    fn artifact_use_function(
        &self,
        owner: EmissionOwner,
        site: crate::ArtifactUseSite,
    ) -> Option<FunctionValue<'context>> {
        let uses = self.view.artifact_uses(owner)?;
        let ordinal = uses
            .iter()
            .find(|use_| use_.site == site)
            .map(|use_| use_.artifact)?;
        self.artifacts
            .get(&ordinal)
            .and_then(|functions| functions.first())
            .copied()
    }

    /// The declared function of one owner instance-use site, when the owner
    /// records it.
    fn instance_use_function(
        &self,
        owner: EmissionOwner,
        site: crate::ArtifactUseSite,
    ) -> Option<FunctionValue<'context>> {
        let uses = self.view.instance_uses(owner)?;
        let instance = uses
            .iter()
            .find(|use_| use_.site == site)
            .map(|use_| use_.instance)?;
        self.instances.get(&instance).copied()
    }
}

/// The spelling an `Ident<Spelling>` parse accepts: empty for `String`, which
/// accepts any spelling, or the one literal of a literal type. A union of
/// literals, or a type still waiting on a type parameter, names no single
/// spelling.
pub(super) fn ident_type_spelling(value_type: &CheckedType) -> Result<String, String> {
    if crate::contains_type_parameter(value_type) {
        return Err(format!(
            "an identifier spelling must be known when macro code is compiled, found {value_type:?}"
        ));
    }
    match value_type.desugared() {
        CheckedType::String => Ok(String::new()),
        CheckedType::StringLiteralSet(values) if values.len() == 1 => Ok(values[0].clone()),
        CheckedType::StringLiteralSet(values) => Err(format!(
            "an identifier spelling must be one string literal, found {}",
            values
                .iter()
                .map(|value| format!("{value:?}"))
                .collect::<Vec<_>>()
                .join(" | ")
        )),
        other => Err(format!(
            "an identifier spelling must be a string type, found {other:?}"
        )),
    }
}

/// The buffer element type from an intrinsic call's argument: the
/// first element of a product argument, or the argument type itself.
/// The concrete value type a generic intrinsic's type parameter was
/// instantiated with. Substitutions are recorded in declaration order.
fn intrinsic_type_argument(
    call: &crate::LoweredCall,
    index: usize,
    span: &staple_syntax::Span,
) -> CodeGenerationResult<CheckedType> {
    call.substitutions
        .types
        .get(index)
        .map(|substitution| substitution.value_type.clone())
        .ok_or_else(|| Diagnostic::new(span.clone(), "intrinsic is missing a type argument"))
}

fn intrinsic_buffer_element(
    call: &crate::LoweredCall,
    argument: usize,
    span: &staple_syntax::Span,
) -> CodeGenerationResult<CheckedType> {
    let Some(record) = call.arguments.get(argument) else {
        return Err(Diagnostic::new(
            span.clone(),
            "missing Buffer argument record",
        ));
    };
    let buffer_type = match &record.expected {
        CheckedType::Product(product) if !product.is_empty() => {
            &product.position_element(0).unwrap().value_type
        }
        other => other,
    };
    if let Some(element) = crate::buffer_element(buffer_type) {
        return Ok(element.clone());
    }
    if let Some(element) = crate::shared_buffer_element(buffer_type) {
        return Ok(element.clone());
    }
    Err(Diagnostic::new(span.clone(), "invalid Buffer type"))
}

/// Whether a place-pointer failure is the invariant error for an indexed place:
/// indexed targets dispatch through `MutateIndex` and never have an address, so
/// a borrowed argument must not silently materialize a copy.
fn is_indexed_place_error(diagnostic: &Diagnostic) -> bool {
    diagnostic.message
        == "lowered emitter: internal invariant violated: indexed place is missing or malformed"
}

/// A record- or expression-derived value that must be a pointer; a malformed
/// plan reports a diagnostic instead of panicking.
fn pointer_operand<'context>(
    value: BasicValueEnum<'context>,
    what: &str,
    span: &staple_syntax::Span,
) -> CodeGenerationResult<PointerValue<'context>> {
    match value {
        BasicValueEnum::PointerValue(pointer) => Ok(pointer),
        _ => Err(Diagnostic::new(
            span.clone(),
            format!("{what} is not a pointer"),
        )),
    }
}

/// A record- or expression-derived value that must be a struct (a closure,
/// product, or sum); a malformed plan reports a diagnostic.
fn struct_operand<'context>(
    value: BasicValueEnum<'context>,
    what: &str,
    span: &staple_syntax::Span,
) -> CodeGenerationResult<inkwell::values::StructValue<'context>> {
    match value {
        BasicValueEnum::StructValue(value) => Ok(value),
        _ => Err(Diagnostic::new(
            span.clone(),
            format!("{what} is not a struct value"),
        )),
    }
}

/// Store one assembled argument in its final slot, failing when the slot is out
/// of range or already filled (an internal inconsistency in the lowered
/// record).
fn place_argument_slot<'context>(
    slots: &mut [Option<BasicMetadataValueEnum<'context>>],
    slot: usize,
    value: BasicMetadataValueEnum<'context>,
    span: &staple_syntax::Span,
) -> CodeGenerationResult<()> {
    let Some(destination) = slots.get_mut(slot) else {
        return Err(Diagnostic::new(
            span.clone(),
            "lowered emitter: call argument slot is out of range",
        ));
    };
    if destination.is_some() {
        return Err(Diagnostic::new(
            span.clone(),
            "lowered emitter: duplicate call argument slot",
        ));
    }
    *destination = Some(value);
    Ok(())
}

fn invalid_module_diagnostic(message: impl std::fmt::Display) -> Diagnostic {
    Diagnostic::new(
        staple_syntax::Span::Compiler,
        format!("invalid LLVM module: {message}"),
    )
}
