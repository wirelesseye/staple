//! The deterministic specialization worklist.
//!
//! The worklist is the reachable function-instance graph for one lowered
//! program. Roots are module initializer bodies in program initialization
//! order followed by the concrete function templates the current backend
//! emits eagerly (every template whose checked signature contains no declared
//! type parameter and whose relevant-parameter set is empty, so a nested
//! closure that captures an enclosing parameter is never seeded without its
//! construction site's environment). Coroutine body thunks stay demand-driven.
//!
//! Every requested `InstanceKey` is interned in the `SpecializationCatalog`
//! before the instance body is visited, so self-recursion and mutual recursion
//! converge on the reserved ordinal instead of interning a second key. Bodies
//! are materialized in specialization; this module records identity, root and
//! first-discovery order, typed dependency edges, and generated-artifact
//! requests only.

use std::collections::{BTreeSet, HashMap, HashSet};

use staple_syntax::{Diagnostic, Span};

use crate::specialization::{
    ArtifactOrdinal, ArtifactRequestKey, ConstructorAdapterKey, InstanceKey, InstanceOrdinal,
    SpecializationCatalog, SpecializationNameCollision, StructuralMethodKey,
};
use crate::{
    CheckedFunctionType, CheckedType, FunctionId, TraitId, TraitMethodId, contains_type_parameter,
    infer_type_parameters, substitute_type,
};

use super::instance_resolution::{InstanceResolutionRequest, InstanceResolutionTarget};
use super::{
    Arena, ArenaId, BlockId, CallSubstitutions, ConstructorAdapterPlan, ConstructorConstruction,
    ExpressionId, FunctionInstanceId, InitializerId, ItemId, LoweredArtifactPlan,
    LoweredArtifactRequestId, LoweredAwaitId, LoweredCall, LoweredCallEnvironment, LoweredCallId,
    LoweredCallStep, LoweredCallableAdapter, LoweredCallableTarget, LoweredCallableValueId,
    LoweredClosureEnvironment, LoweredCoroId, LoweredCoroutinePlanId, LoweredExpressionKind,
    LoweredItemKind, LoweredPlaceKind, LoweredProductStep, LoweredProgram,
    LoweredReactiveCallbackId, LoweredReactiveOperationId, LoweredReactiveOperationKind,
    LoweredStringTemplatePart, LoweredWithId, Origin, PatternId, PlaceId, RelevantParameters,
    ResolvedInstanceRequest, StructuralBody, StructuralMethodPlan, SubstitutionEnvironment,
    TraitEvidence,
};

/// One reachable function instance in first-discovery order.
#[derive(Debug, Clone)]
pub(crate) struct LoweredFunctionInstance {
    /// The template declaration origin.
    pub origin: Origin,
    /// The source function template this instance materializes in specialization.
    pub template: FunctionId,
    /// Position in `SpecializationCatalog`, equal to the arena ID index.
    pub ordinal: InstanceOrdinal,
    /// Stable generated symbol name planned by the catalog.
    pub name: String,
    /// How the instance was first requested. Roots precede discovered
    /// dependencies in the stable emission order.
    pub request: LoweredInstanceRequest,
    /// The resolved environment specialization reuses for body substitution.
    pub environment: SubstitutionEnvironment,
    /// The template's relevant parameter set.
    pub relevant: RelevantParameters,
    /// The resolved selection when it changes this instance's emitted body.
    pub evidence: Option<TraitEvidence>,
    /// Typed dependency edges in the order the sites were traversed.
    pub dependencies: Vec<LoweredInstanceDependency>,
    /// Generated-artifact references in traversal order.
    pub artifacts: Vec<LoweredArtifactDependency>,
    /// The concrete specialization body. `None` until materialization runs and for
    /// instances whose template has no runtime body (externs, intrinsics).
    pub body: Option<super::instance_body::LoweredInstanceBody>,
    /// Whether the emitter declares this instance on demand with
    /// internal linkage, i.e. its template signature still contains a type
    /// parameter (the same condition `seed_eager_templates` uses to skip the
    /// eager declaration). An instance of a non-generic template keeps the
    /// eager declaration's default linkage. This is deliberately not the
    /// declared-name condition: a generic template can have an empty relevant
    /// environment and still be emitted on demand.
    pub requires_internal_linkage: bool,
    /// Transient traversal state, like `LoweredProgram::loop_depth`: whether the
    /// specialization traversal has visited this instance. The worklist and the
    /// closure loop resume over the append-only arena, so an instance that is
    /// already traversed must never be traversed again. Not part of instance
    /// identity.
    pub traversed: bool,
}

/// How one function instance entered the graph.
#[derive(Debug, Clone)]
pub(crate) enum LoweredInstanceRequest {
    /// Discovered from a module initializer body in initialization order.
    Initializer {
        initializer: InitializerId,
        kind: LoweredInstanceDependencyKind,
        origin: Origin,
    },
    /// Seeded because the current backend emits this concrete template eagerly.
    EagerTemplate,
    /// Discovered while traversing another instance's body.
    Dependency {
        owner: FunctionInstanceId,
        kind: LoweredInstanceDependencyKind,
        origin: Origin,
    },
    /// First requested by a generated artifact's plan (artifact closure).
    Artifact {
        artifact: LoweredArtifactRequestId,
        kind: LoweredInstanceDependencyKind,
        origin: Origin,
    },
    /// First requested by a closure-phase scanner reading an owner body. The
    /// owner is the materialized instance or module initializer whose scan
    /// requested the instance.
    Scan {
        owner: LoweredScanOwner,
        kind: LoweredInstanceDependencyKind,
        origin: Origin,
    },
}

/// The closure-phase owner whose scan first requested an instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum LoweredScanOwner {
    Initializer(InitializerId),
    Instance(FunctionInstanceId),
}

impl LoweredInstanceRequest {
    /// The request origin, whichever root shape first discovered the instance.
    pub(super) fn origin(&self, fallback: &Origin) -> Origin {
        match self {
            LoweredInstanceRequest::Initializer { origin, .. }
            | LoweredInstanceRequest::Dependency { origin, .. }
            | LoweredInstanceRequest::Artifact { origin, .. }
            | LoweredInstanceRequest::Scan { origin, .. } => origin.clone(),
            LoweredInstanceRequest::EagerTemplate => fallback.clone(),
        }
    }
}

/// The lowered-record route that requested a function instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum LoweredInstanceDependencyKind {
    /// A direct call target.
    DirectCall,
    /// The formatter constructor selected for a string template.
    FormattingConstructor,
    /// The formatter finish function selected for a string template.
    FormattingFinish,
    /// The formatter write function a string template's literal parts use.
    FormattingWrite,
    /// A function-valued name, selector, or closure construction.
    CallableValue,
    /// A synthesized thunk adapted into a call argument.
    BlockArgument,
    /// The method function selected by a trait-dependent site.
    TraitMethod,
    /// A derived binding's evaluator thunk.
    DerivedEvaluator,
    /// A reaction/`until`/`batch` callback thunk.
    ReactiveCallback,
    /// A coroutine body thunk created by a `coro` expression.
    CoroutineBody,
    /// The user `Drop` implementation a drop-glue plan calls.
    DropMethod,
    /// The `Clone` method a buffer-clone element copy calls.
    CloneMethod,
}

impl LoweredInstanceDependencyKind {
    /// Stable description for diagnostics and snapshots.
    pub(crate) fn description(self) -> &'static str {
        match self {
            LoweredInstanceDependencyKind::DirectCall => "direct-call",
            LoweredInstanceDependencyKind::FormattingConstructor => "formatting-constructor",
            LoweredInstanceDependencyKind::FormattingFinish => "formatting-finish",
            LoweredInstanceDependencyKind::FormattingWrite => "formatting-write",
            LoweredInstanceDependencyKind::CallableValue => "callable-value",
            LoweredInstanceDependencyKind::BlockArgument => "block-argument",
            LoweredInstanceDependencyKind::TraitMethod => "trait-method",
            LoweredInstanceDependencyKind::DerivedEvaluator => "derived-evaluator",
            LoweredInstanceDependencyKind::ReactiveCallback => "reactive-callback",
            LoweredInstanceDependencyKind::CoroutineBody => "coroutine-body",
            LoweredInstanceDependencyKind::DropMethod => "drop-method",
            LoweredInstanceDependencyKind::CloneMethod => "clone-method",
        }
    }
}

/// One typed edge from an instance body to a requested instance.
#[derive(Debug, Clone)]
pub(crate) struct LoweredInstanceDependency {
    pub instance: FunctionInstanceId,
    pub origin: Origin,
    pub kind: LoweredInstanceDependencyKind,
    /// Whether the artifact closure phase recorded this edge. Closure edges
    /// have no instance-body binding; they are checked against scanner use
    /// records instead of the specialization binding table.
    pub closure_phase: bool,
}

/// One generated-artifact request with its owned plan and its own outgoing
/// edges. Edges may originate from an artifact when a plan requests another
/// artifact (nested drop glue, finalizers) or a source-function instance
/// (selected trait methods).
#[derive(Debug, Clone)]
pub(crate) struct LoweredArtifactRequest {
    pub ordinal: ArtifactOrdinal,
    /// Stable generated symbol name planned by the catalog.
    pub name: String,
    /// The requesting site.
    pub origin: Origin,
    pub request: LoweredArtifactRequestRoot,
    /// The owned plan filling this artifact's generated body. Expansion fills
    /// the variant that matches the artifact's key family.
    pub plan: Option<LoweredArtifactPlan>,
    /// Artifact-to-artifact edges in the order the plan requested them.
    pub artifacts: Vec<LoweredArtifactDependency>,
    /// Artifact-to-instance edges in the order the plan requested them.
    pub instances: Vec<LoweredInstanceDependency>,
    /// Whether the artifact closure engine expanded this artifact. Transient
    /// closure state like `LoweredFunctionInstance::traversed`.
    pub expanded: bool,
}

/// Who first requested a generated artifact.
#[derive(Debug, Clone)]
pub(crate) enum LoweredArtifactRequestRoot {
    Initializer {
        initializer: InitializerId,
    },
    Instance {
        instance: FunctionInstanceId,
        kind: LoweredArtifactDependencyKind,
        origin: Origin,
    },
    /// Another artifact's plan requested this one (artifact closure).
    Artifact {
        artifact: LoweredArtifactRequestId,
        kind: LoweredArtifactDependencyKind,
        origin: Origin,
    },
}

/// The lowered-record route that requested a generated artifact. Every
/// artifact family has a kind so artifact-owned edges stay self-describing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum LoweredArtifactDependencyKind {
    /// A constructor value adapter.
    ConstructorAdapter,
    /// A compiler-generated structural trait method.
    StructuralMethod,
    /// A generated drop-glue plan.
    DropGlue,
    TypeDescriptor,
    TraitDictionary,
    DescriptorDrop,
    CompoundDescriptorDrop,
    DescriptorBoundEntry,
    TraitMemberEntry,
    DynamicStructural,
    InstantiationAdapter,
    ReabstractionThunk,
    ValueConversion,
    /// A generated garbage-collector finalizer.
    GcFinalizer,
    /// A coroutine body's generated resume/cleanup pair.
    CoroutineCodes,
    /// A generated reaction runner.
    ReactionRunner,
    /// A generated `until` runner.
    UntilRunner,
    /// A generated derived-binding runner.
    DerivedRunner,
    /// A generated extern closure adapter.
    ExternAdapter,
}

impl LoweredArtifactDependencyKind {
    /// Stable description for diagnostics and snapshots.
    pub(crate) fn description(self) -> &'static str {
        match self {
            LoweredArtifactDependencyKind::ConstructorAdapter => "constructor-adapter",
            LoweredArtifactDependencyKind::StructuralMethod => "structural-method",
            LoweredArtifactDependencyKind::DropGlue => "drop-glue",
            LoweredArtifactDependencyKind::TypeDescriptor => "type-descriptor",
            LoweredArtifactDependencyKind::TraitDictionary => "trait-dictionary",
            LoweredArtifactDependencyKind::DescriptorDrop => "descriptor-drop",
            LoweredArtifactDependencyKind::CompoundDescriptorDrop => "compound-descriptor-drop",
            LoweredArtifactDependencyKind::DescriptorBoundEntry => "descriptor-bound-entry",
            LoweredArtifactDependencyKind::TraitMemberEntry => "trait-member-entry",
            LoweredArtifactDependencyKind::DynamicStructural => "dynamic-structural",
            LoweredArtifactDependencyKind::InstantiationAdapter => "instantiation-adapter",
            LoweredArtifactDependencyKind::ReabstractionThunk => "reabstraction-thunk",
            LoweredArtifactDependencyKind::ValueConversion => "value-conversion",
            LoweredArtifactDependencyKind::GcFinalizer => "gc-finalizer",
            LoweredArtifactDependencyKind::CoroutineCodes => "coroutine-codes",
            LoweredArtifactDependencyKind::ReactionRunner => "reaction-runner",
            LoweredArtifactDependencyKind::UntilRunner => "until-runner",
            LoweredArtifactDependencyKind::DerivedRunner => "derived-runner",
            LoweredArtifactDependencyKind::ExternAdapter => "extern-adapter",
        }
    }

    /// Whether an edge of this kind may target `key`. A `GcFinalizer` edge
    /// accepts every finalizer subkind, so kinds are compared by key variant
    /// rather than by the per-subkind family name.
    pub(crate) fn matches_key(self, key: &ArtifactRequestKey) -> bool {
        matches!(
            (self, key),
            (
                LoweredArtifactDependencyKind::ConstructorAdapter,
                ArtifactRequestKey::ConstructorAdapter(_)
            ) | (
                LoweredArtifactDependencyKind::StructuralMethod,
                ArtifactRequestKey::StructuralMethod(_)
            ) | (
                LoweredArtifactDependencyKind::DropGlue,
                ArtifactRequestKey::DropGlue(_)
            ) | (
                LoweredArtifactDependencyKind::TraitDictionary,
                ArtifactRequestKey::TraitDictionary(_)
            ) | (
                LoweredArtifactDependencyKind::TypeDescriptor,
                ArtifactRequestKey::TypeDescriptor(_)
            ) | (
                LoweredArtifactDependencyKind::DescriptorDrop,
                ArtifactRequestKey::DescriptorDrop(_)
            ) | (
                LoweredArtifactDependencyKind::CompoundDescriptorDrop,
                ArtifactRequestKey::CompoundDescriptorDrop(_)
            ) | (
                LoweredArtifactDependencyKind::DescriptorBoundEntry,
                ArtifactRequestKey::DescriptorBoundEntry(_)
            ) | (
                LoweredArtifactDependencyKind::TraitMemberEntry,
                ArtifactRequestKey::TraitMemberEntry(_)
            ) | (
                LoweredArtifactDependencyKind::DynamicStructural,
                ArtifactRequestKey::DynamicStructural(_)
            ) | (
                LoweredArtifactDependencyKind::InstantiationAdapter,
                ArtifactRequestKey::InstantiationAdapter(_)
            ) | (
                LoweredArtifactDependencyKind::ReabstractionThunk,
                ArtifactRequestKey::ReabstractionThunk(_)
            ) | (
                LoweredArtifactDependencyKind::ValueConversion,
                ArtifactRequestKey::ValueConversion(_)
            ) | (
                LoweredArtifactDependencyKind::GcFinalizer,
                ArtifactRequestKey::GcFinalizer(_)
            ) | (
                LoweredArtifactDependencyKind::CoroutineCodes,
                ArtifactRequestKey::CoroutineCodes(_)
            ) | (
                LoweredArtifactDependencyKind::ReactionRunner,
                ArtifactRequestKey::ReactionRunner(_)
            ) | (
                LoweredArtifactDependencyKind::UntilRunner,
                ArtifactRequestKey::UntilRunner(_)
            ) | (
                LoweredArtifactDependencyKind::DerivedRunner,
                ArtifactRequestKey::DerivedRunner(_)
            ) | (
                LoweredArtifactDependencyKind::ExternAdapter,
                ArtifactRequestKey::ExternAdapter(_)
            )
        )
    }
}

/// One artifact reference recorded on its requesting instance.
#[derive(Debug, Clone)]
pub(crate) struct LoweredArtifactDependency {
    pub artifact: ArtifactOrdinal,
    pub origin: Origin,
    pub kind: LoweredArtifactDependencyKind,
    /// See `LoweredInstanceDependency::closure_phase`.
    pub closure_phase: bool,
}

/// The built worklist before it is installed on the lowered program. This is
/// the recorder's persisted state: installing it hands the graph to the
/// program, taking it back detaches the graph for the next recording phase.
pub(super) struct SpecializationParts {
    pub instances: Arena<LoweredFunctionInstance, FunctionInstanceId>,
    pub artifacts: Arena<LoweredArtifactRequest, LoweredArtifactRequestId>,
    pub catalog: SpecializationCatalog,
}

/// The append-only interning and edge-recording state shared by the specialization
/// worklist traversal and the artifact closure loop. Exactly one recorder
/// owns the graph at a time; between recording phases the graph persists on
/// the program as `SpecializationParts`. Only this type reserves ordinals,
/// creates instance/artifact records, and writes edges.
pub(super) struct GraphRecorder {
    /// Instances in first-discovery order; the arena index is the ordinal.
    pub(super) instances: Arena<LoweredFunctionInstance, FunctionInstanceId>,
    /// Artifacts in first-discovery order; the arena index is the ordinal.
    pub(super) artifacts: Arena<LoweredArtifactRequest, LoweredArtifactRequestId>,
    /// The append-only instance/artifact key catalog.
    pub(super) catalog: SpecializationCatalog,
    /// Instances awaiting traversal, in discovery order.
    queue: Vec<FunctionInstanceId>,
    /// Traversal watermark into `queue`. The queue is append-only within a
    /// recording session, so a cursor is enough to visit each instance once.
    cursor: usize,
}

impl GraphRecorder {
    fn new() -> Self {
        GraphRecorder {
            instances: Arena::default(),
            artifacts: Arena::default(),
            catalog: SpecializationCatalog::default(),
            queue: Vec::new(),
            cursor: 0,
        }
    }

    pub(super) fn from_parts(parts: SpecializationParts) -> Self {
        GraphRecorder {
            instances: parts.instances,
            artifacts: parts.artifacts,
            catalog: parts.catalog,
            queue: Vec::new(),
            cursor: 0,
        }
    }

    pub(super) fn into_parts(self) -> SpecializationParts {
        SpecializationParts {
            instances: self.instances,
            artifacts: self.artifacts,
            catalog: self.catalog,
        }
    }

    fn enqueue(&mut self, instance: FunctionInstanceId) {
        self.queue.push(instance);
    }

    /// The instances that are queued but not yet traversed, in order. They are
    /// exactly the pending list a resumed traversal must visit.
    #[cfg(test)]
    fn pending(&self) -> Vec<FunctionInstanceId> {
        self.queue[self.cursor..].to_vec()
    }

    /// Interns one resolved source-function request and queues a newly created
    /// instance for traversal. The returned flag reports whether the key was
    /// new, so callers can tell a first discovery from a deduplicated reuse.
    pub(super) fn intern_resolved(
        &mut self,
        program: &LoweredProgram,
        resolved: ResolvedInstanceRequest,
        request: LoweredInstanceRequest,
    ) -> (FunctionInstanceId, bool) {
        let key = resolved.key.clone();
        let ordinal = self.catalog.reserve_instance(key);
        let id = FunctionInstanceId::from_index(ordinal.index());
        if id.index() >= self.instances.len() {
            let origin = function_origin(program, resolved.key.function());
            // The linkage emission gives this instance: a template whose
            // signature has no type parameter keeps the default linkage; every
            // other instance is declared with internal linkage.
            let requires_internal_linkage = program
                .functions
                .get(resolved.key.function())
                .is_some_and(|function| {
                    contains_type_parameter(&CheckedType::Function(Box::new(
                        function.signature.clone(),
                    )))
                });
            // Only the template's own relevant parameters stay in the
            // instance environment. The unpruned environment also carries the
            // requesting site's trait-parameter mappings, which are not
            // declared by this template and would otherwise collide with the
            // same trait parameter's mappings at nested sites.
            let environment = resolved.environment.pruned(&resolved.relevant);
            self.instances.push(LoweredFunctionInstance {
                origin,
                template: resolved.key.function(),
                ordinal,
                name: String::new(),
                request,
                environment,
                relevant: resolved.relevant,
                evidence: resolved.evidence,
                dependencies: Vec::new(),
                artifacts: Vec::new(),
                body: None,
                requires_internal_linkage,
                traversed: false,
            });
            self.queue.push(id);
            return (id, true);
        }
        (id, false)
    }

    pub(super) fn record_instance_edge(
        &mut self,
        owner: TraversalOwner,
        instance: FunctionInstanceId,
        origin: &Origin,
        kind: LoweredInstanceDependencyKind,
    ) {
        self.record_instance_edge_with_phase(owner, instance, origin, kind, false);
    }

    /// Records a closure-phase instance edge, which the specialization validator
    /// must not expect in an instance body's binding table.
    pub(super) fn record_closure_instance_edge(
        &mut self,
        owner: TraversalOwner,
        instance: FunctionInstanceId,
        origin: &Origin,
        kind: LoweredInstanceDependencyKind,
    ) {
        self.record_instance_edge_with_phase(owner, instance, origin, kind, true);
    }

    fn record_instance_edge_with_phase(
        &mut self,
        owner: TraversalOwner,
        instance: FunctionInstanceId,
        origin: &Origin,
        kind: LoweredInstanceDependencyKind,
        closure_phase: bool,
    ) {
        let edge = LoweredInstanceDependency {
            instance,
            origin: origin.clone(),
            kind,
            closure_phase,
        };
        match owner {
            TraversalOwner::Instance(owner) => {
                if let Some(record) = self.instances.get_mut(owner) {
                    record.dependencies.push(edge);
                }
            }
            TraversalOwner::Artifact(owner) => {
                if let Some(record) = self.artifacts.get_mut(owner) {
                    record.instances.push(edge);
                }
            }
            TraversalOwner::Initializer(_) => {}
        }
    }

    /// Reserves one artifact key and records its owning edge. A new key
    /// creates the record with the supplied plan and request root; an existing
    /// key records the additional edge on the owner. The returned flag reports
    /// whether the artifact was newly created, so the closure loop knows which
    /// artifacts still need expansion.
    pub(super) fn request_artifact(
        &mut self,
        key: ArtifactRequestKey,
        plan: Option<LoweredArtifactPlan>,
        origin: &Origin,
        owner: TraversalOwner,
        kind: LoweredArtifactDependencyKind,
    ) -> (ArtifactOrdinal, bool) {
        self.request_artifact_with_phase(key, plan, origin, owner, kind, false)
    }

    /// Reserves one closure-phase artifact request. Closure edges are checked
    /// against scanner use records instead of the specialization binding table.
    pub(super) fn request_closure_artifact(
        &mut self,
        key: ArtifactRequestKey,
        plan: Option<LoweredArtifactPlan>,
        origin: &Origin,
        owner: TraversalOwner,
        kind: LoweredArtifactDependencyKind,
    ) -> (ArtifactOrdinal, bool) {
        self.request_artifact_with_phase(key, plan, origin, owner, kind, true)
    }

    fn request_artifact_with_phase(
        &mut self,
        key: ArtifactRequestKey,
        plan: Option<LoweredArtifactPlan>,
        origin: &Origin,
        owner: TraversalOwner,
        kind: LoweredArtifactDependencyKind,
        closure_phase: bool,
    ) -> (ArtifactOrdinal, bool) {
        let ordinal = self.catalog.reserve_artifact(key);
        let mut created = false;
        if ordinal.index() >= self.artifacts.len() {
            let request = match owner {
                TraversalOwner::Initializer(initializer) => {
                    LoweredArtifactRequestRoot::Initializer { initializer }
                }
                TraversalOwner::Instance(instance) => LoweredArtifactRequestRoot::Instance {
                    instance,
                    kind,
                    origin: origin.clone(),
                },
                TraversalOwner::Artifact(artifact) => LoweredArtifactRequestRoot::Artifact {
                    artifact,
                    kind,
                    origin: origin.clone(),
                },
            };
            self.artifacts.push(LoweredArtifactRequest {
                ordinal,
                name: String::new(),
                origin: origin.clone(),
                request,
                plan,
                artifacts: Vec::new(),
                instances: Vec::new(),
                expanded: false,
            });
            created = true;
        }
        let edge = LoweredArtifactDependency {
            artifact: ordinal,
            origin: origin.clone(),
            kind,
            closure_phase,
        };
        match owner {
            TraversalOwner::Instance(instance) => {
                if let Some(record) = self.instances.get_mut(instance) {
                    record.artifacts.push(edge);
                }
            }
            TraversalOwner::Artifact(artifact) => {
                if let Some(record) = self.artifacts.get_mut(artifact) {
                    record.artifacts.push(edge);
                }
            }
            TraversalOwner::Initializer(_) => {}
        }
        (ordinal, created)
    }

    pub(super) fn assign_names(
        &mut self,
        declared: impl Fn(&InstanceKey) -> Option<String>,
    ) -> Result<(), Vec<Diagnostic>> {
        let names = match self.catalog.planned_names_with(declared) {
            Ok(names) => names,
            Err(SpecializationNameCollision { name }) => {
                return Err(vec![Diagnostic::new(
                    Span::Compiler,
                    format!("specialization name collision: `{name}`"),
                )]);
            }
        };
        let instance_count = self.instances.len();
        for (index, name) in names.iter().take(instance_count).enumerate() {
            if let Some(record) = self
                .instances
                .get_mut(FunctionInstanceId::from_index(index))
            {
                record.name = name.clone();
            }
        }
        for (index, name) in names.iter().skip(instance_count).enumerate() {
            if let Some(record) = self
                .artifacts
                .get_mut(LoweredArtifactRequestId::from_index(index))
            {
                record.name = name.clone();
            }
        }
        Ok(())
    }
}

fn function_origin(program: &LoweredProgram, function: FunctionId) -> Origin {
    program
        .functions
        .get(function)
        .map(|function| function.origin.clone())
        .unwrap_or_else(Origin::compiler)
}

/// Builds the deterministic worklist for one lowered program.
pub(super) fn build(program: &LoweredProgram) -> Result<SpecializationParts, Vec<Diagnostic>> {
    WorklistBuilder::new(program).build()
}

/// The record that requested an instance or artifact. Artifacts own requests
/// once the artifact closure loop expands their plans.
#[derive(Debug, Clone, Copy)]
pub(super) enum TraversalOwner {
    Initializer(InitializerId),
    Instance(FunctionInstanceId),
    Artifact(LoweredArtifactRequestId),
}

impl TraversalOwner {
    fn instance_request(
        self,
        kind: LoweredInstanceDependencyKind,
        origin: &Origin,
    ) -> LoweredInstanceRequest {
        match self {
            TraversalOwner::Initializer(initializer) => LoweredInstanceRequest::Initializer {
                initializer,
                kind,
                origin: origin.clone(),
            },
            TraversalOwner::Instance(instance) => LoweredInstanceRequest::Dependency {
                owner: instance,
                kind,
                origin: origin.clone(),
            },
            TraversalOwner::Artifact(artifact) => LoweredInstanceRequest::Artifact {
                artifact,
                kind,
                origin: origin.clone(),
            },
        }
    }
}

/// Visited nodes for one root/instance body traversal. Shared occurrences are
/// visited once; arena trees cannot cycle, so the sets also bound repeated
/// work across shared memoized expressions.
#[derive(Default)]
struct TraversalVisited {
    blocks: HashSet<BlockId>,
    items: HashSet<ItemId>,
    expressions: HashSet<ExpressionId>,
    places: HashSet<PlaceId>,
    patterns: HashSet<PatternId>,
    calls: HashSet<LoweredCallId>,
    callable_values: HashSet<LoweredCallableValueId>,
    operations: HashSet<LoweredReactiveOperationId>,
    callbacks: HashSet<LoweredReactiveCallbackId>,
    coros: HashSet<LoweredCoroId>,
    awaits: HashSet<LoweredAwaitId>,
    plans: HashSet<LoweredCoroutinePlanId>,
    arguments: HashSet<(LoweredCallId, usize)>,
}

impl TraversalVisited {
    fn clear(&mut self) {
        self.blocks.clear();
        self.items.clear();
        self.expressions.clear();
        self.places.clear();
        self.patterns.clear();
        self.calls.clear();
        self.callable_values.clear();
        self.operations.clear();
        self.callbacks.clear();
        self.coros.clear();
        self.awaits.clear();
        self.plans.clear();
        self.arguments.clear();
    }
}

pub(super) struct WorklistBuilder<'a> {
    program: &'a LoweredProgram,
    recorder: GraphRecorder,
    diagnostics: Vec<Diagnostic>,
    visited: TraversalVisited,
}

impl<'a> WorklistBuilder<'a> {
    fn new(program: &'a LoweredProgram) -> Self {
        WorklistBuilder {
            program,
            recorder: GraphRecorder::new(),
            diagnostics: Vec::new(),
            visited: TraversalVisited::default(),
        }
    }

    fn from_parts(program: &'a LoweredProgram, parts: SpecializationParts) -> Self {
        WorklistBuilder {
            program,
            recorder: GraphRecorder::from_parts(parts),
            diagnostics: Vec::new(),
            visited: TraversalVisited::default(),
        }
    }

    fn build(mut self) -> Result<SpecializationParts, Vec<Diagnostic>> {
        self.seed_initializers();
        self.seed_eager_templates();
        self.process_queue();
        if !self.diagnostics.is_empty() {
            return Err(self.diagnostics);
        }
        self.recorder
            .assign_names(self.program.declared_name_resolver())?;
        Ok(self.recorder.into_parts())
    }

    /// Resumes the worklist over an existing graph: `pending` must name
    /// instances that were newly interned after the last drain and were never
    /// traversed. Seeding nothing, it traverses only `pending` plus anything
    /// newly queued, then re-assigns catalog names. Traversing an instance
    /// twice never recurs; the instance record keeps the watermark.
    pub(super) fn resume(
        program: &'a LoweredProgram,
        parts: SpecializationParts,
        pending: Vec<FunctionInstanceId>,
    ) -> Result<SpecializationParts, Vec<Diagnostic>> {
        let mut builder = WorklistBuilder::from_parts(program, parts);
        for instance in pending {
            builder.recorder.enqueue(instance);
        }
        builder.process_queue();
        if !builder.diagnostics.is_empty() {
            return Err(builder.diagnostics);
        }
        builder
            .recorder
            .assign_names(builder.program.declared_name_resolver())?;
        Ok(builder.recorder.into_parts())
    }

    /// Root order begins with module initializer bodies in program
    /// initialization order; lowering inserts initializers in that order.
    fn seed_initializers(&mut self) {
        let initializers = self
            .program
            .initializers
            .iter()
            .map(|(id, initializer)| (id, initializer.body))
            .collect::<Vec<_>>();
        for (id, body) in initializers {
            self.visited.clear();
            self.traverse_block(body, TraversalOwner::Initializer(id), None);
        }
    }

    /// Root order continues with the same concrete templates the current
    /// backend emits eagerly: signature-free templates and synthesized thunks
    /// with no declared parameter. Coroutine body thunks stay demand-driven,
    /// and unused generic templates are never seeded. Returns the roots this
    /// call newly interned, so a resumed traversal can visit exactly the
    /// instances that have not been traversed yet.
    fn seed_eager_templates(&mut self) -> Vec<FunctionInstanceId> {
        let eager = self
            .program
            .functions
            .iter()
            .filter(|(_, _, function)| !function.class.coroutine_body)
            .filter(|(_, _, function)| {
                !contains_type_parameter(&CheckedType::Function(Box::new(
                    function.signature.clone(),
                )))
            })
            // A concrete signature is not sufficient: a nested closure whose
            // body or captures still depend on an enclosing parameter needs its
            // construction site's environment, so it stays demand-driven
            // instead of becoming a root without an enclosing instance.
            .filter(|(_, id, _)| self.program.relevant_parameters(*id).is_empty())
            // A prebuilt package's object already defines its own functions;
            // the root unit instantiates only those it reaches.
            .filter(|(_, _, function)| !self.program.is_prebuilt_module(function.module))
            // A macro library seeds only its entry functions.
            .filter(|(_, _, function)| {
                self.program.entry_roots.as_ref().is_none_or(|roots| {
                    roots.iter().any(|root| {
                        function.name == *root || function.name.ends_with(&format!(".{root}"))
                    })
                })
            })
            .map(|(_, id, function)| (id, function.signature.clone()))
            .collect::<Vec<_>>();
        let mut roots = Vec::new();
        for (function, signature) in eager {
            if let Some(id) = self.request_eager(function, signature) {
                roots.push(id);
            }
        }
        roots
    }

    fn request_eager(
        &mut self,
        function: FunctionId,
        signature: CheckedFunctionType,
    ) -> Option<FunctionInstanceId> {
        let origin = function_origin(self.program, function);
        let request = InstanceResolutionRequest {
            function,
            origin: origin.clone(),
            function_type: signature,
            substitutions: CallSubstitutions::default(),
            evidence: None,
            target: InstanceResolutionTarget::Root,
        };
        match self.program.resolve_instance_request(&request) {
            Ok(resolved) => {
                let (id, created) = self.recorder.intern_resolved(
                    self.program,
                    resolved,
                    LoweredInstanceRequest::EagerTemplate,
                );
                created.then_some(id)
            }
            Err(diagnostic) => {
                self.diagnostics.push(diagnostic);
                None
            }
        }
    }

    fn process_queue(&mut self) {
        while self.recorder.cursor < self.recorder.queue.len() {
            let instance = self.recorder.queue[self.recorder.cursor];
            self.recorder.cursor += 1;
            self.traverse_instance(instance);
        }
    }

    fn traverse_instance(&mut self, instance: FunctionInstanceId) {
        if let Some(record) = self.recorder.instances.get_mut(instance) {
            if record.traversed {
                return;
            }
            record.traversed = true;
        }
        let enclosing = self.resolved_request(instance);
        // A prebuilt function's callees are its object's business.
        if self.program.is_prebuilt_instance(&enclosing.key) {
            return;
        }
        let function = enclosing.key.function();
        let body = self
            .program
            .functions
            .get(function)
            .and_then(|function| function.body);
        let Some(body) = body else {
            return;
        };
        self.visited.clear();
        self.traverse_block(body, TraversalOwner::Instance(instance), Some(&enclosing));
    }

    /// Reconstructs the resolver view of an interned instance for nested and
    /// current-environment requests.
    fn resolved_request(&self, instance: FunctionInstanceId) -> ResolvedInstanceRequest {
        let record = self
            .recorder
            .instances
            .get(instance)
            .expect("internal invariant violated: worklist queue holds interned instances");
        let key = self
            .recorder
            .catalog
            .instance(record.ordinal)
            .expect("internal invariant violated: interned instance has a catalog key")
            .clone();
        ResolvedInstanceRequest {
            key,
            environment: record.environment.clone(),
            relevant: record.relevant.clone(),
            evidence: record.evidence.clone(),
        }
    }

    fn function_signature(&self, function: FunctionId) -> Option<CheckedFunctionType> {
        self.program
            .functions
            .get(function)
            .map(|function| function.signature.clone())
    }

    #[allow(clippy::too_many_arguments)]
    fn request_function(
        &mut self,
        function: FunctionId,
        origin: &Origin,
        function_type: CheckedFunctionType,
        substitutions: CallSubstitutions,
        evidence: Option<TraitEvidence>,
        target: InstanceResolutionTarget<'_>,
        owner: TraversalOwner,
        kind: LoweredInstanceDependencyKind,
        differential: bool,
        polymorphic: bool,
    ) -> Option<FunctionInstanceId> {
        self.request_function_in_scope(
            function,
            origin,
            function_type,
            substitutions,
            evidence,
            target,
            owner,
            kind,
            differential,
            polymorphic,
            None,
        )
    }

    /// Like `request_function`, with an explicit run-time scope for a member
    /// instance requested without an enclosing instance.
    #[allow(clippy::too_many_arguments)]
    fn request_function_in_scope(
        &mut self,
        function: FunctionId,
        origin: &Origin,
        function_type: CheckedFunctionType,
        substitutions: CallSubstitutions,
        evidence: Option<TraitEvidence>,
        target: InstanceResolutionTarget<'_>,
        owner: TraversalOwner,
        kind: LoweredInstanceDependencyKind,
        differential: bool,
        polymorphic: bool,
        explicit: Option<crate::RuntimeScope>,
    ) -> Option<FunctionInstanceId> {
        // A function with no relevant template parameters has exactly one
        // instance. The requesting site's callable type may be a coerced view
        // of the template (for example a `Never` result coerced to the
        // enclosing function's result type), which carries no instance
        // identity; the template signature is then the correct request.
        let (function_type, substitutions, evidence) =
            if self.program.relevant_parameters(function).is_empty() {
                match self.function_signature(function) {
                    Some(signature) => (signature, CallSubstitutions::default(), None),
                    None => (function_type, substitutions, evidence),
                }
            } else {
                (function_type, substitutions, evidence)
            };
        let current = matches!(target, InstanceResolutionTarget::Current(_));
        let caller_runtime = match &target {
            InstanceResolutionTarget::Root => BTreeSet::new(),
            InstanceResolutionTarget::Nested(enclosing)
            | InstanceResolutionTarget::Current(enclosing) => enclosing.key.runtime_ids(),
        };
        let call_function_type = function_type.clone();
        let call_substitutions = substitutions.clone();
        let request = InstanceResolutionRequest {
            function,
            origin: origin.clone(),
            function_type,
            substitutions,
            evidence,
            target,
        };
        let resolved = if let Some(scope) = &explicit {
            self.program
                .resolve_instance_request_in_scope(&request, scope)
        } else if polymorphic {
            let scope = self.program.scheme_runtime_scope(function);
            self.program
                .resolve_instance_request_in_scope(&request, &scope)
        } else if differential {
            match self.program.differential_call_runtime(
                function,
                &caller_runtime,
                current,
                &call_function_type,
                &call_substitutions,
            ) {
                Some(runtime) => self
                    .program
                    .resolve_instance_request_in_scope(&request, &runtime),
                None => self.program.resolve_instance_request(&request),
            }
        } else {
            self.program.resolve_instance_request(&request)
        };
        match resolved {
            Ok(resolved) => {
                if let Some(diagnostic) =
                    self.program.runaway_instance_diagnostic(&resolved, origin)
                {
                    self.diagnostics.push(diagnostic);
                    return None;
                }
                let request_root = owner.instance_request(kind, origin);
                let (id, _) = self
                    .recorder
                    .intern_resolved(self.program, resolved, request_root);
                self.recorder.record_instance_edge(owner, id, origin, kind);
                Some(id)
            }
            Err(diagnostic) => {
                self.diagnostics.push(diagnostic);
                None
            }
        }
    }

    fn request_artifact(
        &mut self,
        key: ArtifactRequestKey,
        plan: Option<LoweredArtifactPlan>,
        origin: &Origin,
        owner: TraversalOwner,
        kind: LoweredArtifactDependencyKind,
    ) {
        self.recorder
            .request_artifact(key, plan, origin, owner, kind);
    }

    // ------------------------------------------------------------------
    // Body traversal, in lowered evaluation order.
    // ------------------------------------------------------------------

    fn traverse_block(
        &mut self,
        block: BlockId,
        owner: TraversalOwner,
        enclosing: Option<&ResolvedInstanceRequest>,
    ) {
        if !self.visited.blocks.insert(block) {
            return;
        }
        let program = self.program;
        let Some(block) = program.blocks.get(block) else {
            return;
        };
        let items = block.items.clone();
        let result = block.result;
        for item in items {
            self.traverse_item(item, owner, enclosing);
        }
        if let Some(result) = result {
            self.traverse_expression(result, owner, enclosing);
        }
    }

    fn traverse_item(
        &mut self,
        item: ItemId,
        owner: TraversalOwner,
        enclosing: Option<&ResolvedInstanceRequest>,
    ) {
        if !self.visited.items.insert(item) {
            return;
        }
        let program = self.program;
        let Some(item) = program.items.get(item) else {
            return;
        };
        match &item.kind {
            LoweredItemKind::Binding(binding) => {
                // A generic binding's value is a compile-time function
                // template: the backend records only its initialization state
                // and never evaluates the template value.
                if !binding.generic {
                    if let Some(value) = binding.value {
                        self.traverse_expression(value, owner, enclosing);
                    }
                    if let Some(operation) = binding.reactive {
                        self.traverse_reactive_operation(operation, owner, enclosing);
                    }
                }
            }
            LoweredItemKind::PatternBinding(binding) => {
                self.traverse_expression(binding.value, owner, enclosing);
            }
            LoweredItemKind::Assignment(assignment) => {
                self.traverse_place(assignment.target, owner, enclosing);
                self.traverse_expression(assignment.value, owner, enclosing);
                if let (Some(dispatch), Some(evidence)) =
                    (&assignment.mutate_index, &assignment.evidence)
                {
                    let trait_id = evidence_trait_id(evidence);
                    let substitutions =
                        trait_site_substitutions(program, trait_id, &dispatch.arguments);
                    self.handle_trait_site(
                        &item.origin,
                        trait_id,
                        dispatch.method,
                        evidence,
                        None,
                        substitutions,
                        enclosing,
                        owner,
                    );
                }
                if let Some(operation) = assignment.signal_notify {
                    self.traverse_reactive_operation(operation, owner, enclosing);
                }
            }
            LoweredItemKind::Return(item) => {
                self.traverse_expression(item.value, owner, enclosing);
            }
            LoweredItemKind::Break(item) => {
                if let Some(value) = item.value {
                    self.traverse_expression(value, owner, enclosing);
                }
            }
            LoweredItemKind::Continue(_) => {}
            LoweredItemKind::Expression(item) => {
                self.traverse_expression(item.expression, owner, enclosing);
            }
        }
    }

    fn traverse_expression(
        &mut self,
        expression: ExpressionId,
        owner: TraversalOwner,
        enclosing: Option<&ResolvedInstanceRequest>,
    ) {
        if !self.visited.expressions.insert(expression) {
            return;
        }
        let program = self.program;
        let Some(expression) = program.expressions.get(expression) else {
            return;
        };
        self.request_adapter_entailment(expression, owner, enclosing);
        match &expression.kind {
            LoweredExpressionKind::Deferred(_) => {}
            LoweredExpressionKind::Block(block) => {
                self.traverse_block(*block, owner, enclosing);
            }
            LoweredExpressionKind::Name(name) => {
                if let Some(operation) = name.reactive {
                    self.traverse_reactive_operation(operation, owner, enclosing);
                }
            }
            LoweredExpressionKind::Integer(_)
            | LoweredExpressionKind::Float(_)
            | LoweredExpressionKind::String(_)
            | LoweredExpressionKind::CString(_) => {}
            LoweredExpressionKind::SyntaxClone { value }
            | LoweredExpressionKind::SyntaxOrigin { value }
            | LoweredExpressionKind::SyntaxIdentSpelling { value } => {
                self.traverse_expression(*value, owner, enclosing);
            }
            LoweredExpressionKind::SyntaxWithOrigin { value, origin } => {
                self.traverse_expression(*value, owner, enclosing);
                self.traverse_expression(*origin, owner, enclosing);
            }
            LoweredExpressionKind::Access(access) => {
                self.traverse_expression(access.base, owner, enclosing);
            }
            LoweredExpressionKind::Product(product) => {
                for step in &product.steps {
                    match step {
                        LoweredProductStep::Positional { expression, .. }
                        | LoweredProductStep::Designated { expression, .. }
                        | LoweredProductStep::PositionalSpread { expression, .. }
                        | LoweredProductStep::NamedSpread { expression, .. }
                        | LoweredProductStep::Default { expression, .. } => {
                            self.traverse_expression(*expression, owner, enclosing);
                        }
                    }
                }
                for field in &product.fields {
                    self.traverse_expression(*field, owner, enclosing);
                }
            }
            LoweredExpressionKind::RepeatedProduct(product) => {
                self.traverse_expression(product.expression, owner, enclosing);
            }
            LoweredExpressionKind::TypeAscription(ascription) => {
                self.traverse_expression(ascription.value, owner, enclosing);
            }
            LoweredExpressionKind::Logical(logical) => {
                self.traverse_expression(logical.left, owner, enclosing);
                self.traverse_expression(logical.right, owner, enclosing);
            }
            LoweredExpressionKind::Loop(loop_) => {
                self.traverse_block(loop_.body, owner, enclosing);
            }
            LoweredExpressionKind::Match(match_) => {
                self.traverse_expression(match_.subject, owner, enclosing);
                for arm in &match_.arms {
                    self.traverse_pattern(arm.pattern, owner, enclosing);
                    self.traverse_expression(arm.body, owner, enclosing);
                }
            }
            LoweredExpressionKind::Index(index) => {
                self.traverse_expression(index.base, owner, enclosing);
                self.traverse_expression(index.index, owner, enclosing);
                let substitutions =
                    trait_site_substitutions(program, index.trait_id, &index.arguments);
                self.handle_trait_site(
                    &expression.origin,
                    index.trait_id,
                    index.dispatch.method,
                    &index.evidence,
                    index.method_type.clone(),
                    substitutions,
                    enclosing,
                    owner,
                );
            }
            LoweredExpressionKind::StringTemplate(template) => {
                self.request_formatting_helper(
                    program.string_formatting.constructor,
                    &expression.origin,
                    owner,
                    enclosing,
                    LoweredInstanceDependencyKind::FormattingConstructor,
                );
                // Literal parts are written through `Formatter.write`; a
                // template with no literal part never calls it.
                if template
                    .parts
                    .iter()
                    .any(|part| matches!(part, LoweredStringTemplatePart::Literal(_)))
                {
                    self.request_formatting_helper(
                        program.string_formatting.write,
                        &expression.origin,
                        owner,
                        enclosing,
                        LoweredInstanceDependencyKind::FormattingWrite,
                    );
                }
                for part in &template.parts {
                    let LoweredStringTemplatePart::Interpolation(interpolation) = part else {
                        continue;
                    };
                    self.traverse_expression(interpolation.expression, owner, enclosing);
                    let substitutions = trait_site_substitutions(
                        program,
                        interpolation.trait_id,
                        std::slice::from_ref(&interpolation.value_type),
                    );
                    self.handle_trait_site(
                        &expression.origin,
                        interpolation.trait_id,
                        interpolation.method,
                        &interpolation.evidence,
                        None,
                        substitutions,
                        enclosing,
                        owner,
                    );
                }
                self.request_formatting_helper(
                    program.string_formatting.finish,
                    &expression.origin,
                    owner,
                    enclosing,
                    LoweredInstanceDependencyKind::FormattingFinish,
                );
            }
            LoweredExpressionKind::Call(call) => {
                self.traverse_call(*call, owner, enclosing);
            }
            LoweredExpressionKind::CallableValue(value) => {
                self.traverse_callable_value(*value, owner, enclosing);
            }
            LoweredExpressionKind::Resource(_) => {}
            LoweredExpressionKind::With(with) => {
                self.traverse_with(*with, owner, enclosing);
            }
            LoweredExpressionKind::Coro(coro) => {
                self.traverse_coro(*coro, owner, enclosing);
            }
            LoweredExpressionKind::Await(await_) => {
                self.traverse_await(*await_, owner, enclosing);
            }
        }
    }

    fn traverse_pattern(
        &mut self,
        pattern: PatternId,
        owner: TraversalOwner,
        enclosing: Option<&ResolvedInstanceRequest>,
    ) {
        if !self.visited.patterns.insert(pattern) {
            return;
        }
        let program = self.program;
        let Some(pattern) = program.patterns.get(pattern) else {
            return;
        };
        match &pattern.kind {
            super::LoweredPatternKind::Product { elements, .. } => {
                for element in elements {
                    self.traverse_pattern(*element, owner, enclosing);
                }
            }
            super::LoweredPatternKind::Nominal { argument, .. } => {
                self.traverse_pattern(*argument, owner, enclosing);
            }
            super::LoweredPatternKind::At { binding, pattern } => {
                self.traverse_pattern(*binding, owner, enclosing);
                self.traverse_pattern(*pattern, owner, enclosing);
            }
            super::LoweredPatternKind::Wildcard
            | super::LoweredPatternKind::Binding { .. }
            | super::LoweredPatternKind::Literal { .. } => {}
        }
    }

    fn traverse_place(
        &mut self,
        place: PlaceId,
        owner: TraversalOwner,
        enclosing: Option<&ResolvedInstanceRequest>,
    ) {
        if !self.visited.places.insert(place) {
            return;
        }
        let program = self.program;
        let Some(place) = program.places.get(place) else {
            return;
        };
        match &place.kind {
            LoweredPlaceKind::Symbol { .. }
            | LoweredPlaceKind::CapturedCell { .. }
            | LoweredPlaceKind::Resource { .. } => {}
            LoweredPlaceKind::Temporary { expression } => {
                self.traverse_expression(*expression, owner, enclosing);
            }
            LoweredPlaceKind::Dereference { reference, .. } => {
                self.traverse_expression(*reference, owner, enclosing);
            }
            LoweredPlaceKind::ProductElement { base, .. }
            | LoweredPlaceKind::Representation { base } => {
                self.traverse_place(*base, owner, enclosing);
            }
            LoweredPlaceKind::Indexed { base, index } => {
                self.traverse_place(*base, owner, enclosing);
                self.traverse_expression(*index, owner, enclosing);
            }
        }
    }

    fn traverse_with(
        &mut self,
        with: LoweredWithId,
        owner: TraversalOwner,
        enclosing: Option<&ResolvedInstanceRequest>,
    ) {
        let program = self.program;
        let Some(with) = program.withs.get(with) else {
            return;
        };
        self.traverse_expression(with.value, owner, enclosing);
        self.traverse_block(with.body, owner, enclosing);
    }

    fn traverse_coro(
        &mut self,
        coro: LoweredCoroId,
        owner: TraversalOwner,
        enclosing: Option<&ResolvedInstanceRequest>,
    ) {
        let program = self.program;
        if !self.visited.coros.insert(coro) {
            return;
        }
        let Some(coro) = program.coros.get(coro) else {
            return;
        };
        let Some(plan) = program.coroutine_plans.get(coro.plan) else {
            return;
        };
        if !self.visited.plans.insert(coro.plan) {
            return;
        }
        let thunk = plan.thunk;
        let Some(mut function_type) = self.function_signature(thunk) else {
            return;
        };
        // The checker can leave the thunk signature's deferred effect
        // variable uninstantiated while the creation site's plan records the
        // concrete row. The plan's row is authoritative for the instantiated
        // thunk type; inference then maps the signature's variable onto the
        // part of the row the signature does not fix itself. A genuine outer
        // effect parameter stays in the row and is resolved by the enclosing
        // instance.
        function_type.effects = plan.deferred_effects.clone();
        self.request_function(
            thunk,
            &coro.origin,
            function_type,
            CallSubstitutions::default(),
            None,
            nested_target(enclosing),
            owner,
            LoweredInstanceDependencyKind::CoroutineBody,
            false,
            false,
        );
    }

    fn traverse_await(
        &mut self,
        await_: LoweredAwaitId,
        owner: TraversalOwner,
        enclosing: Option<&ResolvedInstanceRequest>,
    ) {
        if !self.visited.awaits.insert(await_) {
            return;
        }
        let program = self.program;
        let Some(await_) = program.awaits.get(await_) else {
            return;
        };
        self.traverse_expression(await_.operand, owner, enclosing);
        // A child plan's thunk is discovered at its `coro` creation site,
        // which owns the capture environment; the operand traversal reaches a
        // direct creation. No request is issued from the await link itself.
    }

    fn traverse_call(
        &mut self,
        call_id: LoweredCallId,
        owner: TraversalOwner,
        enclosing: Option<&ResolvedInstanceRequest>,
    ) {
        if !self.visited.calls.insert(call_id) {
            return;
        }
        let program = self.program;
        let Some(call) = program.calls.get(call_id) else {
            return;
        };
        for step in &call.steps {
            match step {
                LoweredCallStep::Callee { expression } => {
                    self.traverse_expression(*expression, owner, enclosing);
                }
                LoweredCallStep::Argument { argument } => {
                    self.traverse_call_argument(call_id, call, *argument, owner, enclosing);
                }
                LoweredCallStep::ProductElement { expression, .. }
                | LoweredCallStep::ProductSpread { expression, .. }
                | LoweredCallStep::NamedProductSpread { expression, .. }
                | LoweredCallStep::Default { expression, .. } => {
                    self.traverse_expression(*expression, owner, enclosing);
                }
                LoweredCallStep::Resource { .. } => {}
                LoweredCallStep::Invoke => self.traverse_call_target(call, owner, enclosing),
            }
        }
        for index in 0..call.arguments.len() {
            self.traverse_call_argument(call_id, call, index, owner, enclosing);
        }
        if let Some(operation) = call.reactive {
            self.traverse_reactive_operation(operation, owner, enclosing);
        }
    }

    fn request_formatting_helper(
        &mut self,
        function: Option<FunctionId>,
        origin: &Origin,
        owner: TraversalOwner,
        enclosing: Option<&ResolvedInstanceRequest>,
        kind: LoweredInstanceDependencyKind,
    ) {
        let Some(function) = function else {
            return;
        };
        let Some(function_type) = self.function_signature(function) else {
            return;
        };
        self.request_function(
            function,
            origin,
            function_type,
            CallSubstitutions::default(),
            None,
            nested_target(enclosing),
            owner,
            kind,
            false,
            false,
        );
    }

    fn traverse_call_argument(
        &mut self,
        call_id: LoweredCallId,
        call: &LoweredCall,
        index: usize,
        owner: TraversalOwner,
        enclosing: Option<&ResolvedInstanceRequest>,
    ) {
        if !self.visited.arguments.insert((call_id, index)) {
            return;
        }
        let Some(argument) = call.arguments.get(index) else {
            return;
        };
        if let Some(expression) = argument.expression {
            self.traverse_expression(expression, owner, enclosing);
        }
        if let Some(place) = argument.place {
            self.traverse_place(place, owner, enclosing);
        }
        if let Some(thunk) = argument.thunk {
            let Some(function_type) = self.function_signature(thunk) else {
                return;
            };
            self.request_function(
                thunk,
                &call.origin,
                function_type,
                CallSubstitutions::default(),
                None,
                nested_target(enclosing),
                owner,
                LoweredInstanceDependencyKind::BlockArgument,
                false,
                false,
            );
        }
    }

    fn traverse_call_target(
        &mut self,
        call: &LoweredCall,
        owner: TraversalOwner,
        enclosing: Option<&ResolvedInstanceRequest>,
    ) {
        match &call.target {
            LoweredCallableTarget::DirectFunction {
                function,
                environment,
            } => {
                let target = match environment {
                    LoweredCallEnvironment::Current => current_target(enclosing),
                    LoweredCallEnvironment::None | LoweredCallEnvironment::CallerLocation(_) => {
                        nested_target(enclosing)
                    }
                };
                self.request_function(
                    *function,
                    &call.origin,
                    call.function_type.clone(),
                    call.substitutions.clone(),
                    call.evidence.clone(),
                    target,
                    owner,
                    LoweredInstanceDependencyKind::DirectCall,
                    true,
                    false,
                );
                if let Some(enclosing) = enclosing {
                    for obligation in super::trait_dictionaries::callee_runtime_obligations(
                        self.program,
                        *function,
                        &call.substitutions,
                        enclosing,
                        &[],
                    ) {
                        self.request_dictionary_members(
                            &obligation,
                            &call.origin,
                            enclosing,
                            owner,
                        );
                    }
                }
            }
            LoweredCallableTarget::TraitImplementation {
                trait_id, method, ..
            }
            | LoweredCallableTarget::StructuralTraitMethod {
                trait_id, method, ..
            } => {
                let Some(evidence) = &call.evidence else {
                    self.diagnostics.push(Diagnostic::new(
                        call.origin.span.clone(),
                        "trait call has no evidence recipe",
                    ));
                    return;
                };
                self.handle_trait_site(
                    &call.origin,
                    *trait_id,
                    *method,
                    evidence,
                    Some(call.function_type.clone()),
                    call.substitutions.clone(),
                    enclosing,
                    owner,
                );
            }
            LoweredCallableTarget::IndirectClosure { .. }
            | LoweredCallableTarget::ExternalFunction { .. }
            | LoweredCallableTarget::Intrinsic { .. }
            | LoweredCallableTarget::Constructor { .. } => {}
        }
    }

    fn traverse_callable_value(
        &mut self,
        value_id: LoweredCallableValueId,
        owner: TraversalOwner,
        enclosing: Option<&ResolvedInstanceRequest>,
    ) {
        if !self.visited.callable_values.insert(value_id) {
            return;
        }
        let program = self.program;
        let Some(value) = program.callable_values.get(value_id) else {
            return;
        };
        match &value.target {
            LoweredCallableTarget::DirectFunction {
                function,
                environment,
            } => {
                if let Some(scheme) = &value.scheme {
                    let diagnostics = program.polymorphic_construction_diagnostics(
                        Some(*function),
                        scheme,
                        &value.origin,
                    );
                    if !diagnostics.is_empty() {
                        self.diagnostics.extend(diagnostics);
                        return;
                    }
                }
                let current = *environment == LoweredCallEnvironment::Current
                    || value.closure.as_ref().is_some_and(|closure| {
                        closure.environment == LoweredClosureEnvironment::Current
                    });
                let target = if current {
                    current_target(enclosing)
                } else {
                    nested_target(enclosing)
                };
                self.request_function(
                    *function,
                    &value.origin,
                    value.function_type.clone(),
                    value.substitutions.clone(),
                    value.evidence.clone(),
                    target,
                    owner,
                    LoweredInstanceDependencyKind::CallableValue,
                    false,
                    value.scheme.is_some(),
                );
                if let Some(enclosing) = enclosing {
                    for obligation in super::trait_dictionaries::callee_runtime_obligations(
                        self.program,
                        *function,
                        &value.substitutions,
                        enclosing,
                        &value
                            .scheme
                            .as_ref()
                            .map(|scheme| scheme.type_parameter_ids())
                            .unwrap_or_default(),
                    ) {
                        self.request_dictionary_members(
                            &obligation,
                            &value.origin,
                            enclosing,
                            owner,
                        );
                    }
                }
            }
            LoweredCallableTarget::TraitImplementation {
                trait_id, method, ..
            }
            | LoweredCallableTarget::StructuralTraitMethod {
                trait_id, method, ..
            } => {
                if value.scheme.is_some() {
                    let (key, plan) =
                        super::trait_dictionaries::member_value_entry(program, *method);
                    self.request_artifact(
                        key,
                        Some(plan),
                        &value.origin,
                        owner,
                        LoweredArtifactDependencyKind::TraitMemberEntry,
                    );
                    return;
                }
                let Some(evidence) = &value.evidence else {
                    self.diagnostics.push(Diagnostic::new(
                        value.origin.span.clone(),
                        "trait-method value has no evidence recipe",
                    ));
                    return;
                };
                self.handle_trait_site(
                    &value.origin,
                    *trait_id,
                    *method,
                    evidence,
                    Some(value.function_type.clone()),
                    value.substitutions.clone(),
                    enclosing,
                    owner,
                );
            }
            LoweredCallableTarget::Constructor {
                symbol, type_id, ..
            } => {
                if let Some(scheme) = &value.scheme {
                    let diagnostics =
                        program.polymorphic_construction_diagnostics(None, scheme, &value.origin);
                    if !diagnostics.is_empty() {
                        self.diagnostics.extend(diagnostics);
                        return;
                    }
                }
                self.request_constructor_adapter(
                    *symbol,
                    *type_id,
                    value.adapter,
                    &value.function_type,
                    &value.origin,
                    enclosing,
                    owner,
                    value.scheme.as_ref(),
                );
            }
            LoweredCallableTarget::IndirectClosure { .. }
            | LoweredCallableTarget::ExternalFunction { .. }
            | LoweredCallableTarget::Intrinsic { .. } => {}
        }
    }

    fn request_constructor_adapter(
        &mut self,
        symbol: crate::SymbolId,
        type_id: crate::TypeId,
        adapter: LoweredCallableAdapter,
        callable_type: &CheckedFunctionType,
        origin: &Origin,
        enclosing: Option<&ResolvedInstanceRequest>,
        owner: TraversalOwner,
        scheme: Option<&crate::CheckedScheme>,
    ) {
        let environment = enclosing.map(|enclosing| &enclosing.environment);
        let concrete = match concretize_function_type(callable_type, environment, origin) {
            Ok(concrete) => concrete,
            Err(diagnostic) => {
                self.diagnostics.push(diagnostic);
                return;
            }
        };
        let scheme = scheme.map(|scheme| {
            let map = environment
                .map(|environment| environment.substitution_map())
                .unwrap_or_default();
            match crate::substitute_type(CheckedType::Forall(Box::new(scheme.clone())), &map) {
                CheckedType::Forall(scheme) => *scheme,
                _ => unreachable!(),
            }
        });
        let key = if let Some(scheme) = &scheme {
            ConstructorAdapterKey::polymorphic(symbol, type_id, adapter, scheme, origin)
        } else {
            ConstructorAdapterKey::shape(symbol, type_id, adapter, &concrete, origin)
        };
        match key {
            Ok(key) => {
                let plan = LoweredArtifactPlan::ConstructorAdapter(ConstructorAdapterPlan {
                    scheme,
                    symbol,
                    type_id,
                    adapter,
                    callable_type: concrete,
                    construction: ConstructorConstruction::Unexpanded,
                    layout: Vec::new(),
                });
                self.request_artifact(
                    ArtifactRequestKey::ConstructorAdapter(key),
                    Some(plan),
                    origin,
                    owner,
                    LoweredArtifactDependencyKind::ConstructorAdapter,
                );
            }
            Err(diagnostic) => self.diagnostics.push(diagnostic),
        }
    }

    /// Requests the member instances of the dictionaries a scheme adapter
    /// builds from its target's bounds. They have no enclosing instance, so
    /// each is requested in terms of its own parameters.
    fn request_adapter_entailment(
        &mut self,
        expression: &crate::LoweredExpression,
        owner: TraversalOwner,
        enclosing: Option<&ResolvedInstanceRequest>,
    ) {
        let program = self.program;
        let map = enclosing
            .map(|enclosing| enclosing.environment.substitution_map())
            .unwrap_or_default();
        let selections = match super::trait_dictionaries::adapter_entailment(
            program,
            expression,
            &map,
            &expression.origin,
        ) {
            Ok(selections) => selections,
            Err(diagnostic) => {
                self.diagnostics.push(diagnostic);
                return;
            }
        };
        let mut members = Vec::new();
        for (_, selection) in &selections {
            super::trait_dictionaries::for_each_member(selection, &mut |member| {
                members.push(member.clone())
            });
        }
        for member in members {
            let runtime = crate::RuntimeScope {
                types: program
                    .relevant_parameters(member.function)
                    .type_parameters()
                    .collect(),
                effects: program
                    .relevant_parameters(member.function)
                    .effect_parameters()
                    .collect(),
            };
            self.request_function_in_scope(
                member.function,
                &expression.origin,
                member.generic.function_type.clone(),
                member.generic.substitutions.clone(),
                member.generic.evidence.clone(),
                InstanceResolutionTarget::Root,
                owner,
                LoweredInstanceDependencyKind::TraitMethod,
                false,
                false,
                Some(runtime),
            );
        }
    }

    /// Requests every member instance of the dictionaries a run-time
    /// obligation is built from, so bodies can name them.
    fn request_dictionary_members(
        &mut self,
        obligation: &crate::CheckedTraitBound,
        origin: &Origin,
        enclosing: &ResolvedInstanceRequest,
        owner: TraversalOwner,
    ) {
        let program = self.program;
        let bounds = super::trait_dictionaries::enclosing_dictionary_bounds(program, enclosing);
        let selection = match super::trait_dictionaries::select_dictionary(
            program, &bounds, obligation, origin,
        ) {
            Ok(selection) => selection,
            Err(diagnostic) => {
                self.diagnostics.push(diagnostic);
                return;
            }
        };
        let mut members = Vec::new();
        super::trait_dictionaries::for_each_member(&selection, &mut |member| {
            members.push(member.clone())
        });
        for member in members {
            let evidence = (!program.relevant_parameters(member.function).is_empty())
                .then(|| member.evidence.clone());
            self.request_function_in_scope(
                member.function,
                origin,
                member.function_type.clone(),
                member.substitutions.clone(),
                evidence,
                InstanceResolutionTarget::Nested(enclosing),
                owner,
                LoweredInstanceDependencyKind::TraitMethod,
                false,
                false,
                Some(
                    super::trait_dictionaries::evidence_obligation(&member.evidence)
                        .2
                        .map(|method| {
                            super::trait_dictionaries::implementation_method_runtime_scope(
                                program,
                                method,
                                member.function,
                            )
                        })
                        .unwrap_or_default(),
                ),
            );
        }
    }

    /// Resolves one trait-dependent site and records either the selected
    /// method function's instance or a typed structural-method artifact. The
    /// recipe is resolved under the enclosing instance's environment first,
    /// because a declared bound's selected function is only known after
    /// substitution.
    #[allow(clippy::too_many_arguments)]
    fn handle_trait_site(
        &mut self,
        origin: &Origin,
        trait_id: TraitId,
        method: TraitMethodId,
        evidence: &TraitEvidence,
        recorded_type: Option<CheckedFunctionType>,
        substitutions: CallSubstitutions,
        enclosing: Option<&ResolvedInstanceRequest>,
        owner: TraversalOwner,
    ) {
        let program = self.program;
        let site_environment = match program.site_environment(
            origin,
            &substitutions,
            enclosing.map(|enclosing| &enclosing.environment),
        ) {
            Ok(environment) => environment,
            Err(diagnostic) => {
                self.diagnostics.push(diagnostic);
                return;
            }
        };
        // A run-time obligation dispatches through a dictionary and depends on
        // no implementation instance.
        if let Some(enclosing) = enclosing
            && let Some(obligation) = super::trait_dictionaries::site_runtime_obligation(
                &program.semantic_ids,
                evidence,
                &site_environment,
                enclosing.key.runtime(),
            )
        {
            self.request_dictionary_members(&obligation, origin, enclosing, owner);
            return;
        }
        let resolved =
            match program.resolve_trait_evidence(origin, Some(evidence), &site_environment) {
                Ok(resolved) => resolved,
                Err(diagnostic) => {
                    self.diagnostics.push(diagnostic);
                    return;
                }
            };
        let Some(resolved) = resolved else {
            return;
        };
        match &resolved {
            TraitEvidence::ExplicitImplementation {
                function,
                arguments,
                ..
            } => {
                let function_type = match recorded_type.clone() {
                    Some(function_type) => function_type,
                    None => {
                        match instantiate_method_type(program, origin, trait_id, method, arguments)
                        {
                            Ok(function_type) => function_type,
                            Err(diagnostic) => {
                                self.diagnostics.push(diagnostic);
                                return;
                            }
                        }
                    }
                };
                let evidence = if program.relevant_parameters(*function).is_empty() {
                    None
                } else {
                    Some(resolved.clone())
                };
                self.request_function(
                    *function,
                    origin,
                    function_type,
                    substitutions,
                    evidence,
                    nested_target(enclosing),
                    owner,
                    LoweredInstanceDependencyKind::TraitMethod,
                    false,
                    false,
                );
            }
            TraitEvidence::Structural {
                trait_id,
                method,
                structural,
                arguments,
            } => {
                let callable_type = match recorded_type.clone() {
                    Some(function_type) => {
                        match concretize_function_type(
                            &function_type,
                            Some(&site_environment),
                            origin,
                        ) {
                            Ok(function_type) => function_type,
                            Err(diagnostic) => {
                                self.diagnostics.push(diagnostic);
                                return;
                            }
                        }
                    }
                    None => {
                        match instantiate_method_type(
                            program, origin, *trait_id, *method, arguments,
                        ) {
                            Ok(function_type) => function_type,
                            Err(diagnostic) => {
                                self.diagnostics.push(diagnostic);
                                return;
                            }
                        }
                    }
                };
                match StructuralMethodKey::new(
                    *structural,
                    *trait_id,
                    *method,
                    arguments,
                    &callable_type,
                    origin,
                ) {
                    Ok(key) => {
                        let plan = LoweredArtifactPlan::StructuralMethod(StructuralMethodPlan {
                            structural: *structural,
                            trait_id: *trait_id,
                            method: *method,
                            arguments: arguments.clone(),
                            callable_type,
                            body: StructuralBody::Unexpanded,
                        });
                        self.request_artifact(
                            ArtifactRequestKey::StructuralMethod(key),
                            Some(plan),
                            origin,
                            owner,
                            LoweredArtifactDependencyKind::StructuralMethod,
                        );
                    }
                    Err(diagnostic) => self.diagnostics.push(diagnostic),
                }
            }
            TraitEvidence::DeclaredBound { .. } => {
                self.diagnostics.push(Diagnostic::new(
                    origin.span.clone(),
                    "trait evidence did not resolve to a concrete selection",
                ));
            }
        }
    }
}

/// Instantiates a trait method's declared function type from the owned
/// catalogs, mirroring `TypedModule::instantiated_trait_method_type`.
pub(super) fn instantiate_method_type(
    program: &LoweredProgram,
    origin: &Origin,
    trait_id: TraitId,
    method: TraitMethodId,
    arguments: &[CheckedType],
) -> Result<CheckedFunctionType, Diagnostic> {
    let Some(trait_metadata) = program.traits.get(trait_id) else {
        return Err(Diagnostic::new(
            origin.span.clone(),
            format!("trait {} is missing from the lowered catalog", trait_id.0),
        ));
    };
    let Some(method_metadata) = program.trait_methods.get(method) else {
        return Err(Diagnostic::new(
            origin.span.clone(),
            format!(
                "trait method {} is missing from the lowered catalog",
                method.0
            ),
        ));
    };
    if trait_metadata.parameters.len() != arguments.len() {
        return Err(Diagnostic::new(
            origin.span.clone(),
            format!(
                "trait {} has {} parameters for {} completed arguments",
                trait_metadata.name,
                trait_metadata.parameters.len(),
                arguments.len()
            ),
        ));
    }
    let mut inferred = HashMap::new();
    for (parameter, argument) in trait_metadata.parameters.iter().zip(arguments) {
        if !infer_type_parameters(parameter, argument, &mut inferred) {
            return Err(Diagnostic::new(
                origin.span.clone(),
                format!(
                    "cannot instantiate method `{}` of trait `{}` for argument `{argument}`",
                    method_metadata.name, trait_metadata.name
                ),
            ));
        }
    }
    match substitute_type(method_metadata.value_type.clone(), &inferred) {
        CheckedType::Function(function_type) => Ok(*function_type),
        other => Err(Diagnostic::new(
            origin.span.clone(),
            format!(
                "instantiated method `{}` of trait `{}` is not a function: {other}",
                method_metadata.name, trait_metadata.name
            ),
        )),
    }
}

impl<'a> WorklistBuilder<'a> {
    fn traverse_reactive_operation(
        &mut self,
        operation: LoweredReactiveOperationId,
        owner: TraversalOwner,
        enclosing: Option<&ResolvedInstanceRequest>,
    ) {
        if !self.visited.operations.insert(operation) {
            return;
        }
        let program = self.program;
        let Some(operation) = program.reactive_operations.get(operation) else {
            return;
        };
        match &operation.kind {
            LoweredReactiveOperationKind::DerivedCreate {
                evaluator,
                function_type,
                ..
            } => {
                self.request_function(
                    *evaluator,
                    &operation.origin,
                    function_type.clone(),
                    CallSubstitutions::default(),
                    None,
                    nested_target(enclosing),
                    owner,
                    LoweredInstanceDependencyKind::DerivedEvaluator,
                    false,
                    false,
                );
            }
            LoweredReactiveOperationKind::Reaction { callback, .. }
            | LoweredReactiveOperationKind::Until {
                predicate: callback,
                ..
            }
            | LoweredReactiveOperationKind::Batch { callback } => {
                self.traverse_reactive_callback(*callback, owner, enclosing);
            }
            LoweredReactiveOperationKind::SignalCreate { .. }
            | LoweredReactiveOperationKind::SignalRead { .. }
            | LoweredReactiveOperationKind::SignalNotify { .. }
            | LoweredReactiveOperationKind::DerivedRead { .. }
            | LoweredReactiveOperationKind::Scope
            | LoweredReactiveOperationKind::Snapshot => {}
        }
    }

    fn traverse_reactive_callback(
        &mut self,
        callback: LoweredReactiveCallbackId,
        owner: TraversalOwner,
        enclosing: Option<&ResolvedInstanceRequest>,
    ) {
        if !self.visited.callbacks.insert(callback) {
            return;
        }
        let program = self.program;
        let Some(callback) = program.reactive_callbacks.get(callback) else {
            return;
        };
        if let Some(thunk) = callback.thunk {
            self.request_function(
                thunk,
                &callback.origin,
                callback.function_type.clone(),
                CallSubstitutions::default(),
                None,
                nested_target(enclosing),
                owner,
                LoweredInstanceDependencyKind::ReactiveCallback,
                false,
                false,
            );
        }
        if let Some(callable) = callback.callable {
            self.traverse_expression(callable, owner, enclosing);
        }
    }
}

fn nested_target(enclosing: Option<&ResolvedInstanceRequest>) -> InstanceResolutionTarget<'_> {
    match enclosing {
        Some(enclosing) => InstanceResolutionTarget::Nested(enclosing),
        None => InstanceResolutionTarget::Root,
    }
}

/// A `Current` environment needs its enclosing instance; a request without one
/// is treated as a root request, which the resolver still validates.
fn current_target(enclosing: Option<&ResolvedInstanceRequest>) -> InstanceResolutionTarget<'_> {
    match enclosing {
        Some(enclosing) => InstanceResolutionTarget::Current(enclosing),
        None => InstanceResolutionTarget::Root,
    }
}

fn evidence_trait_id(evidence: &TraitEvidence) -> TraitId {
    match evidence {
        TraitEvidence::ExplicitImplementation { trait_id, .. }
        | TraitEvidence::Structural { trait_id, .. }
        | TraitEvidence::DeclaredBound { trait_id, .. } => *trait_id,
    }
}

/// Builds the site recipe for an evidence-only site from the trait's declared
/// parameters and the site's completed arguments, matching the recipe lowered
/// calls already record.
pub(super) fn trait_site_substitutions(
    program: &LoweredProgram,
    trait_id: TraitId,
    arguments: &[CheckedType],
) -> CallSubstitutions {
    let parameters = program
        .traits
        .get(trait_id)
        .map(|trait_| trait_.parameters.clone())
        .unwrap_or_default();
    super::trait_call_substitutions(&parameters, arguments)
}

/// Substitutes a recorded method type through the enclosing or site
/// environment. Leftover declared parameters are reported by the artifact key
/// constructor at `origin`.
pub(super) fn concretize_function_type(
    function_type: &CheckedFunctionType,
    environment: Option<&SubstitutionEnvironment>,
    origin: &Origin,
) -> Result<CheckedFunctionType, Diagnostic> {
    let mut value_type = CheckedType::Function(Box::new(function_type.clone()));
    if let Some(environment) = environment {
        let map = environment.substitution_map();
        value_type = substitute_type(value_type, &map);
    }
    match value_type {
        CheckedType::Function(function_type) => Ok(*function_type),
        other => Err(Diagnostic::new(
            origin.span.clone(),
            format!("substituted callable type is not a function: {other}"),
        )),
    }
}

impl LoweredProgram {
    /// Installs a recorder's graph state on the program.
    pub(super) fn install_graph(&mut self, parts: SpecializationParts) {
        self.instances = parts.instances;
        self.artifacts = parts.artifacts;
        self.specializations = parts.catalog;
    }

    /// Detaches the graph state for recorder use. The program keeps empty
    /// arenas until `install_graph` returns the recorded graph, exactly as the
    /// worklist traversal sees it while it borrows the templates.
    pub(super) fn take_graph(&mut self) -> SpecializationParts {
        SpecializationParts {
            instances: std::mem::take(&mut self.instances),
            artifacts: std::mem::take(&mut self.artifacts),
            catalog: std::mem::take(&mut self.specializations),
        }
    }

    /// Builds and installs the specialization worklist. Every failure is a source
    /// diagnostic at the requesting site; a partially built graph is
    /// discarded.
    pub(super) fn build_specialization_worklist(&mut self) -> Vec<Diagnostic> {
        match build(self) {
            Ok(parts) => {
                self.install_graph(parts);
                Vec::new()
            }
            Err(diagnostics) => diagnostics,
        }
    }

    /// Records the templates a prebuilt package's object defines by name:
    /// module-level, non-generic templates with a declared name, the same
    /// functions the emitter exports from a package unit.
    pub(super) fn record_prebuilt_templates(&mut self) {
        self.prebuilt_packages = match &self.linked_packages {
            Some(packages) => packages.iter().copied().collect(),
            None if self.prebuilt_dependencies => self
                .packages
                .iter()
                .filter(|package| !package.is_root)
                .map(|package| package.id)
                .collect(),
            None => return,
        };
        let names = self.declared_function_names(&self.reserved_symbol_names());
        self.prebuilt_templates = self
            .functions
            .iter()
            .filter(|(_, id, function)| {
                names.contains_key(id)
                    && !function.class.coroutine_body
                    && !contains_type_parameter(&CheckedType::Function(Box::new(
                        function.signature.clone(),
                    )))
                    && self.relevant_parameters(*id).is_empty()
                    && function
                        .binding_symbol
                        .and_then(|symbol| self.symbols.get(symbol))
                        .is_some_and(|symbol| symbol.module_symbol)
                    && self.is_prebuilt_module(function.module)
            })
            .map(|(_, id, _)| id)
            .collect();
    }

    /// Whether a module belongs to a package linked from a prebuilt object.
    pub(super) fn is_prebuilt_module(&self, module: crate::ModuleId) -> bool {
        self.modules
            .get(module)
            .and_then(|module| module.package)
            .is_some_and(|package| self.prebuilt_packages.contains(&package))
    }

    /// Whether an instance is a plain instance of a prebuilt template, which
    /// is declared by name and has no lowered body.
    pub(super) fn is_prebuilt_instance(&self, key: &InstanceKey) -> bool {
        !key.is_dynamic()
            && key.runtime().is_empty()
            && key.substitutions().is_empty()
            && key.evidence().is_none()
            && self.prebuilt_templates.contains(&key.function())
    }

    /// The resolver that names non-generic instances. It computes the
    /// reserved symbol set and the declared names once, so a naming pass
    /// stays linear.
    pub(crate) fn declared_name_resolver(&self) -> impl Fn(&InstanceKey) -> Option<String> + '_ {
        let names = self.declared_function_names(&self.reserved_symbol_names());
        move |key| {
            if !key.runtime().is_empty()
                || !key.substitutions().is_empty()
                || key.evidence().is_some()
            {
                return None;
            }
            names.get(&key.function()).cloned()
        }
    }

    /// The declared name of every function template. The resolver already
    /// mangled `LoweredFunction::name` (`__staple_m…` for the standard library
    /// and multi-module programs, the bare name for single-module code), so a
    /// template keeps it verbatim. A name some symbol outside the catalog
    /// already owns (see [`Self::reserved_symbol_names`]) is not available, and
    /// that template has no declared name: its instance falls back to its
    /// ordinal name. Generic instances have no declared name either.
    ///
    /// Two templates can share a mangled name (for example two nested
    /// functions named `first`). Names are claimed in a fixed order that does
    /// not depend on which instances the program reaches or on any other
    /// package: module-level templates first, then local ones, each in
    /// template order. The first claimant keeps the name and later ones take
    /// `{name}.{n}`, so the same source always yields the same symbols, whatever
    /// program it is compiled into.
    fn declared_function_names(&self, reserved: &HashSet<String>) -> HashMap<FunctionId, String> {
        let module_level = |function: &super::LoweredFunction| {
            function
                .binding_symbol
                .and_then(|symbol| self.symbols.get(symbol))
                .is_some_and(|symbol| symbol.module_symbol)
        };
        let mut templates = self
            .functions
            .iter()
            .map(|(_, id, function)| (id, function))
            .collect::<Vec<_>>();
        templates.sort_by_key(|(_, function)| !module_level(function));
        let mut claimed = HashSet::new();
        let mut names = HashMap::new();
        for (id, function) in templates {
            let base = &function.name;
            if base.is_empty() || reserved.contains(base) {
                continue;
            }
            let mut name = base.clone();
            let mut suffix = 0;
            while !claimed.insert(name.clone()) {
                suffix += 1;
                name = format!("{base}.{suffix}");
            }
            names.insert(id, name);
        }
        names
    }

    /// Symbol names that exist in the emitted module before any catalog
    /// function is declared, so a declared name must not take them: every
    /// function and global the runtime modules define or declare (the emitter
    /// installs them first, so a clashing source function is renamed, as a
    /// standard-library `write` method is by `reactive.ll`'s libc `write`),
    /// every non-intrinsic extern symbol under its declared name
    /// (declared next), and the fixed helpers the backend declares by name
    /// (`main`, the UTF-8 validator, and the lazily declared libc and LLVM
    /// functions, which the backend looks up by name and must never resolve
    /// to a source function). The set is the same for every program, apart
    /// from externs, whatever `LoweredRuntimeRequirements` holds, so names do
    /// not depend on which runtime modules a program installs.
    pub(crate) fn reserved_symbol_names(&self) -> HashSet<String> {
        let mut reserved = runtime_module_symbols().clone();
        for name in [
            "main",
            "__staple_is_valid_utf8",
            "free",
            "memcmp",
            "snprintf",
            "strlen",
            "memchr",
            "llvm.trap",
        ] {
            reserved.insert(name.to_owned());
        }
        for (_, _, symbol) in self.symbols.iter() {
            if !symbol.external || symbol.intrinsic.is_some() || symbol.name.is_empty() {
                continue;
            }
            reserved.insert(external_symbol_name(symbol));
        }
        reserved
    }

    /// The planned emitted name of one interned source-function instance:
    /// the name the worklist assigned from the planned-name vector, which
    /// `validate_specializations` proves agrees with a fresh computation.
    pub(crate) fn planned_name(&self, instance: FunctionInstanceId) -> Option<&str> {
        self.instances
            .get(instance)
            .map(|record| record.name.as_str())
    }

    /// The planned emitted name of one interned generated artifact: the name
    /// the worklist assigned, validated like instance names.
    pub(crate) fn planned_artifact_name(&self, ordinal: ArtifactOrdinal) -> Option<&str> {
        self.artifacts
            .get(LoweredArtifactRequestId::from_index(ordinal.index()))
            .map(|record| record.name.as_str())
    }

    /// The two planned names of a coroutine pair, derived from the pair
    /// artifact's planned name. `planned_names_with` includes both in its
    /// collision check (with every instance and artifact name), so the backend
    /// reads them instead of building unchecked names. `None` for a
    /// non-coroutine artifact or an unreserved ordinal.
    pub(crate) fn planned_coroutine_pair_names(
        &self,
        ordinal: ArtifactOrdinal,
    ) -> Option<(String, String)> {
        let name = self.planned_artifact_name(ordinal)?;
        matches!(
            self.specializations.artifact(ordinal),
            Some(ArtifactRequestKey::CoroutineCodes(_))
        )
        .then(|| (format!("{name}_resume"), format!("{name}_cleanup")))
    }

    /// Validates the installed worklist against its own catalog: dense
    /// ordinals, catalog agreement, planned names, and in-range edges.
    /// Reports an artifact edge whose kind disagrees with the key family of
    /// the artifact it targets. A missing target is reported separately.
    fn validate_artifact_edge_kind(
        &self,
        owner: &str,
        dependency: &LoweredArtifactDependency,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        if let Some(key) = self.specializations.artifact(dependency.artifact)
            && !dependency.kind.matches_key(key)
        {
            diagnostics.push(Diagnostic::new(
                dependency.origin.span.clone(),
                format!(
                    "{owner} has a `{}` edge to `{}` artifact {}",
                    dependency.kind.description(),
                    key.family_name(),
                    dependency.artifact.index()
                ),
            ));
        }
    }

    pub(super) fn validate_specializations(&self) -> Vec<Diagnostic> {
        let mut diagnostics = Vec::new();
        let catalog_instances = self.specializations.instances().count();
        if catalog_instances != self.instances.len() {
            diagnostics.push(Diagnostic::new(
                Span::Compiler,
                format!(
                    "specialization catalog holds {catalog_instances} instances for {} interned instances",
                    self.instances.len()
                ),
            ));
        }
        let catalog_artifacts = self.specializations.artifacts().count();
        if catalog_artifacts != self.artifacts.len() {
            diagnostics.push(Diagnostic::new(
                Span::Compiler,
                format!(
                    "specialization catalog holds {catalog_artifacts} artifacts for {} interned artifacts",
                    self.artifacts.len()
                ),
            ));
        }
        let names = match self
            .specializations
            .planned_names_with(self.declared_name_resolver())
        {
            Ok(names) => names,
            Err(SpecializationNameCollision { name }) => {
                diagnostics.push(Diagnostic::new(
                    Span::Compiler,
                    format!("specialization name collision: `{name}`"),
                ));
                Vec::new()
            }
        };
        for (id, instance) in self.instances.iter() {
            if instance.ordinal.index() != id.index() {
                diagnostics.push(Diagnostic::new(
                    instance.origin.span.clone(),
                    format!(
                        "function instance {} is stored at ordinal {}",
                        id.index(),
                        instance.ordinal.index()
                    ),
                ));
            }
            match self.specializations.instance(instance.ordinal) {
                Some(key) if key.function() == instance.template => {}
                _ => diagnostics.push(Diagnostic::new(
                    instance.origin.span.clone(),
                    format!(
                        "function instance {} does not agree with its specialization key",
                        id.index()
                    ),
                )),
            }
            if names.get(id.index()) != Some(&instance.name) {
                diagnostics.push(Diagnostic::new(
                    instance.origin.span.clone(),
                    format!("function instance {} has an unstable name", id.index()),
                ));
            }
            for dependency in &instance.dependencies {
                if !self.instances.contains(dependency.instance) {
                    diagnostics.push(Diagnostic::new(
                        dependency.origin.span.clone(),
                        format!(
                            "function instance {} depends on missing instance {}",
                            id.index(),
                            dependency.instance.index()
                        ),
                    ));
                }
            }
            for artifact in &instance.artifacts {
                if artifact.artifact.index() >= self.artifacts.len() {
                    diagnostics.push(Diagnostic::new(
                        artifact.origin.span.clone(),
                        format!(
                            "function instance {} references missing artifact {}",
                            id.index(),
                            artifact.artifact.index()
                        ),
                    ));
                }
            }
            for dependency in &instance.artifacts {
                self.validate_artifact_edge_kind(
                    &format!("function instance {}", id.index()),
                    dependency,
                    &mut diagnostics,
                );
            }
            if let LoweredInstanceRequest::Artifact { artifact, .. } = &instance.request
                && !self.artifacts.contains(*artifact)
            {
                diagnostics.push(Diagnostic::new(
                    instance.origin.span.clone(),
                    format!(
                        "function instance {} was requested by missing artifact {}",
                        id.index(),
                        artifact.index()
                    ),
                ));
            }
        }
        for (id, artifact) in self.artifacts.iter() {
            if artifact.ordinal.index() != id.index() {
                diagnostics.push(Diagnostic::new(
                    artifact.origin.span.clone(),
                    format!(
                        "artifact {} is stored at ordinal {}",
                        id.index(),
                        artifact.ordinal.index()
                    ),
                ));
            }
            if !names.is_empty()
                && names.get(self.instances.len() + id.index()) != Some(&artifact.name)
            {
                diagnostics.push(Diagnostic::new(
                    artifact.origin.span.clone(),
                    format!("artifact {} has an unstable name", id.index()),
                ));
            }
            match self.specializations.artifact(artifact.ordinal) {
                Some(key) => {
                    if let Some(plan) = &artifact.plan {
                        if !plan.matches_key(key, &artifact.origin) {
                            diagnostics.push(Diagnostic::new(
                                artifact.origin.span.clone(),
                                format!(
                                    "artifact {} plan `{}` does not rebuild its key `{}`",
                                    id.index(),
                                    plan.family_name(),
                                    key.family_name()
                                ),
                            ));
                        }
                    } else {
                        diagnostics.push(Diagnostic::new(
                            artifact.origin.span.clone(),
                            format!("artifact {} has no owned plan", id.index()),
                        ));
                    }
                }
                None => diagnostics.push(Diagnostic::new(
                    artifact.origin.span.clone(),
                    format!(
                        "artifact {} does not agree with its specialization key",
                        id.index()
                    ),
                )),
            }
            if let LoweredArtifactRequestRoot::Artifact {
                artifact: requester,
                ..
            } = &artifact.request
                && !self.artifacts.contains(*requester)
            {
                diagnostics.push(Diagnostic::new(
                    artifact.origin.span.clone(),
                    format!(
                        "artifact {} was requested by missing artifact {}",
                        id.index(),
                        requester.index()
                    ),
                ));
            }
            for dependency in &artifact.artifacts {
                self.validate_artifact_edge_kind(
                    &format!("artifact {}", id.index()),
                    dependency,
                    &mut diagnostics,
                );
                if dependency.artifact.index() >= self.artifacts.len() {
                    diagnostics.push(Diagnostic::new(
                        dependency.origin.span.clone(),
                        format!(
                            "artifact {} references missing artifact {}",
                            id.index(),
                            dependency.artifact.index()
                        ),
                    ));
                }
            }
            for dependency in &artifact.instances {
                if !self.instances.contains(dependency.instance) {
                    diagnostics.push(Diagnostic::new(
                        dependency.origin.span.clone(),
                        format!(
                            "artifact {} references missing instance {}",
                            id.index(),
                            dependency.instance.index()
                        ),
                    ));
                }
            }
            let name_index = self.instances.len() + id.index();
            if names.get(name_index) != Some(&artifact.name) {
                diagnostics.push(Diagnostic::new(
                    artifact.origin.span.clone(),
                    format!("artifact {} has an unstable name", id.index()),
                ));
            }
        }
        diagnostics
    }
}

/// The declared external symbol name.
fn external_symbol_name(symbol: &super::LoweredSymbol) -> String {
    symbol.name.clone()
}

/// Every function and global name the runtime modules define or declare,
/// parsed once from the same sources the backend installs.
pub(crate) fn runtime_module_symbols() -> &'static HashSet<String> {
    static SYMBOLS: std::sync::OnceLock<HashSet<String>> = std::sync::OnceLock::new();
    SYMBOLS.get_or_init(|| {
        let mut symbols = HashSet::new();
        // `link_io_runtime` prefixes `io.ll` with a target-specific stream
        // accessor and the C library globals or function it reads.
        for name in [
            "stat",
            "lstat",
            "fstat",
            "statx",
            "stat$INODE64",
            "lstat$INODE64",
            "fstat$INODE64",
            "readdir",
            "readdir64",
            "readdir$INODE64",
            "__error",
            "__errno_location",
            "_errno",
            "__staple_fs_errno",
            "__staple_fs_errno_value",
            "__staple_fs_open",
            "__staple_fs_stat",
            "__staple_fs_fstat",
            "__staple_fs_decode",
            "__staple_fs_dir_open",
            "__staple_fs_dir_next",
            "__staple_fs_dir_close",
            "__staple_fs_rename",
            "__staple_io_stream",
            "__acrt_iob_func",
            "stdin",
            "stdout",
            "stderr",
            "__stdinp",
            "__stdoutp",
            "__stderrp",
        ] {
            symbols.insert(name.to_owned());
        }
        for source in [
            include_str!("../gc.ll"),
            include_str!("../coroutine.ll"),
            include_str!("../reactive.ll"),
            include_str!("../io.ll"),
            include_str!("../fs.ll"),
        ] {
            for line in source.lines() {
                let declares = line.starts_with("define") || line.starts_with("declare");
                if !(declares || line.starts_with('@')) {
                    continue;
                }
                let Some(start) = line.find('@') else {
                    continue;
                };
                let name = line[start + 1..]
                    .split(|character: char| {
                        character == '(' || character == ' ' || character == '='
                    })
                    .next()
                    .unwrap_or_default();
                if !name.is_empty() {
                    symbols.insert(name.to_owned());
                }
            }
        }
        symbols
    })
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use crate::{
        NameResolver, ProgramLoader, SubstitutionValue, TypeChecker, TypeParameterId, TypedModule,
    };

    use super::*;

    fn standard_library_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("compiler crate should have a workspace parent")
            .join("stdlib")
    }

    fn checked_program(source: &str) -> TypedModule {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("compiler crate should have a workspace parent");
        let program = ProgramLoader::new()
            .with_standard_library_root(standard_library_root())
            .load_source(source, root)
            .expect("test source should load");
        let resolved = NameResolver::new()
            .resolve_program(program)
            .expect("test source should resolve");
        TypeChecker::new()
            .check(resolved)
            .expect("test source should type check")
    }

    fn lower(source: &str) -> (TypedModule, LoweredProgram) {
        let module = checked_program(source);
        let mut program = LoweredProgram::default();
        let diagnostics = program.snapshot(&module);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert!(program.validate().is_empty());
        let diagnostics = program.build_specialization_worklist();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let diagnostics = program.validate_specializations();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        (module, program)
    }

    fn function_id(program: &LoweredProgram, name: &str) -> FunctionId {
        program
            .functions
            .iter()
            .find(|(_, _, function)| {
                function.name == name || function.name.ends_with(&format!(".{name}"))
            })
            .map(|(_, id, _)| id)
            .unwrap_or_else(|| panic!("no lowered function named {name}"))
    }

    fn instances_of<'a>(
        program: &'a LoweredProgram,
        function: FunctionId,
    ) -> Vec<&'a LoweredFunctionInstance> {
        program
            .instances
            .iter()
            .filter(|(_, instance)| instance.template == function)
            .map(|(_, instance)| instance)
            .collect()
    }

    fn first_type_parameter(instance: &LoweredFunctionInstance) -> TypeParameterId {
        instance
            .relevant
            .type_parameters()
            .next()
            .expect("fixture should have one relevant type parameter")
    }

    #[test]
    fn planned_names_follow_the_declared_name_rule() {
        let (_, program) = lower(concat!(
            "def plain: I32 -> I32 = value => value\n",
            "def generic: <T where Copy T> T -> T = <T where Copy T> value => value\n",
            "let first = plain (1)\n",
            "let second = generic 2\n",
        ));
        let plain = function_id(&program, "plain");
        let generic = function_id(&program, "generic");
        let plain_instance = program
            .instances
            .iter()
            .find(|(_, instance)| instance.template == plain)
            .map(|(id, _)| id)
            .expect("plain has an instance");
        let generic_instance = program
            .instances
            .iter()
            .find(|(_, instance)| instance.template == generic)
            .map(|(id, _)| id)
            .expect("generic has an instance");

        let plain_name = program
            .planned_name(plain_instance)
            .expect("plain has a planned name")
            .to_owned();
        assert_eq!(
            plain_name,
            program.functions.get(plain).expect("template").name,
            "a non-generic template keeps its resolver name verbatim"
        );
        assert_eq!(
            program
                .instances
                .get(plain_instance)
                .expect("instance")
                .name,
            plain_name,
            "the assigned record name agrees with the accessor"
        );
        assert_eq!(
            program
                .planned_name(generic_instance)
                .expect("generic has a planned name"),
            format!("__staple_instance_{}", generic_instance.index()).as_str(),
            "a generic instance keeps its ordinal name"
        );

        // The artifact accessors name every interned artifact by family and
        // ordinal, matching the record the worklist assigned.
        for (_, artifact) in program.artifacts.iter() {
            assert_eq!(
                program.planned_artifact_name(artifact.ordinal),
                Some(artifact.name.as_str())
            );
        }
    }

    fn graph_snapshot(program: &LoweredProgram) -> String {
        let mut out = String::new();
        for (id, instance) in program.instances.iter() {
            let name = program
                .functions
                .get(instance.template)
                .map(|function| function.name.as_str())
                .unwrap_or("<missing>");
            out.push_str(&format!(
                "instance {} {} template={name}\n",
                id.index(),
                instance.name
            ));
            for (parameter, entry) in instance.environment.iter() {
                out.push_str(&format!("  env {} = {:?}\n", parameter.0, entry.value));
            }
            out.push_str(&format!("  request {:?}\n", instance.request));
            for dependency in &instance.dependencies {
                out.push_str(&format!(
                    "  dependency {} {} {:?}\n",
                    dependency.instance.index(),
                    dependency.kind.description(),
                    dependency.origin.span
                ));
            }
            for artifact in &instance.artifacts {
                out.push_str(&format!(
                    "  artifact {} {:?}\n",
                    artifact.artifact.index(),
                    artifact.kind
                ));
            }
        }
        for (id, artifact) in program.artifacts.iter() {
            out.push_str(&format!(
                "artifact {} {} plan={}\n",
                id.index(),
                artifact.name,
                artifact
                    .plan
                    .as_ref()
                    .map(LoweredArtifactPlan::family_name)
                    .unwrap_or("<none>")
            ));
        }
        out
    }

    #[test]
    fn eager_roots_match_the_eager_template_set() {
        let (module, program) = lower(concat!(
            "def plain: I32 -> I32 = value => value\n",
            "def unused: <T where Copy T> T -> T = <T where Copy T> value => value\n",
            "let value: I32 = 1\n",
        ));
        let expected = module
            .functions()
            .iter()
            .chain(module.synthesized_thunks())
            .filter(|function| !function.name.starts_with("__staple_mstd."))
            .filter(|function| {
                !contains_type_parameter(&CheckedType::Function(Box::new(
                    module
                        .type_of_function(function.id)
                        .expect("checked function")
                        .clone(),
                )))
            })
            .filter(|function| !program.coroutine_plan_by_thunk.contains_key(&function.id))
            .map(|function| function.id)
            .collect::<HashSet<_>>();
        let seeded = program
            .instances
            .iter()
            .filter(|(_, instance)| {
                matches!(instance.request, LoweredInstanceRequest::EagerTemplate)
            })
            .filter(|(_, instance)| {
                !program
                    .functions
                    .get(instance.template)
                    .is_some_and(|function| function.name.starts_with("__staple_mstd."))
            })
            .map(|(_, instance)| instance.template)
            .collect::<HashSet<_>>();
        assert!(
            seeded.is_subset(&expected),
            "every eagerly seeded instance is a template the backend emits eagerly"
        );
        let interned = program
            .instances
            .iter()
            .map(|(_, instance)| instance.template)
            .collect::<HashSet<_>>();
        assert!(
            expected.is_subset(&interned),
            "every backend eager template has an instance"
        );
        assert!(
            instances_of(&program, function_id(&program, "unused")).is_empty(),
            "an unused generic template is never seeded"
        );
    }

    #[test]
    fn concrete_signature_closures_with_enclosing_parameters_stay_demand_driven() {
        let (_, program) = lower(concat!(
            "def show_thunk: <T where Copy T, Display T> move T -> (() -> String) = <T where Copy T, Display T> move value => () => \"value=$value\"\n",
            "let shown = show_thunk 1\n",
        ));
        assert!(
            program.instances.iter().all(|(_, instance)| {
                instance.relevant.is_empty()
                    || !matches!(instance.request, LoweredInstanceRequest::EagerTemplate)
            }),
            "a template with relevant parameters is never seeded as a root"
        );
        let nested = program
            .instances
            .iter()
            .find(|(_, instance)| {
                !instance.relevant.is_empty()
                    && !matches!(
                        &instance.origin.span,
                        Span::User {
                            source: Some(source),
                            ..
                        } if source.contains("/stdlib/")
                    )
                    && program
                        .functions
                        .get(instance.template)
                        .is_some_and(|function| {
                            !contains_type_parameter(&CheckedType::Function(Box::new(
                                function.signature.clone(),
                            )))
                        })
            })
            .map(|(_, instance)| instance)
            .expect("the concrete-signature nested closure is still discovered");
        assert!(matches!(
            nested.request,
            LoweredInstanceRequest::Dependency {
                kind: LoweredInstanceDependencyKind::CallableValue,
                ..
            }
        ));
    }

    #[test]
    fn repeated_uses_deduplicate_and_separate_substitutions() {
        let (_, program) = lower(concat!(
            "def identity: <T where Copy T> T -> T = <T where Copy T> value => value\n",
            "let first: I32 = identity 1\n",
            "let second: I32 = identity 1\n",
            "let third: U8 = identity (U8 :: 1)\n",
        ));
        let identity = function_id(&program, "identity");
        let instances = instances_of(&program, identity);
        assert_eq!(instances.len(), 2, "one instance per distinct substitution");
        let mut values = instances
            .iter()
            .map(|instance| {
                let parameter = first_type_parameter(instance);
                instance
                    .environment
                    .type_value(parameter)
                    .cloned()
                    .expect("the relevant parameter is concrete")
            })
            .collect::<Vec<_>>();
        values.sort_by_key(|value| format!("{value:?}"));
        assert_eq!(values, vec![CheckedType::I32, CheckedType::U8]);
        assert!(
            instances.iter().all(|instance| matches!(
                instance.request,
                LoweredInstanceRequest::Initializer { .. }
            )),
            "initializer-discovered instances record the requesting initializer"
        );
    }

    #[test]
    fn call_arguments_discover_instances_before_the_invoked_target() {
        let (_, program) = lower(concat!(
            "def outer: <T where Copy T> T -> T = <T where Copy T> value => value\n",
            "def inner: <T where Copy T> T -> T = <T where Copy T> value => value\n",
            "let result: I32 = outer (inner 1)\n",
        ));
        let outer = instances_of(&program, function_id(&program, "outer"))[0];
        let inner = instances_of(&program, function_id(&program, "inner"))[0];
        assert!(inner.ordinal.index() < outer.ordinal.index());
    }

    #[test]
    fn shared_default_lookup_unifies_all_header_arguments_together() {
        let mut program = LoweredProgram::default();
        let trait_id = TraitId(0);
        let method = TraitMethodId(0);
        let function = FunctionId(0);
        let parameter_id = TypeParameterId(0);
        let parameter = CheckedType::Parameter {
            id: parameter_id,
            name: "T".to_owned(),
            sized: true,
        };
        program
            .trait_implementations
            .push(super::super::LoweredTraitImplementationMetadata {
                origin: Origin::compiler(),
                trait_id,
                parameters: vec![parameter_id],
                arguments: vec![parameter.clone(), parameter],
                bounds: Vec::new(),
                negative: false,
                methods: vec![(method, function)],
            });
        let concrete =
            program
                .trait_implementations
                .push(super::super::LoweredTraitImplementationMetadata {
                    origin: Origin::compiler(),
                    trait_id,
                    parameters: Vec::new(),
                    arguments: vec![CheckedType::I32, CheckedType::U8],
                    bounds: Vec::new(),
                    negative: false,
                    methods: vec![(method, function)],
                });
        assert_eq!(
            program.trait_implementation_id(
                trait_id,
                method,
                function,
                &[CheckedType::I32, CheckedType::U8],
            ),
            Some(concrete)
        );
    }

    #[test]
    fn string_templates_record_formatter_calls() {
        let (_, program) = lower(concat!(
            "def render: <T where Display T> move T -> String = <T where Display T> move value => \"value=$value\"\n",
            "let result: String = render 1\n",
        ));
        let render = instances_of(&program, function_id(&program, "render"))[0];
        for (function, kind) in [
            (
                program.string_formatting.constructor.unwrap(),
                LoweredInstanceDependencyKind::FormattingConstructor,
            ),
            (
                program.string_formatting.write.unwrap(),
                LoweredInstanceDependencyKind::FormattingWrite,
            ),
            (
                program.string_formatting.finish.unwrap(),
                LoweredInstanceDependencyKind::FormattingFinish,
            ),
        ] {
            assert!(render.dependencies.iter().any(|dependency| {
                dependency.kind == kind
                    && program
                        .instances
                        .get(dependency.instance)
                        .is_some_and(|instance| instance.template == function)
            }));
        }
    }

    #[test]
    fn generic_local_function_templates_do_not_leak_parameters() {
        let (_, program) = lower(concat!(
            "def outer: () -> I32 = () => {\n",
            "  def recur: <T> T -> T = <T> value => recur value\n",
            "  recur 1\n",
            "}\n",
        ));
        let outer = function_id(&program, "outer");
        let instance = instances_of(&program, outer)
            .into_iter()
            .next()
            .expect("outer is an eager root");
        assert!(
            instance.relevant.is_empty(),
            "a compile-time local generic template cannot make a parameter relevant"
        );
        assert!(instance.environment.is_empty());
    }

    #[test]
    fn nested_generic_calls_discover_their_dependencies() {
        let (_, program) = lower(concat!(
            "def inner: <T where Copy T> T -> T = <T where Copy T> value => value\n",
            "def outer: <T where Copy T> T -> T = <T where Copy T> value => inner value\n",
            "let applied: I32 = outer 1\n",
        ));
        let inner = function_id(&program, "inner");
        let outer = function_id(&program, "outer");
        let outer_instance = instances_of(&program, outer)
            .into_iter()
            .next()
            .expect("outer instance");
        assert_eq!(
            outer_instance
                .environment
                .type_value(first_type_parameter(outer_instance)),
            Some(&CheckedType::I32)
        );
        let dependency = outer_instance
            .dependencies
            .iter()
            .find(|dependency| {
                program
                    .instances
                    .get(dependency.instance)
                    .is_some_and(|instance| instance.template == inner)
            })
            .expect("outer depends on inner");
        assert_eq!(dependency.kind, LoweredInstanceDependencyKind::DirectCall);
        let inner_instance = program
            .instances
            .get(dependency.instance)
            .expect("inner instance");
        assert_eq!(
            inner_instance
                .environment
                .type_value(first_type_parameter(inner_instance)),
            Some(&CheckedType::I32),
            "the nested call propagates the enclosing substitution"
        );
    }

    #[test]
    fn recursion_terminates_on_the_interned_instance() {
        let (_, program) = lower(concat!(
            "def recursive: <T where Copy T> T -> T = <T where Copy T> value => recursive value\n",
            "let result: I32 = recursive 1\n",
        ));
        let recursive = function_id(&program, "recursive");
        let instances = instances_of(&program, recursive);
        assert_eq!(
            instances.len(),
            1,
            "same-key recursion interns one instance"
        );
        let id = program
            .instances
            .iter()
            .find(|(_, instance)| instance.template == recursive)
            .map(|(id, _)| id)
            .expect("recursive instance");
        assert!(
            instances[0]
                .dependencies
                .iter()
                .any(|dependency| dependency.instance == id
                    && dependency.kind == LoweredInstanceDependencyKind::DirectCall),
            "the recursive call keeps a self dependency"
        );

        let (_, program) = lower(concat!(
            "def ping: <T where Copy T> T -> T = <T where Copy T> value => pong value\n",
            "def pong: <T where Copy T> T -> T = <T where Copy T> value => ping value\n",
            "let result: I32 = ping 1\n",
        ));
        let ping = function_id(&program, "ping");
        let pong = function_id(&program, "pong");
        assert_eq!(instances_of(&program, ping).len(), 1);
        assert_eq!(instances_of(&program, pong).len(), 1);
        let ping_instance = instances_of(&program, ping).into_iter().next().unwrap();
        let pong_instance = instances_of(&program, pong).into_iter().next().unwrap();
        assert!(ping_instance.dependencies.iter().any(|dependency| {
            program
                .instances
                .get(dependency.instance)
                .is_some_and(|instance| instance.template == pong)
        }));
        assert!(pong_instance.dependencies.iter().any(|dependency| {
            program
                .instances
                .get(dependency.instance)
                .is_some_and(|instance| instance.template == ping)
        }));
    }

    #[test]
    fn closure_captures_discover_parameterized_thunks() {
        let (_, program) = lower(concat!(
            "def maker: <T where Copy T> T -> () -> T = <T where Copy T> value => () => value\n",
            "let made_i32 = maker 1\n",
            "let made_string = maker \"x\"\n",
        ));
        let maker = function_id(&program, "maker");
        for maker_instance in instances_of(&program, maker) {
            let dependency = maker_instance
                .dependencies
                .iter()
                .find(|dependency| dependency.kind == LoweredInstanceDependencyKind::CallableValue)
                .expect("the closure construction is a dependency");
            let closure = program
                .instances
                .get(dependency.instance)
                .expect("closure instance");
            assert!(
                !closure.environment.is_empty(),
                "the captured outer substitution enters the closure instance"
            );
        }
    }

    #[test]
    fn declared_bound_calls_select_concrete_methods() {
        let (module, program) = lower(concat!(
            "trait TestShow T { test_show: T -> Bool }\n",
            "impl TestShow I32 { test_show = _ => True }\n",
            "def show_bound: <T where TestShow T> T -> Bool = <T where TestShow T> value => test_show value\n",
            "let shown: Bool = show_bound 1\n",
        ));
        let show_bound = function_id(&program, "show_bound");
        let instance = instances_of(&program, show_bound)
            .into_iter()
            .next()
            .expect("show_bound instance");
        let dependency = instance
            .dependencies
            .iter()
            .find(|dependency| dependency.kind == LoweredInstanceDependencyKind::TraitMethod)
            .expect("the declared bound resolves to a method instance");
        let method = program
            .instances
            .get(dependency.instance)
            .expect("method instance");
        let trait_id = program
            .traits
            .iter()
            .find(|(_, _, metadata)| metadata.name == "TestShow")
            .map(|(_, id, _)| id)
            .expect("TestShow trait");
        let method_id = program
            .traits
            .get(trait_id)
            .expect("trait metadata")
            .methods[0];
        let expected = module
            .trait_impl_method(trait_id, &[CheckedType::I32], method_id)
            .expect("the checker selects the same method");
        assert_eq!(method.template, expected);
        assert!(
            method.environment.is_empty(),
            "a concrete implementation method has no template substitutions"
        );
    }

    #[test]
    fn shared_default_methods_pick_the_matching_implementation() {
        let (_, program) = lower(concat!(
            "trait TestShow T {\n",
            "  test_show: T -> Bool\n",
            "  test_other: T -> Bool = value => test_show value\n",
            "}\n",
            "impl TestShow I32 { test_show = _ => True }\n",
            "impl TestShow U8 { test_show = _ => True }\n",
            "def use_other: <T where TestShow T> T -> Bool = <T where TestShow T> value => test_other value\n",
            "let applied: Bool = use_other 1\n",
            "let other: Bool = use_other (U8 :: 1)\n",
        ));
        let use_other = function_id(&program, "use_other");
        assert_eq!(instances_of(&program, use_other).len(), 2);
        let default = program
            .functions
            .iter()
            .find(|(_, _, function)| function.name.ends_with(".test_other"))
            .map(|(_, id, _)| id)
            .or_else(|| {
                program
                    .functions
                    .iter()
                    .find(|(_, _, function)| function.name.ends_with("test_other"))
                    .map(|(_, id, _)| id)
            });
        if let Some(default) = default {
            let instances = instances_of(&program, default);
            assert!(
                instances.len() <= 2,
                "the shared default method keeps one instance per substitution"
            );
            for instance in instances {
                assert!(
                    instance.dependencies.iter().any(|dependency| {
                        dependency.kind == LoweredInstanceDependencyKind::TraitMethod
                    }),
                    "the default body's declared bound resolves under its own substitution"
                );
                if !instance.relevant.is_empty() {
                    assert!(
                        instance.environment.iter().any(|(_, entry)| {
                            entry.value == SubstitutionValue::Type(CheckedType::I32)
                                || entry.value == SubstitutionValue::Type(CheckedType::U8)
                        }),
                        "a generic shared default keeps its concrete substitution"
                    );
                }
            }
        }
    }

    #[test]
    fn artifact_requests_carry_family_matching_plans() {
        let (_, program) = lower(concat!(
            "type Point wrap (I32, I32)\n",
            "let make: () -> ((I32, I32) -> Point) = () => Point\n",
            "let p = (1, 2)\n",
            "let text = \"${p:?}\"\n",
        ));
        let mut families = HashSet::new();
        for (id, artifact) in program.artifacts.iter() {
            let key = program
                .specializations
                .artifact(artifact.ordinal)
                .expect("artifact has a catalog key");
            let plan = artifact
                .plan
                .as_ref()
                .unwrap_or_else(|| panic!("artifact {id:?} has no owned plan"));
            assert!(
                plan.matches_key(key, &artifact.origin),
                "plan `{}` does not match key `{}`",
                plan.family_name(),
                key.family_name()
            );
            assert!(
                artifact.artifacts.is_empty() && artifact.instances.is_empty(),
                "request-time artifact plans carry no outgoing edges"
            );
            families.insert(key.family_name());
        }
        assert!(
            families.contains("constructor-adapter"),
            "the constructor adapter is requested with its plan"
        );
        assert!(
            families.contains("structural-method"),
            "the structural debug method is requested with its plan"
        );
    }

    #[test]
    fn plan_identity_and_edge_kind_corruption_is_diagnosed() {
        let (_, mut program) = lower(concat!(
            "type Point wrap (I32, I32)\n",
            "let make: () -> ((I32, I32) -> Point) = () => Point\n",
            "let p = (1, 2)\n",
            "let text = \"${p:?}\"\n",
        ));
        let (structural, constructor) = {
            let find = |family: &str| {
                program
                    .artifacts
                    .iter()
                    .find(|(_, artifact)| {
                        program
                            .specializations
                            .artifact(artifact.ordinal)
                            .map(ArtifactRequestKey::family_name)
                            == Some(family)
                    })
                    .map(|(id, _)| id)
                    .unwrap_or_else(|| panic!("no `{family}` artifact"))
            };
            (find("structural-method"), find("constructor-adapter"))
        };

        // A same-family plan whose identity inputs disagree with the key.
        let record = program.artifacts.get_mut(structural).expect("artifact");
        let Some(LoweredArtifactPlan::StructuralMethod(plan)) = record.plan.as_mut() else {
            panic!("structural artifact carries a structural plan");
        };
        plan.structural = match plan.structural {
            crate::StructuralTraitMethod::Index => crate::StructuralTraitMethod::Debug,
            _ => crate::StructuralTraitMethod::Index,
        };
        // An edge whose kind disagrees with its target's key family.
        let ordinal = program.artifacts.get(structural).expect("artifact").ordinal;
        let origin = record_origin(&program, constructor);
        program
            .artifacts
            .get_mut(constructor)
            .expect("artifact")
            .artifacts
            .push(LoweredArtifactDependency {
                artifact: ordinal,
                origin,
                kind: LoweredArtifactDependencyKind::DropGlue,
                closure_phase: false,
            });

        let messages = program
            .validate_specializations()
            .into_iter()
            .map(|diagnostic| diagnostic.message)
            .collect::<Vec<_>>();
        assert!(
            messages
                .iter()
                .any(|message| message.contains("does not rebuild its key")),
            "{messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|message| message.contains("has a `drop-glue` edge to `structural-method`")),
            "{messages:?}"
        );
    }

    fn record_origin(program: &LoweredProgram, artifact: LoweredArtifactRequestId) -> Origin {
        program
            .artifacts
            .get(artifact)
            .expect("artifact")
            .origin
            .clone()
    }

    #[test]
    fn structural_methods_and_constructor_adapters_are_recorded() {
        let (_, program) = lower(concat!(
            "type Point wrap (I32, I32)\n",
            "let make: () -> ((I32, I32) -> Point) = () => Point\n",
            "let p = (1, 2)\n",
            "let text = \"${p:?}\"\n",
        ));
        assert!(
            program.artifacts.iter().any(|(_, artifact)| matches!(
                program.specializations.artifact(artifact.ordinal),
                Some(ArtifactRequestKey::ConstructorAdapter(_))
            )),
            "a constructor value records a constructor-adapter artifact"
        );
        assert!(
            program.artifacts.iter().any(|(_, artifact)| matches!(
                program.specializations.artifact(artifact.ordinal),
                Some(ArtifactRequestKey::StructuralMethod(key))
                    if key.structural == crate::StructuralTraitMethod::Debug
            )),
            "a structural debug interpolation records a structural artifact"
        );
    }

    #[test]
    fn coroutine_body_thunks_stay_demand_driven() {
        let (_, program) = lower(concat!(
            "use std.coroutine.*\n",
            "def task: () -> Coroutine{}<I32> = () => coro { 1 }\n",
            "def unused_task: <T where Copy T> T -> Coroutine{}<T> = <T where Copy T> value => coro { value }\n",
            "let created = task ()\n",
        ));
        let coroutine_instances = program
            .instances
            .iter()
            .filter(|(_, instance)| {
                program
                    .functions
                    .get(instance.template)
                    .is_some_and(|function| function.class.coroutine_body)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            coroutine_instances.len(),
            1,
            "only the reachable coroutine body thunk becomes an instance"
        );
        let (_, instance) = coroutine_instances[0];
        let dependency = program
            .instances
            .iter()
            .find(|(_, owner)| {
                owner
                    .dependencies
                    .iter()
                    .any(|dependency| dependency.instance.index() == instance.ordinal.index())
            })
            .map(|(_, owner)| owner)
            .expect("the creation site depends on the body thunk");
        assert!(
            dependency.dependencies.iter().any(|dependency| {
                dependency.kind == LoweredInstanceDependencyKind::CoroutineBody
            })
        );
    }

    #[test]
    fn reactive_derived_and_callback_thunks_are_discovered() {
        let (_, program) = lower(concat!(
            "let signal count = 0\n",
            "let doubled = count + count\n",
            "reaction { () }\n",
        ));
        let evaluator = program
            .instances
            .iter()
            .find(|(_, instance)| {
                program
                    .functions
                    .get(instance.template)
                    .is_some_and(|function| function.class.derived_evaluator)
            })
            .map(|(_, instance)| instance)
            .expect("the derived evaluator becomes an instance");
        assert!(matches!(
            evaluator.request,
            LoweredInstanceRequest::Initializer {
                kind: LoweredInstanceDependencyKind::DerivedEvaluator,
                ..
            }
        ));

        let callback = program
            .instances
            .iter()
            .find(|(_, instance)| {
                matches!(
                    instance.request,
                    LoweredInstanceRequest::Initializer {
                        kind: LoweredInstanceDependencyKind::ReactiveCallback
                            | LoweredInstanceDependencyKind::BlockArgument,
                        ..
                    }
                )
            })
            .map(|(_, instance)| instance);
        assert!(
            callback.is_some(),
            "the reaction callback thunk becomes an instance"
        );
    }

    #[test]
    fn split_build_and_resume_match_the_full_build() {
        let source = concat!(
            "def identity: <T where Copy T> T -> T = <T where Copy T> value => value\n",
            "def forward: <T where Copy T> T -> T = <T where Copy T> value => identity value\n",
            "let first: I32 = forward 1\n",
            "type Point wrap (I32, I32)\n",
            "let make: () -> ((I32, I32) -> Point) = () => Point\n",
            "let p = (1, 2)\n",
            "let text = \"${p:?}\"\n",
        );
        let (_, baseline) = lower(source);

        let module = checked_program(source);
        let mut split = LoweredProgram::default();
        assert!(split.snapshot(&module).is_empty());
        assert!(split.validate().is_empty());
        let (parts, pending) = {
            let mut builder = WorklistBuilder::new(&split);
            builder.seed_initializers();
            builder.seed_eager_templates();
            let pending = builder.recorder.pending();
            (builder.recorder.into_parts(), pending)
        };
        let parts = WorklistBuilder::resume(&split, parts, pending).expect("resume succeeds");
        split.install_graph(parts);

        assert_eq!(graph_snapshot(&baseline), graph_snapshot(&split));
        assert!(split.validate_specializations().is_empty());
    }

    #[test]
    fn resumed_instances_materialize_without_touching_installed_bodies() {
        use crate::CallTypeSubstitution;

        let source = concat!(
            "def identity: <T where Copy T> T -> T = <T where Copy T> value => value\n",
            "let first: I32 = identity 1\n",
        );
        let module = checked_program(source);
        let mut program = LoweredProgram::default();
        assert!(program.snapshot(&module).is_empty());
        assert!(program.validate().is_empty());
        assert!(program.build_specialization_worklist().is_empty());
        assert!(program.materialize_instance_bodies().is_empty());
        assert!(program.validate_instance_bodies().is_empty());

        let before = program
            .instances
            .iter()
            .map(|(id, instance)| {
                (
                    id.index(),
                    format!("{:?}", instance.body.as_ref().expect("body")),
                )
            })
            .collect::<HashMap<_, _>>();
        let existing = program.instances.len();

        // Append a second concrete instance of the same template through the
        // recorder and traverse it with `resume`, exactly as the artifact
        // closure loop will after an artifact requests a new instance.
        let function = function_id(&program, "identity");
        let template = program.functions.get(function).expect("identity").clone();
        let parameter = match template.signature.parameter.as_ref() {
            CheckedType::Parameter { id, .. } => *id,
            other => panic!("identity takes a type parameter, got {other:?}"),
        };
        let call = program
            .calls
            .iter()
            .find_map(|(_, call)| match &call.target {
                LoweredCallableTarget::DirectFunction {
                    function: target, ..
                } if *target == function => Some(call),
                _ => None,
            })
            .expect("the call site to identity");
        let mut substitutions = call.substitutions.clone();
        let mut replaced = false;
        for entry in &mut substitutions.types {
            if entry.parameter == parameter {
                entry.value_type = CheckedType::U8;
                replaced = true;
            }
        }
        if !replaced {
            substitutions.types.push(CallTypeSubstitution {
                parameter,
                value_type: CheckedType::U8,
            });
        }
        let map = HashMap::from([(parameter, CheckedType::U8)]);
        let function_type = match substitute_type(
            CheckedType::Function(Box::new(template.signature.clone())),
            &map,
        ) {
            CheckedType::Function(function_type) => function_type,
            other => panic!("expected a function signature, got {other:?}"),
        };
        let resolved = program
            .resolve_instance_request(&InstanceResolutionRequest {
                function,
                origin: call.origin.clone(),
                function_type: *function_type,
                substitutions,
                evidence: call.evidence.clone(),
                target: InstanceResolutionTarget::Root,
            })
            .expect("the second instantiation resolves");

        let mut recorder = GraphRecorder::from_parts(program.take_graph());
        let (new_instance, created) =
            recorder.intern_resolved(&program, resolved, LoweredInstanceRequest::EagerTemplate);
        assert!(created, "the second instantiation is a new instance");
        let parts = recorder.into_parts();
        let parts = WorklistBuilder::resume(&program, parts, vec![new_instance]).expect("resume");
        program.install_graph(parts);
        assert_eq!(program.instances.len(), existing + 1);

        assert!(program.materialize_pending_instance_bodies().is_empty());
        assert!(program.validate_instance_bodies().is_empty());

        let after = program
            .instances
            .iter()
            .map(|(id, instance)| {
                (
                    id.index(),
                    format!("{:?}", instance.body.as_ref().expect("body")),
                )
            })
            .collect::<HashMap<_, _>>();
        for (id, snapshot) in before {
            assert_eq!(after.get(&id), Some(&snapshot), "body {id} is untouched");
        }
        let new_body = program
            .instances
            .get(new_instance)
            .and_then(|instance| instance.body.as_ref())
            .expect("the resumed instance has a body");
        assert!(
            new_body.root.is_some(),
            "the resumed instance has a concrete body"
        );
    }

    #[test]
    fn dynamic_callees_keep_independent_arguments_concrete() {
        use std::collections::BTreeSet;
        let (_, mut program) = lower(concat!(
            "def pair: <A, B where Copy A, Copy B> (A, B) -> (A, B) = <A, B where Copy A, Copy B> value => value\n",
            "def forward: <T where Copy T> T -> (T, I32) = <T where Copy T> value => pair (value, 1)\n",
            "let first = forward 42\n",
        ));
        let function = function_id(&program, "forward");
        let call = program
            .calls
            .iter()
            .find_map(|(_, call)| match call.target {
                LoweredCallableTarget::DirectFunction {
                    function: target, ..
                } if target == function => Some(call),
                _ => None,
            })
            .unwrap();
        let runtime = program
            .relevant_parameters(function)
            .type_parameters()
            .collect::<BTreeSet<_>>();
        let resolved = program
            .resolve_instance_request_with_runtime(
                &InstanceResolutionRequest {
                    function,
                    origin: call.origin.clone(),
                    function_type: call.function_type.clone(),
                    substitutions: call.substitutions.clone(),
                    evidence: call.evidence.clone(),
                    target: InstanceResolutionTarget::Root,
                },
                &runtime,
            )
            .unwrap();
        let mut recorder = GraphRecorder::from_parts(program.take_graph());
        let (dynamic, _) =
            recorder.intern_resolved(&program, resolved, LoweredInstanceRequest::EagerTemplate);
        let parts =
            WorklistBuilder::resume(&program, recorder.into_parts(), vec![dynamic]).unwrap();
        program.install_graph(parts);
        let problems = program.materialize_pending_instance_bodies();
        assert!(problems.is_empty(), "{problems:?}");
        let problems = program.validate_instance_bodies();
        assert!(problems.is_empty(), "{problems:?}");
        let problems = program.validate_specialization_graph();
        assert!(problems.is_empty(), "{problems:?}");
        let record = program.instances.get(dynamic).unwrap();
        let pair = program
            .instances
            .get(record.dependencies[0].instance)
            .unwrap();
        let key = program.specializations.instance(pair.ordinal).unwrap();
        assert_eq!(key.runtime().len(), 1);
        assert_eq!(key.substitutions().len(), 1);
        assert!(matches!(
            &key.substitutions()[0],
            crate::specialization::InstanceSubstitution::Type {
                value: crate::specialization::CanonicalType::I32,
                ..
            }
        ));
        assert_eq!(pair.body.as_ref().unwrap().bounds.len(), 2);
    }

    #[test]
    fn dynamic_boundaries_reabstract_function_results() {
        let (text, name) = dynamic_test_module_with_boundary(
            concat!(
                "type Range<T> wrap (current: T, end: T)\n",
                "def range: <T where Copy T> T -> T -> Range<T> = <T where Copy T> start => end => Range (current: start, end: end)\n",
                "def concrete: I32 -> I32 = x => (range x 3).end\n",
                "let result = concrete 42\n",
            ),
            "range",
            Some("concrete"),
        );
        let context = inkwell::context::Context::create();
        let buffer = inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
            text.as_bytes(),
            "dynamic-reabstraction-result",
        );
        let llvm = context.create_module_from_ir(buffer).unwrap();
        let engine = llvm
            .create_jit_execution_engine(inkwell::OptimizationLevel::None)
            .unwrap();
        type Concrete = unsafe extern "C" fn(*const u8, i32) -> i32;
        let concrete = unsafe { engine.get_function::<Concrete>(&name) }.unwrap();
        assert_eq!(unsafe { concrete.call(std::ptr::null(), 42) }, 3);
    }

    #[test]
    fn dynamic_boundaries_reabstract_function_arguments() {
        let (text, name) = dynamic_test_module_with_boundary(
            concat!(
                "def apply: <T where Copy T> (T -> T, T) -> T = <T where Copy T> (f, x) => f x\n",
                "def concrete: I32 -> I32 = x => apply.<I32> ((y => y), x)\n",
                "let result = concrete 41\n",
            ),
            "apply",
            Some("concrete"),
        );
        let context = inkwell::context::Context::create();
        let buffer = inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
            text.as_bytes(),
            "dynamic-reabstraction",
        );
        let llvm = context.create_module_from_ir(buffer).unwrap();
        let engine = llvm
            .create_jit_execution_engine(inkwell::OptimizationLevel::None)
            .unwrap();
        type Concrete = unsafe extern "C" fn(*const u8, i32) -> i32;
        let concrete = unsafe { engine.get_function::<Concrete>(&name) }.unwrap();
        assert_eq!(unsafe { concrete.call(std::ptr::null(), 41) }, 41);
    }

    #[test]
    fn dynamic_closures_capture_runtime_values() {
        let (text, name) = dynamic_test_module(
            concat!(
                "def make: <T where Copy T> T -> (() -> T) = <T where Copy T> value => () => value\n",
                "let result = make 42\n",
            ),
            "make",
        );
        let context = inkwell::context::Context::create();
        let buffer = inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
            text.as_bytes(),
            "dynamic-capture",
        );
        let llvm = context.create_module_from_ir(buffer).unwrap();
        let engine = llvm
            .create_jit_execution_engine(inkwell::OptimizationLevel::None)
            .unwrap();
        #[repr(C)]
        struct Descriptor {
            size: usize,
            stride: usize,
            align: usize,
            flags: u32,
            drop: usize,
            count: u32,
        }
        #[repr(C)]
        struct Closure {
            code: *const u8,
            environment: *const u8,
        }
        type Make = unsafe extern "C" fn(*const u8, *const Descriptor, *mut Closure, *const u8);
        let make = unsafe { engine.get_function::<Make>(&name) }.unwrap();
        let descriptor = Descriptor {
            size: 17,
            stride: 32,
            align: 16,
            flags: 1,
            drop: 0,
            count: 0,
        };
        let input = (0..17).map(|index| (index + 9) as u8).collect::<Vec<_>>();
        let mut closure = Closure {
            code: std::ptr::null(),
            environment: std::ptr::null(),
        };
        unsafe {
            make.call(std::ptr::null(), &descriptor, &mut closure, input.as_ptr());
        }
        assert!(!closure.code.is_null());
        assert!(!closure.environment.is_null());
        type Call = unsafe extern "C" fn(*const u8, *mut u8);
        let call = unsafe { std::mem::transmute::<*const u8, Call>(closure.code) };
        let mut output = [0xff; 17];
        unsafe {
            call(closure.environment, output.as_mut_ptr());
        }
        assert_eq!(output, input[..]);
    }

    #[test]
    fn dynamic_bodies_build_and_call_dynamic_closures() {
        let (text, name) = dynamic_test_module(
            concat!(
                "def id: <U where Copy U> U -> U = <U where Copy U> value => value\n",
                "def apply: <T where Copy T> T -> T = <T where Copy T> value => { let f: T -> T = id; f value }\n",
                "let result = apply 42\n",
            ),
            "apply",
        );
        let context = inkwell::context::Context::create();
        let buffer = inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
            text.as_bytes(),
            "dynamic-dynamic-closure",
        );
        let llvm = context.create_module_from_ir(buffer).unwrap();
        let engine = llvm
            .create_jit_execution_engine(inkwell::OptimizationLevel::None)
            .unwrap();
        #[repr(C)]
        struct Descriptor {
            size: usize,
            stride: usize,
            align: usize,
            flags: u32,
            drop: usize,
            count: u32,
        }
        type Apply = unsafe extern "C" fn(*const u8, *const Descriptor, *mut u8, *const u8);
        let apply = unsafe { engine.get_function::<Apply>(&name) }.unwrap();
        let descriptor = Descriptor {
            size: 17,
            stride: 32,
            align: 16,
            flags: 1,
            drop: 0,
            count: 0,
        };
        let input = (0..17).map(|index| (index + 3) as u8).collect::<Vec<_>>();
        let mut output = [0xff; 17];
        unsafe {
            apply.call(
                std::ptr::null(),
                &descriptor,
                output.as_mut_ptr(),
                input.as_ptr(),
            );
        }
        assert_eq!(output, input[..]);
    }

    #[test]
    fn dynamic_bodies_build_and_call_concrete_closures() {
        let (text, name) = dynamic_test_module(
            concat!(
                "def inc: I32 -> I32 = value => value + 1\n",
                "def apply: <T where Copy T> T -> I32 = <T where Copy T> value => { let f: I32 -> I32 = inc; f 7 }\n",
                "let result = apply 42\n",
            ),
            "apply",
        );
        let context = inkwell::context::Context::create();
        let buffer = inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
            text.as_bytes(),
            "dynamic-concrete-closure",
        );
        let llvm = context.create_module_from_ir(buffer).unwrap();
        let engine = llvm
            .create_jit_execution_engine(inkwell::OptimizationLevel::None)
            .unwrap();
        #[repr(C)]
        struct Descriptor {
            size: usize,
            stride: usize,
            align: usize,
            flags: u32,
            drop: usize,
            count: u32,
        }
        type Apply = unsafe extern "C" fn(*const u8, *const Descriptor, *mut i32, *const u8);
        let apply = unsafe { engine.get_function::<Apply>(&name) }.unwrap();
        let descriptor = Descriptor {
            size: 17,
            stride: 32,
            align: 16,
            flags: 1,
            drop: 0,
            count: 0,
        };
        let value = [42u8; 17];
        let mut result = 0;
        unsafe {
            apply.call(std::ptr::null(), &descriptor, &mut result, value.as_ptr());
        }
        assert_eq!(result, 8);
    }

    #[test]
    fn dynamic_boundaries_call_concrete_closures() {
        let (text, name) = dynamic_test_module_with_boundary(
            concat!(
                "def apply: <T where Copy T> (I32 -> I32, T) -> I32 = <T where Copy T> (f, x) => f 7\n",
                "def concrete: I32 -> I32 = x => apply ((y => y + x), x)\n",
                "let result = concrete 41\n",
            ),
            "apply",
            Some("concrete"),
        );
        let context = inkwell::context::Context::create();
        let buffer = inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
            text.as_bytes(),
            "dynamic-concrete-boundary",
        );
        let llvm = context.create_module_from_ir(buffer).unwrap();
        let engine = llvm
            .create_jit_execution_engine(inkwell::OptimizationLevel::None)
            .unwrap();
        type Concrete = unsafe extern "C" fn(*const u8, i32) -> i32;
        let concrete = unsafe { engine.get_function::<Concrete>(&name) }.unwrap();
        assert_eq!(unsafe { concrete.call(std::ptr::null(), 41) }, 48);
    }

    #[test]
    fn dynamic_descriptor_order_follows_the_declared_scheme() {
        use std::collections::BTreeSet;
        let (_, mut program) = lower(concat!(
            "def swap: <A, B where Copy A, Copy B> (B, A) -> (A, B) = <A, B where Copy A, Copy B> (second, first) => (first, second)\n",
            "def forward: <A, B where Copy A, Copy B> (B, A) -> (A, B) = <A, B where Copy A, Copy B> (second, first) => swap (second, first)\n",
            "let result = forward (1, U8 :: 2)\n",
        ));
        let function = function_id(&program, "forward");
        let scheme = program
            .functions
            .get(function)
            .unwrap()
            .scheme_type_parameters
            .clone();
        assert_eq!(scheme.len(), 2);
        let call = program
            .calls
            .iter()
            .find_map(|(_, call)| match call.target {
                LoweredCallableTarget::DirectFunction {
                    function: target, ..
                } if target == function => Some(call),
                _ => None,
            })
            .unwrap();
        let runtime = program
            .relevant_parameters(function)
            .type_parameters()
            .collect::<BTreeSet<_>>();
        let resolved = program
            .resolve_instance_request_with_runtime(
                &InstanceResolutionRequest {
                    function,
                    origin: call.origin.clone(),
                    function_type: call.function_type.clone(),
                    substitutions: call.substitutions.clone(),
                    evidence: call.evidence.clone(),
                    target: InstanceResolutionTarget::Root,
                },
                &runtime,
            )
            .unwrap();
        let mut recorder = GraphRecorder::from_parts(program.take_graph());
        let (dynamic, _) =
            recorder.intern_resolved(&program, resolved, LoweredInstanceRequest::EagerTemplate);
        let parts =
            WorklistBuilder::resume(&program, recorder.into_parts(), vec![dynamic]).unwrap();
        program.install_graph(parts);
        // Descriptor order is the declared scheme order, not the order the
        // signature happens to mention the parameters in (`B` first here).
        assert_eq!(
            program
                .emission_view()
                .instance_runtime_order(dynamic)
                .unwrap(),
            scheme
        );
    }

    /// Byte zero is a guard; the ABI value starting at byte one is aligned to 32.
    #[repr(C, align(32))]
    struct GuardedBytes<const N: usize> {
        padding: [u8; 31],
        bytes: [u8; N],
    }
    impl<const N: usize> GuardedBytes<N> {
        fn new(bytes: [u8; N]) -> Self {
            Self {
                padding: [0; 31],
                bytes,
            }
        }
    }
    impl<const N: usize> std::ops::Deref for GuardedBytes<N> {
        type Target = [u8; N];
        fn deref(&self) -> &Self::Target {
            &self.bytes
        }
    }
    impl<const N: usize> std::ops::DerefMut for GuardedBytes<N> {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.bytes
        }
    }

    fn dynamic_test_module(source: &str, function_name: &str) -> (String, String) {
        dynamic_test_module_with_boundary(source, function_name, None)
    }

    fn dynamic_test_module_with_boundary(
        source: &str,
        function_name: &str,
        caller_name: Option<&str>,
    ) -> (String, String) {
        dynamic_test_module_with_entry(source, function_name, caller_name, None)
    }

    fn dynamic_test_module_with_entry(
        source: &str,
        function_name: &str,
        caller_name: Option<&str>,
        bound: Option<usize>,
    ) -> (String, String) {
        let (_, mut program) = lower(source);
        let function = function_id(&program, function_name);
        let call = program
            .calls
            .iter()
            .find_map(|(_, call)| match call.target {
                LoweredCallableTarget::DirectFunction {
                    function: target, ..
                } if target == function => Some(call),
                _ => None,
            });
        let (origin, function_type, substitutions, evidence) = match call {
            Some(call) => (
                call.origin.clone(),
                call.function_type.clone(),
                call.substitutions.clone(),
                call.evidence.clone(),
            ),
            None => {
                let template = program.functions.get(function).unwrap();
                (
                    template.origin.clone(),
                    template.signature.clone(),
                    Default::default(),
                    None,
                )
            }
        };
        let runtime = program
            .relevant_parameters(function)
            .type_parameters()
            .collect();
        let resolved = program
            .resolve_instance_request_with_runtime(
                &InstanceResolutionRequest {
                    function,
                    origin,
                    function_type,
                    substitutions,
                    evidence,
                    target: InstanceResolutionTarget::Root,
                },
                &runtime,
            )
            .unwrap();
        let mut recorder = GraphRecorder::from_parts(program.take_graph());
        let (dynamic, _) =
            recorder.intern_resolved(&program, resolved, LoweredInstanceRequest::EagerTemplate);
        let parts =
            WorklistBuilder::resume(&program, recorder.into_parts(), vec![dynamic]).unwrap();
        program.install_graph(parts);
        let diagnostics = program.materialize_instance_bodies();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        // Request and connect this one concrete caller through the production
        // graph. The hidden lowering option will perform this selection for
        // every eligible call; these tests isolate the ABI boundary first.
        let caller = caller_name.map(|name| {
            let template = function_id(&program, name);
            let caller = program.instances.iter().find_map(|(id, instance)| {
                (instance.template == template).then_some(id)
            }).unwrap();
            let instance = program.instances.get_mut(caller).unwrap();
            let body = instance.body.as_mut().unwrap();
            let calls = body.calls.iter().filter_map(|(id, call)| {
                matches!(call.target, LoweredCallableTarget::DirectFunction { function: target, .. } if target == function)
                    .then_some(id)
            }).collect::<Vec<_>>();
            assert!(!calls.is_empty());
            for call in calls {
                let site = super::super::LoweredBindingSite::Call(call);
                let Some(super::super::LoweredBoundTarget::Instance(previous)) = body.bindings.insert(site, super::super::LoweredBoundTarget::Instance(dynamic)) else { panic!("missing direct call binding") };
                for edge in &mut instance.dependencies {
                    if edge.instance == previous && edge.kind == LoweredInstanceDependencyKind::DirectCall {
                        edge.instance = dynamic;
                    }
                }
            }
            caller
        });
        let entry = bound.map(|bound| {
            let record = program.instances.get(dynamic).unwrap();
            let runtime = program
                .emission_view()
                .instance_runtime_order(dynamic)
                .unwrap()
                .to_vec();
            let origin = record.origin.clone();
            let key = ArtifactRequestKey::DescriptorBoundEntry(
                crate::specialization::DescriptorBoundEntryKey {
                    instance: record.ordinal,
                    bound,
                    offset: 0,
                },
            );
            let plan =
                LoweredArtifactPlan::DescriptorBoundEntry(super::super::DescriptorBoundEntryPlan {
                    bound,
                    dictionary_prefix: runtime.len(),
                    dictionary_count: super::super::trait_dictionaries::entry_dictionary_partition(
                        &program, dynamic, bound,
                    )
                    .unwrap()
                    .0,
                    bound_dictionaries:
                        super::super::trait_dictionaries::entry_dictionary_partition(
                            &program, dynamic, bound,
                        )
                        .unwrap()
                        .1,
                    environment_offset: 0,
                    instance: dynamic,
                    runtime,
                    function_type: record.body.as_ref().unwrap().signature.clone(),
                });
            let mut recorder = GraphRecorder::from_parts(program.take_graph());
            let (entry, _) = recorder.request_artifact(
                key,
                Some(plan),
                &origin,
                TraversalOwner::Instance(dynamic),
                LoweredArtifactDependencyKind::DescriptorBoundEntry,
            );
            program.install_graph(recorder.into_parts());
            entry
        });
        program.record_reabstractions();
        let diagnostics =
            program.close_artifact_catalog(&super::super::artifact_closure::ProductionHooks);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        program.assign_initializer_names();
        let diagnostics = program.validate_specialization_graph();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let diagnostics =
            program.validate_artifact_closure(&super::super::artifact_closure::ProductionHooks);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let diagnostics = program.validate_closed_catalog();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        if let Some(entry) = entry {
            let artifact = LoweredArtifactRequestId::from_index(entry.index());
            let Some(LoweredArtifactPlan::DescriptorBoundEntry(plan)) =
                &mut program.artifacts.get_mut(artifact).unwrap().plan
            else {
                unreachable!()
            };
            plan.dictionary_count += 1;
            let diagnostics = program.validate_closed_catalog();
            assert!(
                diagnostics.iter().any(|error| error.message
                    == "bound entry dictionary partition disagrees with its instance"),
                "{diagnostics:?}"
            );
            let Some(LoweredArtifactPlan::DescriptorBoundEntry(plan)) =
                &mut program.artifacts.get_mut(artifact).unwrap().plan
            else {
                unreachable!()
            };
            plan.dictionary_count -= 1;
        }
        let name = program
            .instances
            .get(caller.unwrap_or(dynamic))
            .unwrap()
            .name
            .clone();
        let name = entry
            .map(|entry| {
                program
                    .artifacts
                    .get(LoweredArtifactRequestId::from_index(entry.index()))
                    .unwrap()
                    .name
                    .clone()
            })
            .unwrap_or(name);
        let context = inkwell::context::Context::create();
        let text = crate::CodeGenerator::new(&context)
            .compile_module(&super::super::LoweredModule { program })
            .unwrap();
        (text, name)
    }

    #[test]
    fn partially_bound_entries_forward_caller_descriptors_in_order() {
        let (text, name) = dynamic_test_module_with_entry(
            "def second: <A, B where Sized A, Sized B> (move A, move B) -> B = <A, B where Sized A, Sized B> (move a, move b) => b\nlet value = second (U8 :: 1, 42)\n",
            "second",
            None,
            Some(1),
        );
        let context = inkwell::context::Context::create();
        let buffer = inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
            text.as_bytes(),
            "partial-entry",
        );
        let llvm = context.create_module_from_ir(buffer).unwrap();
        llvm.verify().unwrap();
        let engine = llvm
            .create_jit_execution_engine(inkwell::OptimizationLevel::None)
            .unwrap();
        #[repr(C)]
        struct Descriptor {
            size: usize,
            stride: usize,
            align: usize,
            flags: u32,
            drop: usize,
            count: u32,
        }
        let first = Descriptor {
            size: 1,
            stride: 1,
            align: 1,
            flags: 1,
            drop: 0,
            count: 0,
        };
        let second = Descriptor {
            size: 4,
            stride: 4,
            align: 4,
            flags: 1,
            drop: 0,
            count: 0,
        };
        let environment = [&first as *const Descriptor];
        type Entry = unsafe extern "C" fn(
            *const *const Descriptor,
            *const Descriptor,
            *mut i32,
            *mut u8,
            *mut i32,
        );
        let entry = unsafe { engine.get_function::<Entry>(&name) }.unwrap();
        let mut a = 1u8;
        let mut b = 42i32;
        let mut result = 0;
        unsafe {
            entry.call(environment.as_ptr(), &second, &mut result, &mut a, &mut b);
        }
        assert_eq!(result, 42);
    }

    #[test]
    fn partially_bound_entries_forward_lexical_and_own_dictionaries_in_order() {
        use inkwell::values::AnyValue;
        let (text, name) = dynamic_test_module_with_entry(
            concat!(
                "trait EntryProbe T {}\n",
                "impl EntryProbe U8 {}\n",
                "impl EntryProbe I32 {}\n",
                "def enclosing: <A where Sized A, EntryProbe A> move A -> I32 = <A where Sized A, EntryProbe A> move value => {\n",
                "  def dictionary_entry_value: <B where Sized B, EntryProbe B> (move A, move B) -> B = <B where Sized B, EntryProbe B> (move a, move b) => b\n",
                "  dictionary_entry_value (value, 42)\n",
                "}\n",
                "let value = enclosing (U8 :: 1)\n",
            ),
            "dictionary_entry_value",
            None,
            Some(1),
        );
        let context = inkwell::context::Context::create();
        let buffer = inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
            text.as_bytes(),
            "dictionary-bound-entry",
        );
        let llvm = context.create_module_from_ir(buffer).unwrap();
        llvm.verify().unwrap();
        let entry_ir = llvm
            .get_function(&name)
            .unwrap()
            .print_to_string()
            .to_string();
        assert!(entry_ir.contains("entry.dictionary"), "{entry_ir}");
        assert!(
            entry_ir.lines().any(|line| line.contains("call void")
                && line.contains("ptr %2, ptr %3, ptr %4, ptr %5")),
            "{entry_ir}"
        );
        let engine = llvm
            .create_jit_execution_engine(inkwell::OptimizationLevel::None)
            .unwrap();
        #[repr(C)]
        struct Descriptor {
            size: usize,
            stride: usize,
            align: usize,
            flags: u32,
            drop: usize,
            count: u32,
        }
        let first = Descriptor {
            size: 1,
            stride: 1,
            align: 1,
            flags: 1,
            drop: 0,
            count: 0,
        };
        let second = Descriptor {
            size: 4,
            stride: 4,
            align: 4,
            flags: 1,
            drop: 0,
            count: 0,
        };
        let lexical_dictionary = [11usize];
        let own_dictionary = [29usize];
        // Reserve both descriptor slots, then the dictionary prefix. The own
        // descriptor and dictionary are supplied by the entry's caller.
        let environment = [
            &first as *const Descriptor as usize,
            0,
            lexical_dictionary.as_ptr() as usize,
            0,
        ];
        type Entry = unsafe extern "C" fn(
            *const usize,
            *const Descriptor,
            *const usize,
            *mut i32,
            *mut u8,
            *mut i32,
        );
        let entry = unsafe { engine.get_function::<Entry>(&name).unwrap() };
        let mut a = [1u8, 0, 0, 0];
        let mut b = 42i32;
        let mut result = -1;
        unsafe {
            entry.call(
                environment.as_ptr(),
                &second,
                own_dictionary.as_ptr(),
                &mut result,
                a.as_mut_ptr(),
                &mut b,
            );
        }
        assert_eq!(result, 42);
    }

    #[test]
    fn dynamic_shared_values_preserve_payload_and_own_their_descriptor() {
        let (text, name) = dynamic_test_module(
            "use std.shared.Shared\ndef make: <T where Sized T> move T -> Shared<T> = <T where Sized T> move value => Shared value\nlet reference = make 42\n",
            "make",
        );
        let context = inkwell::context::Context::create();
        let buffer = inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
            text.as_bytes(),
            "dynamic-shared",
        );
        let llvm = context.create_module_from_ir(buffer).unwrap();
        let engine = llvm
            .create_jit_execution_engine(inkwell::OptimizationLevel::None)
            .unwrap();
        // Direct JIT entry bypasses the program's library initialization.
        let initialize =
            unsafe { engine.get_function::<unsafe extern "C" fn() -> i32>("main") }.unwrap();
        unsafe {
            initialize.call();
        }
        #[repr(C)]
        struct Descriptor {
            size: usize,
            stride: usize,
            align: usize,
            flags: u32,
            drop: usize,
            count: u32,
        }
        #[repr(C)]
        struct Header {
            next: *mut u8,
            size: usize,
            flags: usize,
            finalizer: Option<unsafe extern "C" fn(*mut u8, *mut u8)>,
            previous: *mut u8,
            context: *mut u8,
        }
        static DROPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        unsafe extern "C" fn drop_payload(_: *const Descriptor, _: *mut u8) {
            DROPS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        type Make = unsafe extern "C" fn(*const u8, *const Descriptor, *mut *mut u8, *const u8);
        let make = unsafe { engine.get_function::<Make>(&name) }.unwrap();
        let alignment = std::mem::align_of::<usize>();
        for size in [0_usize, 1, 3, 17] {
            let mut descriptor = Descriptor {
                size,
                stride: size.div_ceil(alignment) * alignment,
                align: alignment,
                flags: 0,
                drop: drop_payload as *const () as usize,
                count: 0,
            };
            let input = vec![42_u8; size];
            let mut payload = std::ptr::null_mut();
            let before = DROPS.load(std::sync::atomic::Ordering::SeqCst);
            unsafe {
                make.call(std::ptr::null(), &descriptor, &mut payload, input.as_ptr());
            }
            assert!(!payload.is_null());
            assert_eq!(payload as usize % alignment, 0);
            assert_eq!(unsafe { std::slice::from_raw_parts(payload, size) }, input);
            // Descriptor-bound finalizers own their captured descriptors. The
            // payload itself has exactly the library value's representation.
            descriptor.flags = 1;
            descriptor.drop = 0;
            std::hint::black_box(&descriptor);
            let header = unsafe { &*payload.sub(std::mem::size_of::<Header>()).cast::<Header>() };
            assert!(!header.context.is_null());
            unsafe {
                header.finalizer.expect("library registered its finalizer")(
                    payload,
                    header.context,
                );
            }
            assert_eq!(DROPS.load(std::sync::atomic::Ordering::SeqCst), before + 1);
        }
    }

    #[test]
    fn dynamic_gc_payload_descriptor_words_are_aligned() {
        #[repr(C)]
        struct Descriptor {
            size: usize,
            stride: usize,
            align: usize,
            flags: u32,
            drop: usize,
            count: u32,
        }
        #[repr(C)]
        struct Closure {
            code: *const u8,
            environment: *const u8,
        }
        let word = std::mem::size_of::<usize>();
        // The frozen-buffer branch exercises dynamic construction of the
        // library `Buffer` wrapper; that dynamic wrapper path is separate from
        // the GC payload alignment contract this test owns.
        for captured in [true] {
            let source = if captured {
                "def make: <T where Copy T> T -> (() ->{state.read} T) = <T where Copy T> value => { let mut held = value; () => held }\nlet result = make 42\n"
            } else {
                "use std.buffer.Buffer\nuse std.shared_buffer.SharedBuffer\ndef make: <T where Copy T> USize -> SharedBuffer<T> = <T where Copy T> capacity => { let mut buffer: Buffer<T> = Buffer.with_capacity.<T> capacity; Buffer.into_shared_buffer buffer }\nlet result: SharedBuffer<I32> = make 3\n"
            };
            let (text, name) = dynamic_test_module(source, "make");
            let context = inkwell::context::Context::create();
            let buffer = inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
                text.as_bytes(),
                "aligned-gc-payloads",
            );
            let llvm = context.create_module_from_ir(buffer).unwrap();
            let engine = llvm
                .create_jit_execution_engine(inkwell::OptimizationLevel::None)
                .unwrap();
            // The test calls the generated function directly instead of
            // entering through `main`, so run the module initializers that
            // would normally establish library binding states first.
            for line in text.lines() {
                let Some(rest) = line.strip_prefix("define internal void @__staple_init_") else {
                    continue;
                };
                let Some((init, _)) = rest.split_once("()") else {
                    continue;
                };
                let init = format!("__staple_init_{init}");
                let init = unsafe { engine.get_function::<unsafe extern "C" fn()>(&init) }.unwrap();
                unsafe { init.call() };
            }
            type Make = unsafe extern "C" fn(*const u8, *const Descriptor, *mut u8, *const u8);
            type End = unsafe extern "C" fn(*const u8) -> usize;
            let make = unsafe { engine.get_function::<Make>(&name) }.unwrap();
            let end = unsafe { engine.get_function::<End>("__staple_gc_payload_end") }.unwrap();
            for (size, align) in [
                (0usize, 1usize),
                (1, 1),
                (3, 1),
                (word, word),
                (2 * word, word),
            ] {
                let descriptor = Descriptor {
                    size,
                    stride: size.div_ceil(align) * align,
                    align,
                    flags: 1,
                    drop: 0,
                    count: 0,
                };
                for capacity in [0usize, 1, 3] {
                    let mut closure = Closure {
                        code: std::ptr::null(),
                        environment: std::ptr::null(),
                    };
                    let input = [42u8; 32];
                    let allocation: *const u8;
                    unsafe {
                        if captured {
                            make.call(
                                std::ptr::null(),
                                &descriptor,
                                (&mut closure as *mut Closure).cast(),
                                input.as_ptr(),
                            );
                            // One runtime descriptor and one capture descriptor precede the shared-cell pointer.
                            allocation =
                                closure.environment.add(2 * word).cast::<*const u8>().read();
                        } else {
                            // A frozen buffer returns its header pointer, which is the
                            // start of the allocation.
                            let mut shared = 0usize;
                            make.call(
                                std::ptr::null(),
                                &descriptor,
                                (&mut shared as *mut usize).cast(),
                                (&capacity as *const usize).cast(),
                            );
                            allocation = shared as *const u8;
                        }
                    }
                    assert!(!allocation.is_null());
                    assert_eq!(allocation as usize % word, 0);
                    let descriptor_address = unsafe { end.call(allocation) } - word;
                    assert_eq!(descriptor_address % word, 0);
                    let stored = unsafe { (descriptor_address as *const *const Descriptor).read() };
                    assert!(!stored.is_null());
                    assert_ne!(
                        stored, &descriptor as *const Descriptor,
                        "GC payloads must own their descriptors"
                    );
                    assert_eq!(unsafe { (*stored).size }, size);
                    if captured {
                        assert_eq!(
                            descriptor_address - allocation as usize,
                            (size + 1).div_ceil(word) * word
                        );
                    } else {
                        // Freezing copies the (empty) initialized prefix, so the
                        // payload holds no elements whatever the capacity was.
                        let header = (2 * word).div_ceil(align) * align;
                        assert_eq!((allocation as usize + header) % align, 0);
                        assert_eq!(
                            descriptor_address - allocation as usize,
                            header.div_ceil(word) * word
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn dynamic_boundaries_accept_concrete_callers() {
        for source in [
            concat!(
                "def identity: <T where Copy T> T -> T = <T where Copy T> value => value\n",
                "def concrete: I32 -> I32 = value => identity value\n",
                "let result = concrete 42\n",
            ),
            concat!(
                "def identity: <T where Copy T> T -> T = <T where Copy T> value => value\n",
                "def first: <A, B where Copy A, Copy B> (A, B) -> A = <A, B where Copy A, Copy B> (first, second) => first\n",
                "def concrete: I32 -> I32 = value => { let held = identity (value, 7); first held }\n",
                "let result = concrete 42\n",
            ),
            concat!(
                "def identity: <T> move T -> T = <T> move value => value\n",
                "def concrete: I32 -> I32 = value => identity value\n",
                "let result = concrete 42\n",
            ),
            concat!(
                "def identity: <A, B where Copy A, Copy B> (A, B) -> A = <A, B where Copy A, Copy B> (first, second) => first\n",
                "def concrete: I32 -> I32 = value => identity (value, U8 :: 7)\n",
                "let result = concrete 42\n",
            ),
        ] {
            let (text, name) =
                dynamic_test_module_with_boundary(source, "identity", Some("concrete"));
            let context = inkwell::context::Context::create();
            let buffer = inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
                text.as_bytes(),
                "concrete-dynamic-boundary",
            );
            let llvm = context.create_module_from_ir(buffer).unwrap();
            let engine = llvm
                .create_jit_execution_engine(inkwell::OptimizationLevel::None)
                .unwrap();
            type Concrete = unsafe extern "C" fn(*const u8, i32) -> i32;
            let concrete = unsafe { engine.get_function::<Concrete>(&name) }.unwrap();
            assert_eq!(
                unsafe { concrete.call(std::ptr::null(), 0x12345678) },
                0x12345678
            );
        }
    }

    #[test]
    fn dynamic_products_preserve_aligned_layout_through_calls() {
        let (text, name) = dynamic_test_module(
            concat!(
                "def pair: <A, B where Copy A, Copy B> (A, B) -> (A, B) = <A, B where Copy A, Copy B> value => value\n",
                "def forward: <T where Copy T> T -> (T, I32) = <T where Copy T> value => pair (value, 1)\n",
                "let first = forward 42\n",
            ),
            "forward",
        );
        let context = inkwell::context::Context::create();
        let buffer = inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
            text.as_bytes(),
            "dynamic-products",
        );
        let llvm = context.create_module_from_ir(buffer).unwrap();
        let engine = llvm
            .create_jit_execution_engine(inkwell::OptimizationLevel::None)
            .unwrap();
        #[repr(C)]
        struct Descriptor {
            size: usize,
            stride: usize,
            align: usize,
            flags: u32,
            drop: usize,
            count: u32,
        }
        type Forward = unsafe extern "C" fn(*const u8, *const Descriptor, *mut u8, *const u8);
        let forward = unsafe { engine.get_function::<Forward>(&name) }.unwrap();
        for size in [0_usize, 1, 3, 8, 17, 33] {
            for align in [1, 4, 8, 16, 32] {
                let descriptor = Descriptor {
                    size,
                    stride: size.div_ceil(align) * align,
                    align,
                    flags: 1,
                    drop: 0,
                    count: 0,
                };
                let input =
                    GuardedBytes::new(std::array::from_fn::<_, 128, _>(|index| index as u8));
                let mut output = GuardedBytes::new([0xff; 128]);
                unsafe {
                    forward.call(
                        std::ptr::null(),
                        &descriptor,
                        output.as_mut_ptr().add(1),
                        input.as_ptr().add(1),
                    );
                }
                assert_eq!(&output[1..1 + size], &input[1..1 + size]);
                let offset = size.div_ceil(4) * 4;
                let total = (offset + 4).div_ceil(align.max(4)) * align.max(4);
                assert_eq!(&output[1 + offset..5 + offset], &1_i32.to_ne_bytes());
                assert_eq!(output[0], 0xff);
                assert!(output[1 + total..].iter().all(|byte| *byte == 0xff));
            }
        }
    }

    #[test]
    fn dynamic_repeated_products_align_components() {
        for count in [0_usize, 1, 3] {
            let source = format!(
                "def repeat: <T where Copy T> T -> (T ^ {count}) = <T where Copy T> value => (value ^ {count})\nlet result = repeat 42\n"
            );
            let (text, name) = dynamic_test_module(&source, "repeat");
            let context = inkwell::context::Context::create();
            let buffer = inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
                text.as_bytes(),
                "dynamic-repetition",
            );
            let llvm = context.create_module_from_ir(buffer).unwrap();
            let engine = llvm
                .create_jit_execution_engine(inkwell::OptimizationLevel::None)
                .unwrap();
            #[repr(C)]
            struct Descriptor {
                size: usize,
                stride: usize,
                align: usize,
                flags: u32,
                drop: usize,
                count: u32,
            }
            type Repeat = unsafe extern "C" fn(*const u8, *const Descriptor, *mut u8, *const u8);
            let repeat = unsafe { engine.get_function::<Repeat>(&name) }.unwrap();
            for size in [0_usize, 1, 3, 17] {
                let descriptor = Descriptor {
                    size,
                    stride: size.div_ceil(16) * 16,
                    align: 16,
                    flags: 1,
                    drop: 0,
                    count: 0,
                };
                let input = (0..size)
                    .map(|index| (index + 21) as u8)
                    .collect::<Vec<_>>();
                let mut output = GuardedBytes::new([0xff; 128]);
                unsafe {
                    repeat.call(
                        std::ptr::null(),
                        &descriptor,
                        output.as_mut_ptr().add(1),
                        input.as_ptr(),
                    );
                }
                for index in 0..count {
                    let offset = index * size.div_ceil(16) * 16;
                    assert_eq!(&output[1 + offset..1 + offset + size], &input);
                }
                assert_eq!(output[0], 0xff);
                assert!(
                    output[1 + count * size.div_ceil(16) * 16..]
                        .iter()
                        .all(|byte| *byte == 0xff)
                );
            }
        }
    }

    #[test]
    fn dynamic_product_cleanup_matches_concrete_reverse_field_order() {
        let (text, name) = dynamic_test_module(
            concat!(
                "def consume: <A, B where Sized A, Sized B> move (A, B) -> I32 = <A, B where Sized A, Sized B> move value => { let held = value; 7 }\n",
                "let result = consume (1, U8 :: 2)\n",
            ),
            "consume",
        );
        let context = inkwell::context::Context::create();
        let buffer = inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
            text.as_bytes(),
            "dynamic-product-drop-order",
        );
        let llvm = context.create_module_from_ir(buffer).unwrap();
        let engine = llvm
            .create_jit_execution_engine(inkwell::OptimizationLevel::None)
            .unwrap();
        #[repr(C)]
        struct Descriptor {
            size: usize,
            stride: usize,
            align: usize,
            flags: u32,
            drop: usize,
            count: u32,
        }
        static DROPS: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
        unsafe extern "C" fn drop_value(_: *const Descriptor, value: *mut u8) {
            DROPS.lock().unwrap().push(unsafe { *value });
        }
        type Consume = unsafe extern "C" fn(
            *const u8,
            *const Descriptor,
            *const Descriptor,
            *mut i32,
            *mut u8,
            *mut u8,
        );
        let consume = unsafe { engine.get_function::<Consume>(&name) }.unwrap();
        let first_descriptor = Descriptor {
            size: 3,
            stride: 4,
            align: 4,
            flags: 0,
            drop: drop_value as *const () as usize,
            count: 0,
        };
        let second_descriptor = Descriptor {
            size: 17,
            stride: 32,
            align: 16,
            flags: 0,
            drop: drop_value as *const () as usize,
            count: 0,
        };
        let mut first = [21; 3];
        let mut second = [42; 17];
        let mut result = 0;
        unsafe {
            consume.call(
                std::ptr::null(),
                &first_descriptor,
                &second_descriptor,
                &mut result,
                first.as_mut_ptr(),
                second.as_mut_ptr(),
            );
        }
        assert_eq!(result, 7);
        assert_eq!(*DROPS.lock().unwrap(), vec![42, 21]);
    }

    #[test]
    fn dynamic_flattened_parameters_use_their_own_descriptors() {
        let (text, name) = dynamic_test_module(
            concat!(
                "def swap: <A, B where Copy A, Copy B> (A, B) -> (B, A) = <A, B where Copy A, Copy B> (a, b) => (b, a)\n",
                "let result = swap (1, U8 :: 2)\n",
            ),
            "swap",
        );
        let context = inkwell::context::Context::create();
        let buffer = inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
            text.as_bytes(),
            "dynamic-flat-parameters",
        );
        let llvm = context.create_module_from_ir(buffer).unwrap();
        let engine = llvm
            .create_jit_execution_engine(inkwell::OptimizationLevel::None)
            .unwrap();
        #[repr(C)]
        struct Descriptor {
            size: usize,
            stride: usize,
            align: usize,
            flags: u32,
            drop: usize,
            count: u32,
        }
        type Swap = unsafe extern "C" fn(
            *const u8,
            *const Descriptor,
            *const Descriptor,
            *mut u8,
            *const u8,
            *const u8,
        );
        let swap = unsafe { engine.get_function::<Swap>(&name) }.unwrap();
        let a = Descriptor {
            size: 3,
            stride: 4,
            align: 4,
            flags: 1,
            drop: 0,
            count: 0,
        };
        let b = Descriptor {
            size: 17,
            stride: 32,
            align: 16,
            flags: 1,
            drop: 0,
            count: 0,
        };
        let first = [21; 3];
        let second = [42; 17];
        let mut output = GuardedBytes::new([0xff; 34]);
        unsafe {
            swap.call(
                std::ptr::null(),
                &a,
                &b,
                output.as_mut_ptr().add(1),
                first.as_ptr(),
                second.as_ptr(),
            );
        }
        assert_eq!(&output[1..18], &second);
        assert_eq!(&output[21..24], &first);
        assert_eq!(output[0], 0xff);
        assert_eq!(output[33], 0xff);
    }

    #[test]
    fn dynamic_sum_injection_preserves_payload_layout() {
        let (text, name) = dynamic_test_module(
            concat!(
                "def inject: <T where Sized T> move T -> T | I32 = <T where Sized T> move value => value\n",
                "let result = inject (U8 :: 42)\n",
            ),
            "inject",
        );
        let context = inkwell::context::Context::create();
        let buffer = inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
            text.as_bytes(),
            "dynamic-sum-injection",
        );
        let llvm = context.create_module_from_ir(buffer).unwrap();
        let engine = llvm
            .create_jit_execution_engine(inkwell::OptimizationLevel::None)
            .unwrap();
        #[repr(C)]
        struct Descriptor {
            size: usize,
            stride: usize,
            align: usize,
            flags: u32,
            drop: usize,
            count: u32,
        }
        type Inject = unsafe extern "C" fn(*const u8, *const Descriptor, *mut u8, *mut u8);
        let inject = unsafe { engine.get_function::<Inject>(&name) }.unwrap();
        for (size, align) in [(1_usize, 1_usize), (3, 1), (8, 4), (17, 16), (24, 8)] {
            let stride = size.div_ceil(align) * align;
            let descriptor = Descriptor {
                size,
                stride,
                align,
                flags: 1,
                drop: 0,
                count: 0,
            };
            // Canonical alternative order is I32, T; the first wins alignment ties.
            let (carrier_size, carrier_stride, carrier_align) = if align > 4 {
                (size, stride, align)
            } else {
                (4, 4, 4)
            };
            let offset = 4_usize.div_ceil(carrier_align) * carrier_align;
            let payload_size = size.max(4).div_ceil(carrier_size) * carrier_stride;
            let total = (offset + payload_size).div_ceil(carrier_align) * carrier_align;
            let mut input = [42; 64];
            let mut output = GuardedBytes::new([0xff; 128]);
            unsafe {
                inject.call(
                    std::ptr::null(),
                    &descriptor,
                    output.as_mut_ptr().add(1),
                    input.as_mut_ptr(),
                );
            }
            assert_eq!(&output[1..5], &1_i32.to_ne_bytes());
            assert_eq!(&output[1 + offset..1 + offset + size], &input[..size]);
            assert!(output[5..1 + offset].iter().all(|byte| *byte == 0));
            assert!(
                output[1 + offset + size..1 + total]
                    .iter()
                    .all(|byte| *byte == 0)
            );
            assert_eq!(output[0], 0xff);
            assert!(output[1 + total..].iter().all(|byte| *byte == 0xff));
        }
    }

    #[test]
    fn dynamic_sum_widening_remaps_only_the_active_payload() {
        let (text, name) = dynamic_test_module(
            concat!(
                "def widen: <T where Sized T> move (T | I32) -> T | I32 | F64 = <T where Sized T> move value => value\n",
                "let input: U8 | I32 = U8 :: 42\n",
                "let result = widen input\n",
            ),
            "widen",
        );
        let context = inkwell::context::Context::create();
        let buffer = inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
            text.as_bytes(),
            "dynamic-sum-widening",
        );
        let llvm = context.create_module_from_ir(buffer).unwrap();
        let engine = llvm
            .create_jit_execution_engine(inkwell::OptimizationLevel::None)
            .unwrap();
        #[repr(C)]
        struct Descriptor {
            size: usize,
            stride: usize,
            align: usize,
            flags: u32,
            drop: usize,
            count: u32,
        }
        type Widen = unsafe extern "C" fn(*const u8, *const Descriptor, *mut u8, *mut u8);
        let widen = unsafe { engine.get_function::<Widen>(&name) }.unwrap();
        let descriptor = Descriptor {
            size: 17,
            stride: 32,
            align: 16,
            flags: 1,
            drop: 0,
            count: 0,
        };
        for (source_tag, target_tag, payload_size) in [(0_i32, 1_i32, 4), (1, 2, 17)] {
            let mut input = GuardedBytes::new([0; 49]);
            input[1..5].copy_from_slice(&source_tag.to_ne_bytes());
            input[17..17 + payload_size].fill(42);
            let mut output = GuardedBytes::new([0xff; 50]);
            unsafe {
                widen.call(
                    std::ptr::null(),
                    &descriptor,
                    output.as_mut_ptr().add(1),
                    input.as_mut_ptr().add(1),
                );
            }
            assert_eq!(&output[1..5], &target_tag.to_ne_bytes());
            assert_eq!(
                &output[17..17 + payload_size],
                &input[17..17 + payload_size]
            );
            assert!(output[5..17].iter().all(|byte| *byte == 0));
            assert!(output[17 + payload_size..49].iter().all(|byte| *byte == 0));
            assert_eq!(output[0], 0xff);
            assert_eq!(output[49], 0xff);
        }
    }

    #[test]
    fn dynamic_moved_values_transfer_without_cleanup() {
        let (text, name) = dynamic_test_module(
            concat!(
                "def identity: <T> move T -> T = <T> move value => value\n",
                "def forward: <T> move T -> T = <T> move value => { let held = identity value; held }\n",
                "let first = forward 42\n",
            ),
            "forward",
        );
        let context = inkwell::context::Context::create();
        let buffer = inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
            text.as_bytes(),
            "dynamic-move",
        );
        let llvm = context.create_module_from_ir(buffer).unwrap();
        let engine = llvm
            .create_jit_execution_engine(inkwell::OptimizationLevel::None)
            .unwrap();
        #[repr(C)]
        struct Descriptor {
            size: usize,
            stride: usize,
            align: usize,
            flags: u32,
            drop: usize,
            count: u32,
        }
        static DROPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        unsafe extern "C" fn drop_value(_: *const Descriptor, _: *mut u8) {
            DROPS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        type Forward = unsafe extern "C" fn(*const u8, *const Descriptor, *mut u8, *mut u8);
        let forward = unsafe { engine.get_function::<Forward>(&name) }.unwrap();
        let descriptor = Descriptor {
            size: 17,
            stride: 32,
            align: 16,
            flags: 0,
            drop: drop_value as *const () as usize,
            count: 0,
        };
        let mut input = [42; 17];
        let mut output = [0; 17];
        unsafe {
            forward.call(
                std::ptr::null(),
                &descriptor,
                output.as_mut_ptr(),
                input.as_mut_ptr(),
            );
        }
        assert_eq!(output, input);
        assert_eq!(
            DROPS.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "both the caller and callee transferred their owned value"
        );
    }

    #[test]
    fn dynamic_mutable_locals_iterate_and_assign() {
        let (text, name) = dynamic_test_module(
            concat!(
                "def sum_to: <T where Copy T> T -> I32 = <T where Copy T> value => {\n",
                "    let mut total: I32 = 0\n",
                "    let mut index: I32 = 0\n",
                "    loop {\n",
                "        if (index > 4) { break total }\n",
                "        total = total + index\n",
                "        index = index + 1\n",
                "        continue\n",
                "    }\n",
                "}\n",
                "let result = sum_to 42\n",
            ),
            "sum_to",
        );
        let context = inkwell::context::Context::create();
        let buffer = inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
            text.as_bytes(),
            "dynamic-mutation",
        );
        let llvm = context.create_module_from_ir(buffer).unwrap();
        let engine = llvm
            .create_jit_execution_engine(inkwell::OptimizationLevel::None)
            .unwrap();
        #[repr(C)]
        struct Descriptor {
            size: usize,
            stride: usize,
            align: usize,
            flags: u32,
            drop: usize,
            count: u32,
        }
        type SumTo = unsafe extern "C" fn(*const u8, *const Descriptor, *mut i32, *const u8);
        let sum_to = unsafe { engine.get_function::<SumTo>(&name) }.unwrap();
        let descriptor = Descriptor {
            size: 17,
            stride: 32,
            align: 16,
            flags: 1,
            drop: 0,
            count: 0,
        };
        let value = [42u8; 17];
        let mut result = 0;
        unsafe {
            sum_to.call(std::ptr::null(), &descriptor, &mut result, value.as_ptr());
        }
        assert_eq!(result, 10);
    }

    #[test]
    fn dynamic_loops_return_break_values() {
        let (text, name) = dynamic_test_module(
            concat!(
                "def first: <T where Copy T> T -> I32 = <T where Copy T> value => loop { break 7 }\n",
                "let result = first 42\n",
            ),
            "first",
        );
        let context = inkwell::context::Context::create();
        let buffer = inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
            text.as_bytes(),
            "dynamic-loop",
        );
        let llvm = context.create_module_from_ir(buffer).unwrap();
        let engine = llvm
            .create_jit_execution_engine(inkwell::OptimizationLevel::None)
            .unwrap();
        #[repr(C)]
        struct Descriptor {
            size: usize,
            stride: usize,
            align: usize,
            flags: u32,
            drop: usize,
            count: u32,
        }
        type First = unsafe extern "C" fn(*const u8, *const Descriptor, *mut i32, *const u8);
        let first = unsafe { engine.get_function::<First>(&name) }.unwrap();
        let descriptor = Descriptor {
            size: 17,
            stride: 32,
            align: 16,
            flags: 1,
            drop: 0,
            count: 0,
        };
        let value = [42u8; 17];
        let mut result = 0;
        unsafe {
            first.call(std::ptr::null(), &descriptor, &mut result, value.as_ptr());
        }
        assert_eq!(result, 7);
    }

    #[test]
    fn dynamic_slice_access_reads_runtime_strides() {
        let (text, name) = dynamic_test_module(
            concat!(
                "use std.shared.(Shared)\n",
                "use std.shared_buffer.SharedBuffer\n",
                "def head: <T where Copy T> Shared<SharedBuffer<T>> -> T = <T where Copy T> values => values.0\n",
                "def unused: Shared<SharedBuffer<I32>> -> I32 = values => head values\n",
                "let result = 0\n",
            ),
            "head",
        );
        let context = inkwell::context::Context::create();
        let buffer = inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
            text.as_bytes(),
            "dynamic-slice",
        );
        let llvm = context.create_module_from_ir(buffer).unwrap();
        let engine = llvm
            .create_jit_execution_engine(inkwell::OptimizationLevel::None)
            .unwrap();
        #[repr(C)]
        struct Descriptor {
            size: usize,
            stride: usize,
            align: usize,
            flags: u32,
            drop: usize,
            count: u32,
        }
        type Head = unsafe extern "C" fn(*const u8, *const Descriptor, *mut i32, *const u8);
        let head = unsafe { engine.get_function::<Head>(&name) }.unwrap();
        let descriptor = Descriptor {
            size: 4,
            stride: 4,
            align: 4,
            flags: 1,
            drop: 0,
            count: 0,
        };
        // A SharedBuffer is a pointer to a `{length, capacity, data...}` header.
        #[repr(C)]
        struct Header {
            length: usize,
            capacity: usize,
            data: i32,
        }
        let header = Header {
            length: 1,
            capacity: 1,
            data: 42,
        };
        let buffer: *const Header = &header;
        let payload: *const *const Header = &buffer;
        let storage: *const *const *const Header = &payload;
        let mut result = 0;
        unsafe {
            head.call(
                std::ptr::null(),
                &descriptor,
                &mut result,
                storage as *const u8,
            );
        }
        assert_eq!(result, 42);
    }

    #[test]
    fn dynamic_literals_build_strings_and_c_strings() {
        let (text, name) = dynamic_test_module(
            concat!(
                "use std.cinterop.(CString, c_string)\n",
                "def label: <T where Copy T> T -> I32 = <T where Copy T> value => {\n",
                "    let text = \"hello\"\n",
                "    let owned = c_string \"world\"\n",
                "    7\n",
                "}\n",
                "let result = label 42\n",
            ),
            "label",
        );
        let context = inkwell::context::Context::create();
        let buffer = inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
            text.as_bytes(),
            "dynamic-literals",
        );
        let llvm = context.create_module_from_ir(buffer).unwrap();
        let engine = llvm
            .create_jit_execution_engine(inkwell::OptimizationLevel::None)
            .unwrap();
        #[repr(C)]
        struct Descriptor {
            size: usize,
            stride: usize,
            align: usize,
            flags: u32,
            drop: usize,
            count: u32,
        }
        type Label = unsafe extern "C" fn(*const u8, *const Descriptor, *mut i32, *const u8);
        let label = unsafe { engine.get_function::<Label>(&name) }.unwrap();
        let descriptor = Descriptor {
            size: 17,
            stride: 32,
            align: 16,
            flags: 1,
            drop: 0,
            count: 0,
        };
        let value = [42u8; 17];
        let mut result = 0;
        unsafe {
            label.call(std::ptr::null(), &descriptor, &mut result, value.as_ptr());
        }
        assert_eq!(result, 7);
    }

    #[test]
    fn dynamic_conditions_select_runtime_sum_alternatives() {
        let (text, name) = dynamic_test_module(
            concat!(
                "def choose: <T where Copy T> (T, Bool) -> I32 = <T where Copy T> (value, flag) => if flag { 1 } else { 0 }\n",
                "let result = choose (7, True)\n",
            ),
            "choose",
        );
        let context = inkwell::context::Context::create();
        let buffer = inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
            text.as_bytes(),
            "dynamic-condition",
        );
        let llvm = context.create_module_from_ir(buffer).unwrap();
        let engine = llvm
            .create_jit_execution_engine(inkwell::OptimizationLevel::None)
            .unwrap();
        #[repr(C)]
        struct Descriptor {
            size: usize,
            stride: usize,
            align: usize,
            flags: u32,
            drop: usize,
            count: u32,
        }
        type Choose =
            unsafe extern "C" fn(*const u8, *const Descriptor, *mut i32, *const u8, *const u8);
        let choose = unsafe { engine.get_function::<Choose>(&name) }.unwrap();
        let descriptor = Descriptor {
            size: 17,
            stride: 32,
            align: 16,
            flags: 1,
            drop: 0,
            count: 0,
        };
        let value = [42u8; 17];
        // `False` is tag 0 and `True` is tag 1.
        for (tag, expected) in [(0u32, 0), (1u32, 1)] {
            let mut flag = [0u8; 8];
            flag[..4].copy_from_slice(&tag.to_ne_bytes());
            let mut result = 0;
            unsafe {
                choose.call(
                    std::ptr::null(),
                    &descriptor,
                    &mut result,
                    value.as_ptr(),
                    flag.as_ptr(),
                );
            }
            assert_eq!(result, expected);
        }
    }

    #[test]
    fn dynamic_wrappers_share_their_representation_layout() {
        let (text, name) = dynamic_test_module(
            concat!(
                "type Box<T> wrap (T)\n",
                "def pack: <T where Copy T> T -> Box<T> = <T where Copy T> value => Box value\n",
                "let result = pack 42\n",
            ),
            "pack",
        );
        let context = inkwell::context::Context::create();
        let buffer = inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
            text.as_bytes(),
            "dynamic-wrapper",
        );
        let llvm = context.create_module_from_ir(buffer).unwrap();
        let engine = llvm
            .create_jit_execution_engine(inkwell::OptimizationLevel::None)
            .unwrap();
        #[repr(C)]
        struct Descriptor {
            size: usize,
            stride: usize,
            align: usize,
            flags: u32,
            drop: usize,
            count: u32,
        }
        type Pack = unsafe extern "C" fn(*const u8, *const Descriptor, *mut u8, *const u8);
        let pack = unsafe { engine.get_function::<Pack>(&name) }.unwrap();
        let descriptor = Descriptor {
            size: 17,
            stride: 32,
            align: 16,
            flags: 1,
            drop: 0,
            count: 0,
        };
        let input = (0..17).map(|index| (index + 5) as u8).collect::<Vec<_>>();
        let mut output = [0xff; 17];
        unsafe {
            pack.call(
                std::ptr::null(),
                &descriptor,
                output.as_mut_ptr(),
                input.as_ptr(),
            );
        }
        assert_eq!(output, input[..]);
    }

    #[test]
    fn dynamic_scope_exit_drops_an_owned_runtime_parameter() {
        for (index, body) in [
            "7",
            "{ return 7 }",
            "identity 7",
            "borrow { identity value }",
            "borrow (identity value)",
            "{ let held = (identity value, 1); 7 }",
            "{ let (held, marker) = (identity value, 1); 7 }",
            "{ identity value; 7 }",
            "{ (identity value, 1); 7 }",
            "{ value; 7 }",
            "{ let held: T | I32 = identity value; 7 }",
            "{ let held: T | I32 = 7; 7 }",
            "{ let held: (T, I32) | Bool = (identity value, 1); 7 }",
        ]
        .into_iter()
        .enumerate()
        {
            let source = format!(
                "def identity: <U> move U -> U = <U> move value => value\ndef borrow: <U where Sized U> U -> I32 = <U where Sized U> value => 7\ndef consume: <T where Sized T> move T -> I32 = <T where Sized T> move value => {body}\nlet result = consume (U8 :: 42)\n"
            );
            let (text, name) = dynamic_test_module(&source, "consume");
            let context = inkwell::context::Context::create();
            let buffer = inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
                text.as_bytes(),
                "dynamic-drop",
            );
            let llvm = context.create_module_from_ir(buffer).unwrap();
            let engine = llvm
                .create_jit_execution_engine(inkwell::OptimizationLevel::None)
                .unwrap();
            #[repr(C)]
            struct Descriptor {
                size: usize,
                stride: usize,
                align: usize,
                flags: u32,
                drop: usize,
                count: u32,
            }
            static DROPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            unsafe extern "C" fn drop_value(_: *const Descriptor, value: *mut u8) {
                assert_eq!(unsafe { *value }, 42);
                DROPS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            type Consume = unsafe extern "C" fn(*const u8, *const Descriptor, *mut i32, *mut u8);
            let consume = unsafe { engine.get_function::<Consume>(&name) }.unwrap();
            let descriptor = Descriptor {
                size: 17,
                stride: 32,
                align: 16,
                flags: 0,
                drop: drop_value as *const () as usize,
                count: 0,
            };
            let mut input = [42; 17];
            let mut output = 0;
            unsafe {
                consume.call(
                    std::ptr::null(),
                    &descriptor,
                    &mut output,
                    input.as_mut_ptr(),
                );
            }
            assert_eq!(output, 7);
            assert_eq!(DROPS.load(std::sync::atomic::Ordering::SeqCst), index + 1);
        }
    }

    #[test]
    fn dynamic_instances_discover_and_materialize_runtime_callees() {
        use std::collections::BTreeSet;
        let source = concat!(
            "def identity: <T where Copy T> T -> T = <T where Copy T> value => value\n",
            "def forward: <T where Copy T> T -> T = <T where Copy T> value => identity value\n",
            "let first: I32 = forward 1\n",
        );
        let (_, mut program) = lower(source);
        let function = function_id(&program, "forward");
        let call = program
            .calls
            .iter()
            .find_map(|(_, call)| match call.target {
                LoweredCallableTarget::DirectFunction {
                    function: target, ..
                } if target == function => Some(call),
                _ => None,
            })
            .unwrap();
        let runtime = program
            .relevant_parameters(function)
            .type_parameters()
            .collect::<BTreeSet<_>>();
        let resolved = program
            .resolve_instance_request_with_runtime(
                &InstanceResolutionRequest {
                    function,
                    origin: call.origin.clone(),
                    function_type: call.function_type.clone(),
                    substitutions: call.substitutions.clone(),
                    evidence: call.evidence.clone(),
                    target: InstanceResolutionTarget::Root,
                },
                &runtime,
            )
            .unwrap();
        assert_eq!(resolved.key.runtime(), &runtime);
        assert!(resolved.key.substitutions().is_empty());
        let mut recorder = GraphRecorder::from_parts(program.take_graph());
        let (dynamic, created) =
            recorder.intern_resolved(&program, resolved, LoweredInstanceRequest::EagerTemplate);
        assert!(created);
        let parts =
            WorklistBuilder::resume(&program, recorder.into_parts(), vec![dynamic]).unwrap();
        program.install_graph(parts);
        assert!(program.materialize_pending_instance_bodies().is_empty());
        let problems = program.validate_instance_bodies();
        assert!(problems.is_empty(), "{problems:?}");
        let problems = program.validate_specialization_graph();
        assert!(problems.is_empty(), "{problems:?}");
        let record = program.instances.get(dynamic).unwrap();
        assert!(record.name.ends_with("_dynamic"));
        let body = record.body.as_ref().unwrap();
        assert!(contains_type_parameter(&CheckedType::Function(Box::new(
            body.signature.clone()
        ))));
        let callee = program
            .instances
            .get(record.dependencies[0].instance)
            .unwrap();
        assert_eq!(callee.template, function_id(&program, "identity"));
        assert_eq!(
            program
                .specializations
                .instance(callee.ordinal)
                .unwrap()
                .runtime()
                .len(),
            1
        );
        // Execute the materialized runtime caller and callee with descriptor
        // layouts that were never part of the source's concrete call sites.
        let dynamic_name = record.name.clone();
        let mut executable = program.clone();
        assert!(executable.materialize_instance_bodies().is_empty());
        let diagnostics =
            executable.close_artifact_catalog(&super::super::artifact_closure::ProductionHooks);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        executable.assign_initializer_names();
        let context = inkwell::context::Context::create();
        let llvm = crate::CodeGenerator::new(&context)
            .compile_module(&super::super::LoweredModule {
                program: executable,
            })
            .unwrap();
        let buffer = inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
            llvm.as_bytes(),
            "dynamic",
        );
        let llvm = context.create_module_from_ir(buffer).unwrap();
        llvm.verify().unwrap();
        let engine = llvm
            .create_jit_execution_engine(inkwell::OptimizationLevel::None)
            .unwrap();
        #[repr(C)]
        struct Descriptor {
            store_size: usize,
            stride: usize,
            align: usize,
            flags: u32,
            drop: usize,
            count: u32,
        }
        type Forward = unsafe extern "C" fn(*const u8, *const Descriptor, *mut u8, *const u8);
        let forward = unsafe { engine.get_function::<Forward>(&dynamic_name) }.unwrap();
        for size in [0, 1, 3, 8, 17, 33] {
            for align in [1, 2, 4, 8, 16, 32] {
                let descriptor = Descriptor {
                    store_size: size,
                    stride: size.div_ceil(align) * align,
                    align,
                    flags: 1,
                    drop: 0,
                    count: 0,
                };
                let input =
                    GuardedBytes::new(std::array::from_fn::<_, 128, _>(|index| index as u8));
                let mut output = GuardedBytes::new([0xff; 128]);
                unsafe {
                    forward.call(
                        std::ptr::null(),
                        &descriptor,
                        output.as_mut_ptr().add(1),
                        input.as_ptr().add(1),
                    );
                }
                assert_eq!(&output[1..1 + size], &input[1..1 + size]);
                assert_eq!(output[0], 0xff);
                assert!(output[1 + size..].iter().all(|byte| *byte == 0xff));
            }
        }
        // Descriptor scope is local to the instance, never module-wide.
        let body = program
            .instances
            .get_mut(dynamic)
            .unwrap()
            .body
            .as_mut()
            .unwrap();
        body.signature.result = Box::new(CheckedType::Parameter {
            id: TypeParameterId(999999),
            name: "Foreign".to_owned(),
            sized: true,
        });
        assert!(!program.validate_instance_bodies().is_empty());
    }

    #[test]
    fn repeated_lowering_yields_the_same_instance_graph() {
        let source = concat!(
            "def identity: <T where Copy T> T -> T = <T where Copy T> value => value\n",
            "def constant: <T where Copy T> T -> I32 -> T = <T where Copy T> value => ignored => value\n",
            "let first: I32 = identity 1\n",
            "let second: U8 = identity (U8 :: 1)\n",
            "let held = constant \"x\"\n",
        );
        let (_, first) = lower(source);
        let (_, second) = lower(source);
        assert_eq!(graph_snapshot(&first), graph_snapshot(&second));

        let mut rebuilt = LoweredProgram::default();
        let module = checked_program(source);
        assert!(rebuilt.snapshot(&module).is_empty());
        let diagnostics = rebuilt.build_specialization_worklist();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let baseline = graph_snapshot(&rebuilt);
        let diagnostics = rebuilt.build_specialization_worklist();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(baseline, graph_snapshot(&rebuilt));
    }
}
