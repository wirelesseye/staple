//! Constructor adapter and structural method planning.
//!
//! Expanders derive owned bodies from lowered metadata, select nested trait
//! callees, and return ordered closure requests. Concrete types and catalog
//! identities are recorded here; LLVM layout belongs to codegen.

use super::internal_invariant;
use std::collections::HashMap;

use staple_syntax::{Diagnostic, Span};

use super::artifact_closure::{ClosureRequest, ExpansionResult};
use super::instance_resolution::{
    InstanceResolutionRequest, InstanceResolutionTarget, SubstitutionEnvironment,
};
use super::worklist::instantiate_method_type;
use super::{
    ArenaId, CallSubstitutions, CallTypeSubstitution, CheckedProductType, ConstructorAdapterPlan,
    ConstructorConstruction, DebugDelegate, DebugStep, DropGlueBody, DropGluePlan, IndexedElement,
    LoweredArtifactDependencyKind, LoweredArtifactPlan, LoweredArtifactRequestId,
    LoweredInstanceDependencyKind, LoweredProgram, LoweredTraitImplementationId, Origin,
    PlannedArtifact, PlannedCallee, PlannedInstance, StructuralBody, StructuralMethodPlan,
    SumAlternative, TraitDelegate, TraitEvidence,
};
use crate::specialization::{ArtifactRequestKey, CanonicalType, StructuralMethodKey};
use crate::{
    CheckedFunctionType, CheckedType, CheckedTypeElement, FunctionId, StructuralTraitMethod, TraitId,
    TraitMethodId, infer_type_parameters,
};

/// Expands one constructor-adapter artifact: the flattened parameter slots,
/// the product the adapter rebuilds, and either ordinary wrapping or a managed
/// `Shared` allocation with its payload finalizer.
pub(super) fn expand_constructor_adapter(
    program: &LoweredProgram,
    artifact: LoweredArtifactRequestId,
    plan: ConstructorAdapterPlan,
) -> ExpansionResult {
    let origin = match program.artifacts.get(artifact) {
        Some(record) => record.origin.clone(),
        None => {
            return Err(vec![Diagnostic::new(
                Span::Compiler,
                "constructor-adapter expansion received a missing artifact".to_string(),
            )]);
        }
    };
    let (parameters, variadic) = flatten_parameters(&plan.callable_type.parameter);
    let product = build_product(&parameters, variadic);
    let mut requests = Vec::new();
    let mut layout = Vec::new();
    if !plan.runtime_parameters().is_empty() {
        let mut types = Vec::new();
        super::descriptor_artifacts::collect_concrete_types(&product, &mut types);
        for ty in types {
            let request = super::descriptor_artifacts::descriptor_request(&ty, &origin)
                .map_err(|error| vec![error])?;
            let ClosureRequest::Artifact { key, kind, .. } = &request else {
                unreachable!()
            };
            layout.push(PlannedArtifact {
                key: key.clone(),
                artifact: None,
                kind: *kind,
            });
            requests.push(request);
        }
        let mut shapes = Vec::new();
        super::descriptor_artifacts::collect_compound_shapes(&product, &mut shapes);
        for shape in shapes {
            let key = ArtifactRequestKey::CompoundDescriptorDrop(shape);
            let kind = LoweredArtifactDependencyKind::CompoundDescriptorDrop;
            layout.push(PlannedArtifact {
                key: key.clone(),
                artifact: None,
                kind,
            });
            requests.push(ClosureRequest::Artifact {
                key,
                plan: LoweredArtifactPlan::CompoundDescriptorDrop(shape.into()),
                kind,
                origin: origin.clone(),
                use_site: None,
            });
        }
    }
    let construction = ConstructorConstruction::Value {
        parameters,
        product,
    };
    Ok((
        LoweredArtifactPlan::ConstructorAdapter(ConstructorAdapterPlan {
            construction,
            layout,
            ..plan
        }),
        requests,
    ))
}

/// Expands a structural method and records its nested trait callees.
pub(super) fn expand_structural_method(
    program: &LoweredProgram,
    artifact: LoweredArtifactRequestId,
    plan: StructuralMethodPlan,
) -> ExpansionResult {
    let origin = match program.artifacts.get(artifact) {
        Some(record) => record.origin.clone(),
        None => {
            return Err(vec![Diagnostic::new(
                Span::Compiler,
                "structural-method expansion received a missing artifact".to_string(),
            )]);
        }
    };
    let mut requests = Vec::new();
    let body = match plan.structural {
        StructuralTraitMethod::Equality => {
            match structural_equality_body(program, &plan, &origin) {
                Ok((body, selected_requests)) => {
                    requests.extend(selected_requests);
                    body
                }
                Err(diagnostic) => return Err(vec![diagnostic]),
            }
        }
        StructuralTraitMethod::Hash => match structural_hash_body(program, &plan, &origin) {
            Ok((body, selected_requests)) => {
                requests.extend(selected_requests);
                body
            }
            Err(diagnostic) => return Err(vec![diagnostic]),
        },
        StructuralTraitMethod::Default => match structural_default_body(program, &plan, &origin) {
            Ok((body, selected_requests)) => {
                requests.extend(selected_requests);
                body
            }
            Err(diagnostic) => return Err(vec![diagnostic]),
        },
        StructuralTraitMethod::Index => match structural_index_body(&plan, &origin) {
            Ok(body) => body,
            Err(diagnostic) => return Err(vec![diagnostic]),
        },
        StructuralTraitMethod::MutateIndex => {
            match structural_mutate_body(program, &plan, &origin) {
                Ok((body, request)) => {
                    if let Some(request) = request {
                        requests.push(request);
                    }
                    body
                }
                Err(diagnostic) => return Err(vec![diagnostic]),
            }
        }
        StructuralTraitMethod::IntoIterator => {
            match structural_into_iterator_body(&plan, &origin) {
                Ok(body) => body,
                Err(diagnostic) => return Err(vec![diagnostic]),
            }
        }
        StructuralTraitMethod::Iterator => match structural_next_body(&plan, &origin) {
            Ok(body) => body,
            Err(diagnostic) => return Err(vec![diagnostic]),
        },
        StructuralTraitMethod::DerefIndex => {
            match structural_deref_index_body(program, &plan, &origin) {
                Ok((body, selected_requests)) => {
                    requests.extend(selected_requests);
                    body
                }
                Err(diagnostic) => return Err(vec![diagnostic]),
            }
        }
        StructuralTraitMethod::DerefMutateIndex => {
            match structural_deref_mutate_body(program, &plan, &origin) {
                Ok((body, selected_requests)) => {
                    requests.extend(selected_requests);
                    body
                }
                Err(diagnostic) => return Err(vec![diagnostic]),
            }
        }
        StructuralTraitMethod::Lift => match structural_lift_body(program, &plan, &origin) {
            Ok((body, selected_requests)) => {
                requests.extend(selected_requests);
                body
            }
            Err(diagnostic) => return Err(vec![diagnostic]),
        },
        StructuralTraitMethod::Debug | StructuralTraitMethod::Display => {
            match structural_debug_body(program, &plan, &origin) {
                Ok((body, selected_requests)) => {
                    requests.extend(selected_requests);
                    body
                }
                Err(diagnostic) => return Err(vec![diagnostic]),
            }
        }
    };
    Ok((
        LoweredArtifactPlan::StructuralMethod(StructuralMethodPlan { body, ..plan }),
        requests,
    ))
}

/// One concrete trait-method selection: the completed arguments, the planned
/// callee, the concrete method type, and the closure request that interns the
/// callee.
pub(super) struct SelectedTraitMethod {
    pub arguments: Vec<CheckedType>,
    pub callee: PlannedCallee,
    pub callee_type: CheckedFunctionType,
    pub request: ClosureRequest,
}

/// Selects one concrete trait method against the owned catalogs, mirroring
/// `TypedModule::trait_impl_method` precedence: an explicit implementation
/// first (with generic implementations resolved from the implementation
/// header), structural derivation otherwise. Selection uses the owned catalogs and reports unresolved concrete obligations.
pub(super) fn select_concrete_trait_method(
    program: &LoweredProgram,
    origin: &Origin,
    trait_id: TraitId,
    method: TraitMethodId,
    arguments: &[CheckedType],
) -> Result<SelectedTraitMethod, Diagnostic> {
    select_concrete_trait_method_with_kind(
        program,
        origin,
        trait_id,
        method,
        arguments,
        LoweredInstanceDependencyKind::TraitMethod,
    )
}

/// The same selection with an explicit instance-edge kind, so the
/// `BufferClone` element copy records a `CloneMethod` edge instead of the
/// generic trait-method kind.
pub(super) fn select_concrete_trait_method_with_kind(
    program: &LoweredProgram,
    origin: &Origin,
    trait_id: TraitId,
    method: TraitMethodId,
    arguments: &[CheckedType],
    instance_kind: LoweredInstanceDependencyKind,
) -> Result<SelectedTraitMethod, Diagnostic> {
    let evidence = TraitEvidence::DeclaredBound {
        trait_id,
        method: Some(method),
        arguments: arguments.to_vec(),
        prerequisites: Vec::new(),
    };
    let environment = SubstitutionEnvironment::default();
    let Some(resolved) = program.resolve_trait_evidence(origin, Some(&evidence), &environment)?
    else {
        return Err(Diagnostic::new(
            origin.span.clone(),
            format!(
                "trait method selection for trait {} and arguments {arguments:?} did not resolve",
                trait_id.0
            ),
        ));
    };
    let completed = match &resolved {
        TraitEvidence::ExplicitImplementation { arguments, .. }
        | TraitEvidence::Structural { arguments, .. } => arguments.clone(),
        TraitEvidence::DeclaredBound { trait_id, .. } => {
            return Err(Diagnostic::new(
                origin.span.clone(),
                format!(
                    "trait {} evidence did not resolve to a concrete selection",
                    trait_id.0
                ),
            ));
        }
    };
    let callee_type = instantiate_method_type(program, origin, trait_id, method, &completed)?;
    match &resolved {
        TraitEvidence::ExplicitImplementation {
            function,
            implementation,
            ..
        } => {
            let substitutions =
                implementation_substitutions(program, origin, *implementation, &completed)?;
            let evidence = if program.relevant_parameters(*function).is_empty() {
                None
            } else {
                Some(resolved.clone())
            };
            let request = InstanceResolutionRequest {
                function: *function,
                origin: origin.clone(),
                function_type: callee_type.clone(),
                substitutions,
                evidence,
                target: InstanceResolutionTarget::Root,
            };
            let resolved_instance = program.resolve_instance_request(&request)?;
            let callee = PlannedCallee::Instance(PlannedInstance {
                key: resolved_instance.key.clone(),
                instance: None,
                kind: instance_kind,
            });
            Ok(SelectedTraitMethod {
                arguments: completed,
                callee,
                callee_type,
                request: ClosureRequest::Instance {
                    resolved: resolved_instance,
                    kind: instance_kind,
                    origin: origin.clone(),
                    use_site: None,
                },
            })
        }
        TraitEvidence::Structural {
            structural,
            arguments,
            ..
        } => {
            let key = StructuralMethodKey::new(
                *structural,
                trait_id,
                method,
                arguments,
                &callee_type,
                origin,
            )?;
            let key = ArtifactRequestKey::StructuralMethod(key);
            let callee = PlannedCallee::Artifact(PlannedArtifact {
                key: key.clone(),
                artifact: None,
                kind: LoweredArtifactDependencyKind::StructuralMethod,
            });
            Ok(SelectedTraitMethod {
                arguments: completed,
                callee,
                callee_type: callee_type.clone(),
                request: ClosureRequest::Artifact {
                    key,
                    plan: LoweredArtifactPlan::StructuralMethod(StructuralMethodPlan {
                        structural: *structural,
                        trait_id,
                        method,
                        arguments: arguments.clone(),
                        callable_type: callee_type,
                        body: StructuralBody::Unexpanded,
                    }),
                    kind: LoweredArtifactDependencyKind::StructuralMethod,
                    origin: origin.clone(),
                    use_site: None,
                },
            })
        }
        TraitEvidence::DeclaredBound { .. } => {
            return Err(internal_invariant(
                origin.span.clone(),
                "trait evidence was resolved before artifact selection",
            ));
        }
    }
}

/// The method instance's substitutions from its implementation header: match
/// the implementation's declared trait arguments against the completed ones to
/// recover parameters that the method's own signature does not mention.
fn implementation_substitutions(
    program: &LoweredProgram,
    origin: &Origin,
    implementation: LoweredTraitImplementationId,
    completed: &[CheckedType],
) -> Result<CallSubstitutions, Diagnostic> {
    let Some(metadata) = program.trait_implementations.get(implementation) else {
        return Err(Diagnostic::new(
            origin.span.clone(),
            format!(
                "trait implementation {} is missing from the lowered catalog",
                implementation.index()
            ),
        ));
    };
    let mut inferred = HashMap::new();
    for (declared, actual) in metadata.arguments.iter().zip(completed) {
        if !infer_type_parameters(declared, actual, &mut inferred) {
            return Err(Diagnostic::new(
                origin.span.clone(),
                format!(
                    "cannot infer implementation {} parameters from completed arguments {completed:?}",
                    implementation.index()
                ),
            ));
        }
    }
    let types = metadata
        .parameters
        .iter()
        .filter_map(|parameter| {
            inferred
                .get(parameter)
                .cloned()
                .map(|value_type| CallTypeSubstitution {
                    parameter: *parameter,
                    value_type,
                })
        })
        .collect();
    Ok(CallSubstitutions {
        types,
        effects: Vec::new(),
    })
}

/// The standard trait's declared first method, from semantic IDs and the owned
/// trait catalog.
fn standard_trait_method(
    program: &LoweredProgram,
    trait_id: Option<TraitId>,
    origin: &Origin,
    name: &str,
) -> Result<(TraitId, TraitMethodId), Diagnostic> {
    let Some(trait_id) = trait_id else {
        return Err(Diagnostic::new(
            origin.span.clone(),
            format!("standard `{name}` trait is missing from the lowered catalog"),
        ));
    };
    let method = program
        .traits
        .get(trait_id)
        .and_then(|metadata| metadata.methods.first().copied())
        .ok_or_else(|| {
            Diagnostic::new(
                origin.span.clone(),
                format!("standard `{name}` trait has no declared method"),
            )
        })?;
    Ok((trait_id, method))
}

/// `DerefIndex`: a non-variadic homogeneous `Copy` product loads directly
/// through the reference; every other payload delegates to its own `Index`.
fn structural_deref_index_body(
    program: &LoweredProgram,
    plan: &StructuralMethodPlan,
    origin: &Origin,
) -> Result<(StructuralBody, Vec<ClosureRequest>), Diagnostic> {
    let target = structural_argument(plan, 0, origin)?;
    let position = structural_argument(plan, 1, origin)?;
    let output = structural_argument(plan, 2, origin)?;
    let Some(payload) = target.handle_payload() else {
        return Err(Diagnostic::new(
            origin.span.clone(),
            "structural DerefIndex target is not a reference".to_string(),
        ));
    };
    let payload = payload.clone();
    if let CheckedType::Product(product) = &payload
        && !product.variadic
        && let Some(element) = product.homogeneous_element()
        && program.concrete_is_copy(element)
    {
        return Ok((
            StructuralBody::DerefIndexLoad {
                element: element.clone(),
                length: product.position_count(),
                output,
            },
            Vec::new(),
        ));
    }
    let (trait_id, method) =
        standard_trait_method(program, program.semantic_ids.index_trait, origin, "Index")?;
    let selected = select_concrete_trait_method(
        program,
        origin,
        trait_id,
        method,
        &[payload.clone(), position, output],
    )?;
    let delegate = TraitDelegate {
        trait_id,
        method,
        arguments: selected.arguments,
        callee: selected.callee,
        callee_type: selected.callee_type,
    };
    Ok((
        StructuralBody::DerefDelegate { payload, delegate },
        vec![selected.request],
    ))
}

/// `DerefMutateIndex`: the referenced address is the payload's storage, so it
/// always delegates to the payload's own `MutateIndex`.
fn structural_deref_mutate_body(
    program: &LoweredProgram,
    plan: &StructuralMethodPlan,
    origin: &Origin,
) -> Result<(StructuralBody, Vec<ClosureRequest>), Diagnostic> {
    let target = structural_argument(plan, 0, origin)?;
    let position = structural_argument(plan, 1, origin)?;
    let element = structural_argument(plan, 2, origin)?;
    let Some(payload) = target.handle_payload() else {
        return Err(Diagnostic::new(
            origin.span.clone(),
            "structural DerefMutateIndex target is not a reference".to_string(),
        ));
    };
    let payload = payload.clone();
    let (trait_id, method) = standard_trait_method(
        program,
        program.semantic_ids.mutate_index_trait,
        origin,
        "MutateIndex",
    )?;
    let selected = select_concrete_trait_method(
        program,
        origin,
        trait_id,
        method,
        &[payload.clone(), position, element],
    )?;
    let delegate = TraitDelegate {
        trait_id,
        method,
        arguments: selected.arguments,
        callee: selected.callee,
        callee_type: selected.callee_type,
    };
    Ok((
        StructuralBody::DerefDelegate { payload, delegate },
        vec![selected.request],
    ))
}

/// `Eq` for a product (one delegate per element in order) or a sum (one
/// delegate per alternative in tag order).
fn structural_equality_body(
    program: &LoweredProgram,
    plan: &StructuralMethodPlan,
    origin: &Origin,
) -> Result<(StructuralBody, Vec<ClosureRequest>), Diagnostic> {
    let (trait_id, method) =
        standard_trait_method(program, program.semantic_ids.eq_trait, origin, "Eq")?;
    let target = structural_argument(plan, 0, origin)?;
    let value_types: Vec<CheckedType> = match &target {
        CheckedType::Product(product) => product
            .iter_positions()
            .map(|element| element.value_type.clone())
            .collect(),
        CheckedType::Sum(sum) => sum.alternatives.clone(),
        _ => {
            return Err(Diagnostic::new(
                origin.span.clone(),
                "structural Eq target is not a product or sum",
            ));
        }
    };
    let negate = program
        .trait_methods
        .get(plan.method)
        .is_some_and(|method| method.name == "ne");
    let mut requests = Vec::new();
    let mut delegates = Vec::new();
    for value_type in value_types {
        let selected = select_concrete_trait_method(
            program,
            origin,
            trait_id,
            method,
            std::slice::from_ref(&value_type),
        )?;
        requests.push(selected.request);
        delegates.push(DebugDelegate {
            value_type,
            callee: selected.callee,
            callee_type: selected.callee_type,
        });
    }
    let body = if matches!(target, CheckedType::Sum(_)) {
        StructuralBody::SumEquality {
            alternatives: delegates,
            negate,
        }
    } else {
        StructuralBody::ProductEquality {
            elements: delegates,
            negate,
        }
    };
    Ok((body, requests))
}

/// `Hash` for a product (one delegate per element in order) or a sum (the tag
/// as a `USize`, then one delegate per alternative in tag order).
fn structural_hash_body(
    program: &LoweredProgram,
    plan: &StructuralMethodPlan,
    origin: &Origin,
) -> Result<(StructuralBody, Vec<ClosureRequest>), Diagnostic> {
    let (trait_id, method) =
        standard_trait_method(program, program.semantic_ids.hash_trait, origin, "Hash")?;
    let target = structural_argument(plan, 0, origin)?;
    let (value_types, is_sum): (Vec<CheckedType>, bool) = match &target {
        CheckedType::Product(product) => (
            product
                .iter_positions()
                .map(|element| element.value_type.clone())
                .collect(),
            false,
        ),
        CheckedType::Sum(sum) => (sum.alternatives.clone(), true),
        _ => {
            return Err(Diagnostic::new(
                origin.span.clone(),
                "structural Hash target is not a product or sum",
            ));
        }
    };
    let mut requests = Vec::new();
    let mut delegates = Vec::new();
    for value_type in value_types {
        let selected = select_concrete_trait_method(
            program,
            origin,
            trait_id,
            method,
            std::slice::from_ref(&value_type),
        )?;
        requests.push(selected.request);
        delegates.push(DebugDelegate {
            value_type,
            callee: selected.callee,
            callee_type: selected.callee_type,
        });
    }
    if !is_sum {
        return Ok((
            StructuralBody::ProductHash {
                elements: delegates,
            },
            requests,
        ));
    }
    let Some(write_tag_function) = program.semantic_ids.hash_write_usize else {
        return Err(Diagnostic::new(
            origin.span.clone(),
            "standard `Hasher.write_usize` is missing from the lowered catalog",
        ));
    };
    let write_tag_type = program
        .functions
        .get(write_tag_function)
        .map(|function| function.signature.clone())
        .ok_or_else(|| {
            Diagnostic::new(
                origin.span.clone(),
                format!(
                    "Hasher.write_usize function {} has no lowered template",
                    write_tag_function.0
                ),
            )
        })?;
    let resolved_write = program.resolve_instance_request(&InstanceResolutionRequest {
        function: write_tag_function,
        origin: origin.clone(),
        function_type: write_tag_type.clone(),
        substitutions: CallSubstitutions::default(),
        evidence: None,
        target: InstanceResolutionTarget::Root,
    })?;
    let write_tag = PlannedInstance {
        key: resolved_write.key.clone(),
        instance: None,
        kind: LoweredInstanceDependencyKind::DirectCall,
    };
    requests.push(ClosureRequest::Instance {
        resolved: resolved_write,
        kind: LoweredInstanceDependencyKind::DirectCall,
        origin: origin.clone(),
        use_site: None,
    });
    Ok((
        StructuralBody::SumHash {
            alternatives: delegates,
            write_tag,
            write_tag_type,
        },
        requests,
    ))
}

/// `Default` for a product: one `Default.default` delegate per position in
/// product order.
fn structural_default_body(
    program: &LoweredProgram,
    plan: &StructuralMethodPlan,
    origin: &Origin,
) -> Result<(StructuralBody, Vec<ClosureRequest>), Diagnostic> {
    let (trait_id, method) = standard_trait_method(
        program,
        program.semantic_ids.default_trait,
        origin,
        "Default",
    )?;
    let target = structural_argument(plan, 0, origin)?;
    let CheckedType::Product(product) = &target else {
        return Err(Diagnostic::new(
            origin.span.clone(),
            "structural Default target is not a product",
        ));
    };
    let mut requests = Vec::new();
    let mut elements = Vec::new();
    for element in product.iter_positions() {
        let selected = select_concrete_trait_method(
            program,
            origin,
            trait_id,
            method,
            std::slice::from_ref(&element.value_type),
        )?;
        requests.push(selected.request);
        elements.push(DebugDelegate {
            value_type: element.value_type.clone(),
            callee: selected.callee,
            callee_type: selected.callee_type,
        });
    }
    Ok((StructuralBody::ProductDefault { elements }, requests))
}

/// `Debug` for a product (ordered literal/element steps plus the shared
/// `Formatter.write` instance) or a sum (one delegate per alternative in tag
/// order, no literals).
fn structural_debug_body(
    program: &LoweredProgram,
    plan: &StructuralMethodPlan,
    origin: &Origin,
) -> Result<(StructuralBody, Vec<ClosureRequest>), Diagnostic> {
    let (semantic_trait, name) = if plan.structural == StructuralTraitMethod::Display {
        (program.semantic_ids.display_trait, "Display")
    } else {
        (program.semantic_ids.debug_trait, "Debug")
    };
    let (trait_id, method) = standard_trait_method(program, semantic_trait, origin, name)?;
    let target = structural_argument(plan, 0, origin)?;
    match &target {
        CheckedType::Sum(sum) => {
            let mut requests = Vec::new();
            let mut alternatives = Vec::new();
            for alternative in &sum.alternatives {
                let selected = select_concrete_trait_method(
                    program,
                    origin,
                    trait_id,
                    method,
                    std::slice::from_ref(alternative),
                )?;
                requests.push(selected.request);
                alternatives.push(DebugDelegate {
                    value_type: alternative.clone(),
                    callee: selected.callee,
                    callee_type: selected.callee_type,
                });
            }
            Ok((StructuralBody::SumDebug { alternatives }, requests))
        }
        CheckedType::Product(product) => {
            let Some(write_function) = program.string_formatting.write else {
                return Err(Diagnostic::new(
                    origin.span.clone(),
                    "Formatter.write is unavailable for structural product formatting".to_string(),
                ));
            };
            let signature = program
                .functions
                .get(write_function)
                .map(|function| function.signature.clone())
                .ok_or_else(|| {
                    Diagnostic::new(
                        origin.span.clone(),
                        format!(
                            "Formatter.write function {} has no lowered template",
                            write_function.0
                        ),
                    )
                })?;
            let resolved_write = program.resolve_instance_request(&InstanceResolutionRequest {
                function: write_function,
                origin: origin.clone(),
                function_type: signature,
                substitutions: CallSubstitutions::default(),
                evidence: None,
                target: InstanceResolutionTarget::Root,
            })?;
            let write = PlannedInstance {
                key: resolved_write.key.clone(),
                instance: None,
                kind: LoweredInstanceDependencyKind::FormattingWrite,
            };
            let mut requests = vec![ClosureRequest::Instance {
                resolved: resolved_write,
                kind: LoweredInstanceDependencyKind::FormattingWrite,
                origin: origin.clone(),
                use_site: None,
            }];
            let mut steps = vec![DebugStep::Write("(".to_string())];
            for (index, element) in product.iter_positions().enumerate() {
                if index != 0 {
                    steps.push(DebugStep::Write(
                        if product.slotted { "; " } else { ", " }.to_string(),
                    ));
                }
                if let Some(name) = &element.name {
                    steps.push(DebugStep::Write(name.clone()));
                    steps.push(DebugStep::Write(": ".to_string()));
                }
                let selected = select_concrete_trait_method(
                    program,
                    origin,
                    trait_id,
                    method,
                    std::slice::from_ref(&element.value_type),
                )?;
                requests.push(selected.request);
                steps.push(DebugStep::Element {
                    index,
                    delegate: DebugDelegate {
                        value_type: element.value_type.clone(),
                        callee: selected.callee,
                        callee_type: selected.callee_type,
                    },
                });
            }
            steps.push(DebugStep::Write(")".to_string()));
            Ok((StructuralBody::ProductDebug { steps, write }, requests))
        }
        other => Err(Diagnostic::new(
            origin.span.clone(),
            format!("structural Debug requires a product or sum, got {other}"),
        )),
    }
}

/// A standard-library function called directly by a structural body: its
/// planned instance, its type, and the closure request that interns it.
fn standard_function_instance(
    program: &LoweredProgram,
    function: Option<FunctionId>,
    origin: &Origin,
    name: &str,
) -> Result<(PlannedInstance, CheckedFunctionType, ClosureRequest), Diagnostic> {
    let Some(function) = function else {
        return Err(Diagnostic::new(
            origin.span.clone(),
            format!("standard `{name}` is missing from the lowered catalog"),
        ));
    };
    let function_type = program
        .functions
        .get(function)
        .map(|function| function.signature.clone())
        .ok_or_else(|| {
            Diagnostic::new(
                origin.span.clone(),
                format!("`{name}` function {} has no lowered template", function.0),
            )
        })?;
    let resolved = program.resolve_instance_request(&InstanceResolutionRequest {
        function,
        origin: origin.clone(),
        function_type: function_type.clone(),
        substitutions: CallSubstitutions::default(),
        evidence: None,
        target: InstanceResolutionTarget::Root,
    })?;
    let planned = PlannedInstance {
        key: resolved.key.clone(),
        instance: None,
        kind: LoweredInstanceDependencyKind::DirectCall,
    };
    let request = ClosureRequest::Instance {
        resolved,
        kind: LoweredInstanceDependencyKind::DirectCall,
        origin: origin.clone(),
        use_site: None,
    };
    Ok((planned, function_type, request))
}

/// `Lift` for a product (the product's text built from literal steps and each
/// element's lifted expression, through two `std.syntax` helpers) or a sum
/// (one delegate per alternative in tag order).
fn structural_lift_body(
    program: &LoweredProgram,
    plan: &StructuralMethodPlan,
    origin: &Origin,
) -> Result<(StructuralBody, Vec<ClosureRequest>), Diagnostic> {
    let (trait_id, method) =
        standard_trait_method(program, program.semantic_ids.lift_trait, origin, "Lift")?;
    let target = structural_argument(plan, 0, origin)?;
    let mut requests = Vec::new();
    let mut delegate = |value_type: &CheckedType, requests: &mut Vec<ClosureRequest>| {
        let selected = select_concrete_trait_method(
            program,
            origin,
            trait_id,
            method,
            std::slice::from_ref(value_type),
        )?;
        requests.push(selected.request);
        Ok::<_, Diagnostic>(DebugDelegate {
            value_type: value_type.clone(),
            callee: selected.callee,
            callee_type: selected.callee_type,
        })
    };
    match &target {
        CheckedType::Sum(sum) => {
            let mut alternatives = Vec::new();
            for alternative in &sum.alternatives {
                alternatives.push(delegate(alternative, &mut requests)?);
            }
            Ok((StructuralBody::SumLift { alternatives }, requests))
        }
        CheckedType::Product(product) => {
            let (begin, begin_type, begin_request) = standard_function_instance(
                program,
                program.semantic_ids.lift_begin,
                origin,
                "std.syntax.__lift_begin",
            )?;
            let (append, append_type, append_request) = standard_function_instance(
                program,
                program.semantic_ids.lift_append,
                origin,
                "std.syntax.__lift_append",
            )?;
            let (finish, finish_type, finish_request) = standard_function_instance(
                program,
                program.semantic_ids.lift_finish,
                origin,
                "std.syntax.__lift_finish",
            )?;
            requests.push(begin_request);
            requests.push(append_request);
            requests.push(finish_request);
            let mut steps = vec![DebugStep::Write("(".to_string())];
            for (index, element) in product.iter_positions().enumerate() {
                if index != 0 {
                    steps.push(DebugStep::Write(
                        if product.slotted { "; " } else { ", " }.to_string(),
                    ));
                }
                if let Some(name) = &element.name {
                    steps.push(DebugStep::Write(format!("{name}: ")));
                }
                steps.push(DebugStep::Element {
                    index,
                    delegate: delegate(&element.value_type, &mut requests)?,
                });
            }
            steps.push(DebugStep::Write(")".to_string()));
            Ok((
                StructuralBody::ProductLift {
                    steps,
                    begin,
                    begin_type,
                    append,
                    append_type,
                    finish,
                    finish_type,
                },
                requests,
            ))
        }
        other => Err(Diagnostic::new(
            origin.span.clone(),
            format!("structural Lift requires a product or sum, got {other}"),
        )),
    }
}

/// The concrete completed trait argument at `index`.
fn structural_argument(
    plan: &StructuralMethodPlan,
    index: usize,
    origin: &Origin,
) -> Result<CheckedType, Diagnostic> {
    plan.arguments.get(index).cloned().ok_or_else(|| {
        Diagnostic::new(
            origin.span.clone(),
            format!(
                "structural {:?} artifact is missing completed argument {index}",
                plan.structural
            ),
        )
    })
}

/// Records a coercion as `(from, to)` only when the types differ.
fn recorded_coercion(from: &CheckedType, to: &CheckedType) -> Option<(CheckedType, CheckedType)> {
    (from != to).then(|| (from.clone(), to.clone()))
}

fn indexed_element(
    index: usize,
    from: &CheckedType,
    to: &CheckedType,
    origin: &Origin,
) -> Result<IndexedElement, Diagnostic> {
    Ok(IndexedElement {
        index,
        element: from.clone(),
        coercion: recorded_coercion(from, to),
        coercion_plan: super::LoweredCoercionPlan::plan(from, to)
            .map_err(|message| Diagnostic::new(origin.span.clone(), message))?,
    })
}

/// `Index`: a heterogeneous product switches per element and coerces each into
/// the output; a homogeneous product loads the element directly.
fn structural_index_body(
    plan: &StructuralMethodPlan,
    origin: &Origin,
) -> Result<StructuralBody, Diagnostic> {
    let target = structural_argument(plan, 0, origin)?;
    let output = structural_argument(plan, 2, origin)?;
    let CheckedType::Product(product) = &target else {
        return Err(Diagnostic::new(
            origin.span.clone(),
            "structural Index target is not a product".to_string(),
        ));
    };
    if product.homogeneous_element().is_none() {
        let elements = product
            .iter_positions()
            .enumerate()
            .map(|(index, element)| indexed_element(index, &element.value_type, &output, origin))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(StructuralBody::IndexSwitch { elements, output })
    } else {
        let element = product
            .homogeneous_element()
            .ok_or_else(|| {
                internal_invariant(
                    origin.span.clone(),
                    "homogeneous product was checked before index expansion",
                )
            })?
            .clone();
        Ok(StructuralBody::IndexLoad {
            element,
            length: product.position_count(),
            output,
        })
    }
}

/// `MutateIndex`: bounds trap, drop the replaced element when it needs drop,
/// then store. Returns the body and the drop-glue request it needs.
fn structural_mutate_body(
    program: &LoweredProgram,
    plan: &StructuralMethodPlan,
    origin: &Origin,
) -> Result<(StructuralBody, Option<ClosureRequest>), Diagnostic> {
    let target = structural_argument(plan, 0, origin)?;
    let element = structural_argument(plan, 2, origin)?;
    let CheckedType::Product(product) = &target else {
        return Err(Diagnostic::new(
            origin.span.clone(),
            "structural MutateIndex target is not a product".to_string(),
        ));
    };
    let (drop_previous, request) = if program.concrete_needs_drop(&element) {
        let canonical = CanonicalType::concrete(&element, origin)?;
        let key = ArtifactRequestKey::DropGlue(canonical);
        let request = ClosureRequest::Artifact {
            key: key.clone(),
            plan: LoweredArtifactPlan::DropGlue(DropGluePlan {
                value_type: element.clone(),
                body: DropGlueBody::Unexpanded,
            }),
            kind: LoweredArtifactDependencyKind::DropGlue,
            origin: origin.clone(),
            use_site: None,
        };
        (
            Some(PlannedArtifact {
                key,
                artifact: None,
                kind: LoweredArtifactDependencyKind::DropGlue,
            }),
            Some(request),
        )
    } else {
        (None, None)
    };
    Ok((
        StructuralBody::MutateReplace {
            element,
            length: product.position_count(),
            drop_previous,
        },
        request,
    ))
}

/// `IntoIterator`: the source product paired with cursor `0`.
fn structural_into_iterator_body(
    plan: &StructuralMethodPlan,
    origin: &Origin,
) -> Result<StructuralBody, Diagnostic> {
    let source = structural_argument(plan, 0, origin)?;
    let iterator = CheckedType::Product(CheckedProductType::from_elements(
        false,
        Vec::new(),
        vec![
            CheckedTypeElement {
                name: None,
                value_type: source.clone(),
                default: None,
            },
            CheckedTypeElement {
                name: None,
                value_type: CheckedType::USize,
                default: None,
            },
        ],
        false,
    ));
    if let Some(recorded) = plan.arguments.get(1)
        && recorded != &iterator
    {
        return Err(Diagnostic::new(
            origin.span.clone(),
            "structural IntoIterator's completed iterator argument is not the derived `(source, USize)` pair"
                .to_string(),
        ));
    }
    Ok(StructuralBody::IntoIterator { source, iterator })
}

/// `Iterator.next`: the per-element coercions into the item, plus the `Done`
/// and `Yield` alternatives resolved from the result sum's representations.
fn structural_next_body(
    plan: &StructuralMethodPlan,
    origin: &Origin,
) -> Result<StructuralBody, Diagnostic> {
    let iterator = structural_argument(plan, 0, origin)?;
    let item = structural_argument(plan, 1, origin)?;
    let result = plan.callable_type.result.as_ref().clone();
    let CheckedType::Product(iter_product) = &iterator else {
        return Err(Diagnostic::new(
            origin.span.clone(),
            "structural Iterator target is not a `(product, USize)` pair".to_string(),
        ));
    };
    let CheckedType::Product(product) = &iter_product.position_element(0).unwrap().value_type
    else {
        return Err(Diagnostic::new(
            origin.span.clone(),
            "structural Iterator target does not contain a product".to_string(),
        ));
    };
    let Some(sum) = crate::typecheck::sum_through_implicit_wrapper(&result) else {
        return Err(Diagnostic::new(
            origin.span.clone(),
            "structural Iterator result is not a sum".to_string(),
        ));
    };
    let sum = sum.clone();
    let yield_representation = CheckedType::Product(CheckedProductType::from_elements(
        false,
        Vec::new(),
        vec![
            CheckedTypeElement {
                name: None,
                value_type: item.clone(),
                default: None,
            },
            CheckedTypeElement {
                name: None,
                value_type: iterator.clone(),
                default: None,
            },
        ],
        false,
    ));
    let mut done = Vec::new();
    let mut yields = Vec::new();
    for (index, alternative) in sum.alternatives.iter().enumerate() {
        if let CheckedType::Wrapper { representation, .. } = alternative {
            if representation.as_ref() == &iterator {
                done.push(index);
            }
            if representation.as_ref() == &yield_representation {
                yields.push(index);
            }
        }
    }
    let done = resolved_alternative(&done, "`IterStep.Done`", origin)?;
    let yield_ = resolved_alternative(&yields, "`IterStep.Yield`", origin)?;
    let elements = product
        .iter_positions()
        .enumerate()
        .map(|(index, element)| indexed_element(index, &element.value_type, &item, origin))
        .collect::<Result<Vec<_>, _>>()?;
    let done = sum_alternative(&sum, done, &result, origin)?;
    let yield_ = sum_alternative(&sum, yield_, &result, origin)?;
    Ok(StructuralBody::Next {
        product: CheckedType::Product(product.clone()),
        iterator,
        item,
        elements,
        result,
        done,
        yield_,
    })
}

/// One resolved `IterStep` alternative with its recorded injection into the
/// result (a `from` type over the sum), so the emitter never re-plans the
/// coercion.
fn sum_alternative(
    sum: &crate::CheckedSumType,
    index: usize,
    result: &CheckedType,
    origin: &Origin,
) -> Result<SumAlternative, Diagnostic> {
    let alternative = sum.alternatives[index].clone();
    let coercion_plan = super::LoweredCoercionPlan::plan(&alternative, result)
        .map_err(|message| Diagnostic::new(origin.span.clone(), message))?;
    Ok(SumAlternative {
        index,
        alternative,
        coercion_plan,
    })
}

/// Requires exactly one representation-matching alternative.
fn resolved_alternative(
    indexes: &[usize],
    name: &str,
    origin: &Origin,
) -> Result<usize, Diagnostic> {
    match indexes {
        [index] => Ok(*index),
        [] => Err(Diagnostic::new(
            origin.span.clone(),
            format!("structural Iterator result has no {name} alternative"),
        )),
        _ => Err(Diagnostic::new(
            origin.span.clone(),
            format!("structural Iterator result has an ambiguous {name} alternative"),
        )),
    }
}

/// The flattened parameter slot types the closure ABI exposes, mirroring
/// `flattened_parameter_types`/`compile_parameter_types`: a top-level product
/// parameter inlines its elements, and a single slot stays the parameter's own
/// type.
fn flatten_parameters(parameter: &CheckedType) -> (Vec<CheckedType>, bool) {
    match parameter {
        CheckedType::Product(product) => (
            product
                .iter_positions()
                .map(|element| element.value_type.clone())
                .collect(),
            product.variadic,
        ),
        other => (vec![other.clone()], false),
    }
}

/// The value the adapter rebuilds from its flattened slots, mirroring
/// `build_product_value`: one slot is that value unchanged and every other
/// arity is an anonymous product in slot order.
fn build_product(parameters: &[CheckedType], variadic: bool) -> CheckedType {
    match parameters {
        [single] => single.clone(),
        _ => CheckedType::Product(CheckedProductType::from_elements(
            false,
            Vec::new(),
            parameters
                .iter()
                .map(|value_type| CheckedTypeElement {
                    name: None,
                    value_type: value_type.clone(),
                    default: None,
                })
                .collect(),
            variadic,
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use crate::{
        CheckedProductType, CheckedType, CheckedTypeElement, LoweredModule, Lowerer, NameResolver,
        ProgramLoader, TypeChecker, TypedModule,
    };

    use super::super::ArenaId;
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

    fn lower(source: &str) -> (TypedModule, LoweredModule) {
        let module = checked_program(source);
        let lowered = Lowerer::new().lower(&module).expect("source lowers");
        (module, lowered)
    }

    fn constructor_plans(lowered: &LoweredModule) -> Vec<(usize, &ConstructorAdapterPlan)> {
        lowered
            .program
            .artifacts
            .iter()
            .filter_map(|(id, artifact)| match artifact.plan.as_ref() {
                Some(LoweredArtifactPlan::ConstructorAdapter(plan)) => Some((id.index(), plan)),
                _ => None,
            })
            .collect()
    }

    fn positional_product(elements: &[CheckedType]) -> CheckedType {
        CheckedType::Product(CheckedProductType::from_elements(
            false,
            Vec::new(),
            elements
                .iter()
                .map(|value_type| CheckedTypeElement {
                    name: None,
                    value_type: value_type.clone(),
                    default: None,
                })
                .collect(),
            false,
        ))
    }

    #[test]
    fn ordinary_constructor_value_plans_its_flattened_parameters() {
        let (_, lowered) = lower(concat!(
            "type Point wrap (I32, I32)\n",
            "let make: () -> ((I32, I32) -> Point) = () => Point\n",
        ));
        let plans = constructor_plans(&lowered);
        assert_eq!(plans.len(), 1, "one constructor adapter");
        let ConstructorConstruction::Value {
            parameters,
            product,
        } = &plans[0].1.construction
        else {
            panic!("an ordinary nominal constructor wraps its product");
        };
        assert_eq!(parameters, &[CheckedType::I32, CheckedType::I32]);
        assert_eq!(
            product,
            &positional_product(&[CheckedType::I32, CheckedType::I32])
        );
    }

    #[test]
    fn shared_constructor_values_call_library_new() {
        let (_, lowered) = lower(concat!(
            "use std.shared.Shared\n",
            "type Resource wrap I32\n",
            "impl Drop Resource { cleanup = Resource value => () }\n",
            "let make: () -> (Resource -> Shared<Resource>) = () => Shared\n",
            "let make_copy: () -> (I32 -> Shared<I32>) = () => Shared\n",
        ));
        assert!(
            constructor_plans(&lowered).is_empty(),
            "handle construction uses source functions"
        );
        let payloads = library_shared_payloads(&lowered);
        assert!(payloads.contains(&CheckedType::I32));
        assert!(payloads.iter().any(
            |ty| matches!(ty, CheckedType::Wrapper { name, .. } if name.ends_with("Resource"))
        ));
    }

    fn library_shared_payloads(lowered: &LoweredModule) -> Vec<CheckedType> {
        lowered
            .program
            .instances
            .iter()
            .filter_map(|(_, instance)| {
                let body = instance.body.as_ref()?;
                let function = lowered.program.functions.get(instance.template)?;
                (function.name == "new" || function.name.ends_with(".new"))
                    .then(|| body.signature.result.shared_payload().cloned())
                    .flatten()
            })
            .collect()
    }

    #[test]
    fn generic_handle_constructor_values_specialize_library_new() {
        let (_, lowered) = lower(concat!(
            "use std.shared.Shared\n",
            "def shared_maker: <T where Copy T> () -> (T -> Shared<T>) = <T where Copy T> () => Shared\n",
            "let maker_i32: I32 -> Shared<I32> = shared_maker ()\n",
            "let maker_u8: U8 -> Shared<U8> = shared_maker ()\n",
        ));
        assert!(constructor_plans(&lowered).is_empty());
        let mut payloads = library_shared_payloads(&lowered);
        payloads.sort_by_key(|payload| format!("{payload:?}"));
        payloads.dedup();
        assert_eq!(payloads, vec![CheckedType::I32, CheckedType::U8]);
    }

    fn structural_plans(
        lowered: &LoweredModule,
        kind: StructuralTraitMethod,
    ) -> Vec<&StructuralMethodPlan> {
        lowered
            .program
            .artifacts
            .iter()
            .filter_map(|(_, artifact)| match artifact.plan.as_ref() {
                Some(LoweredArtifactPlan::StructuralMethod(plan)) if plan.structural == kind => {
                    Some(plan)
                }
                _ => None,
            })
            .collect()
    }

    /// The iterator's `Done`/`Yield` injections are recorded
    /// plans, revalidated by re-expansion like the element coercions.
    #[test]
    fn iterator_step_injections_are_recorded_and_revalidated() {
        let (_, mut lowered) = lower(concat!(
            "def walk: (I32, I32) -> I32 = pair => { for item in pair { () }; 0 }\n",
            "let walked = walk (1, 2)\n",
        ));
        let mut changed = false;
        for (_, artifact) in lowered.program.artifacts.iter_mut() {
            if let Some(LoweredArtifactPlan::StructuralMethod(plan)) = &mut artifact.plan
                && let StructuralBody::Next { done, yield_, .. } = &mut plan.body
            {
                // Each step injects into the sum behind the `IterStep` `from`
                // type and then introduces `IterStep` implicitly.
                for step in [&*done, &*yield_] {
                    assert!(
                        matches!(
                            &step.coercion_plan,
                            super::super::LoweredCoercionPlan::Wrap { payload }
                                if matches!(
                                    payload.as_ref(),
                                    super::super::LoweredCoercionPlan::SumInject { alternative, .. }
                                        if *alternative == step.index
                                )
                        ),
                        "{step:?}"
                    );
                }
                done.coercion_plan = super::super::LoweredCoercionPlan::Identity;
                changed = true;
                break;
            }
        }
        assert!(changed);
        let diagnostics = lowered
            .program
            .validate_artifact_closure(&super::super::artifact_closure::ProductionHooks);
        assert!(
            diagnostics.iter().any(|diagnostic| diagnostic
                .message
                .contains("re-expanded to a different plan")),
            "{diagnostics:?}"
        );
    }

    #[test]
    fn structural_element_coercion_decisions_are_revalidated() {
        let (_, mut lowered) = lower(
            "def pick: (U8, I32) -> (I32 | U8) = pair => pair[0]\nlet picked = pick ((U8 :: 1), 2)\n",
        );
        let mut changed = false;
        for (_, artifact) in lowered.program.artifacts.iter_mut() {
            if let Some(LoweredArtifactPlan::StructuralMethod(plan)) = &mut artifact.plan
                && let StructuralBody::IndexSwitch { elements, .. } = &mut plan.body
            {
                assert!(matches!(
                    elements[0].coercion_plan,
                    super::super::LoweredCoercionPlan::SumInject { .. }
                ));
                elements[0].coercion_plan = super::super::LoweredCoercionPlan::Identity;
                changed = true;
                break;
            }
        }
        assert!(changed);
        let diagnostics = lowered
            .program
            .validate_artifact_closure(&super::super::artifact_closure::ProductionHooks);
        assert!(
            diagnostics.iter().any(|diagnostic| diagnostic
                .message
                .contains("re-expanded to a different plan")),
            "{diagnostics:?}"
        );
    }

    #[test]
    fn index_switches_heterogeneous_products_and_loads_homogeneous_ones() {
        let (_, lowered) = lower(concat!(
            "def index_mixed: (U8, I32) -> (I32 | U8) = pair => pair[0]\n",
            "def index_uniform: (I32, I32) -> I32 = pair => pair[0]\n",
            "let mixed = index_mixed ((U8 :: 1), 2)\n",
            "let uniform = index_uniform (1, 2)\n",
        ));
        let plans = structural_plans(&lowered, StructuralTraitMethod::Index);
        assert_eq!(plans.len(), 2, "one Index plan per product shape");
        let mut switch = None;
        let mut load = None;
        for plan in &plans {
            match &plan.body {
                StructuralBody::IndexSwitch { elements, output } => {
                    assert_eq!(elements.len(), 2);
                    assert_eq!(elements[0].element, CheckedType::U8);
                    assert_eq!(elements[1].element, CheckedType::I32);
                    // Every heterogeneous element coerces into the sum output.
                    for element in elements {
                        assert_eq!(
                            element.coercion,
                            Some((element.element.clone(), output.clone()))
                        );
                    }
                    assert!(matches!(output, CheckedType::Sum(_)), "{output:?}");
                    switch = Some(plan);
                }
                StructuralBody::IndexLoad {
                    element,
                    length,
                    output,
                } => {
                    assert_eq!(element, &CheckedType::I32);
                    assert_eq!(*length, 2);
                    assert_eq!(
                        output,
                        &CheckedType::I32,
                        "a homogeneous load needs no coercion"
                    );
                    load = Some(plan);
                }
                other => panic!("unexpected Index body {other:?}"),
            }
        }
        assert!(
            switch.is_some(),
            "heterogeneous indexing switches per element"
        );
        assert!(
            load.is_some(),
            "homogeneous indexing loads the element directly"
        );
    }

    #[test]
    fn mutate_index_records_drop_previous_exactly_when_drop_is_needed() {
        let (module, lowered) = lower(concat!(
            "type Resource wrap I32\n",
            "impl Drop Resource { cleanup = Resource value => () }\n",
            "def mutate_copy: (I32, I32) -> (I32, I32) = pair => {\n",
            "  let mut copy = pair\n",
            "  copy[0] = 3\n",
            "  copy\n",
            "}\n",
            "def mutate_resource: move (Resource, Resource) -> (Resource, Resource) = move pair => {\n",
            "  let mut copy = pair\n",
            "  copy[0] = Resource 3\n",
            "  copy\n",
            "}\n",
            "let copied = mutate_copy (1, 2)\n",
            "let replaced = mutate_resource (Resource 1, Resource 2)\n",
        ));
        let plans = structural_plans(&lowered, StructuralTraitMethod::MutateIndex);
        assert_eq!(plans.len(), 2, "one MutateIndex plan per element type");
        for plan in &plans {
            let StructuralBody::MutateReplace {
                element,
                length,
                drop_previous,
            } = &plan.body
            else {
                panic!("MutateIndex plans a replacement: {:?}", plan.body);
            };
            assert_eq!(*length, 2);
            assert_eq!(
                drop_previous.is_some(),
                module.type_needs_drop(element),
                "the planned drop matches type needs drop predicate for {element:?}"
            );
            if let Some(drop_previous) = drop_previous {
                let artifact = lowered
                    .program
                    .artifacts
                    .get(LoweredArtifactRequestId::from_index(
                        drop_previous.artifact.expect("bound after closure").index(),
                    ))
                    .expect("drop-glue artifact");
                assert_eq!(
                    lowered.program.specializations.artifact(artifact.ordinal),
                    Some(&drop_previous.key)
                );
            }
        }
    }

    #[test]
    fn iterator_plans_record_the_derived_shape_and_alternatives() {
        let (_, lowered) = lower(concat!(
            "def count_pair: (U8, I32) -> I32 = pair => {\n",
            "  let mut count = 0\n",
            "  for item in pair { count = count + 1 }\n",
            "  count\n",
            "}\n",
            "let counted = count_pair ((U8 :: 1), 2)\n",
        ));
        let into_iterator = structural_plans(&lowered, StructuralTraitMethod::IntoIterator);
        assert_eq!(into_iterator.len(), 1);
        let StructuralBody::IntoIterator { source, iterator } = &into_iterator[0].body else {
            panic!(
                "IntoIterator plans the derived pair: {:?}",
                into_iterator[0].body
            );
        };
        assert_eq!(
            source,
            &positional_product(&[CheckedType::U8, CheckedType::I32])
        );
        assert_eq!(
            iterator,
            &positional_product(&[source.clone(), CheckedType::USize])
        );

        let next = structural_plans(&lowered, StructuralTraitMethod::Iterator);
        assert_eq!(next.len(), 1);
        let StructuralBody::Next {
            product,
            iterator,
            item,
            elements,
            result,
            done,
            yield_,
        } = &next[0].body
        else {
            panic!("Iterator plans the next step: {:?}", next[0].body);
        };
        assert_eq!(
            product,
            &positional_product(&[CheckedType::U8, CheckedType::I32])
        );
        assert_eq!(
            iterator,
            &positional_product(&[product.clone(), CheckedType::USize])
        );
        let CheckedType::Sum(sum) = item else {
            panic!("a mixed item coerces into a sum: {item:?}");
        };
        assert_eq!(sum.alternatives.len(), 2);
        assert!(crate::typecheck::implicit_wrapper_representation(result).is_some());
        assert_eq!(elements.len(), 2);
        for element in elements {
            assert_eq!(
                element.coercion,
                Some((element.element.clone(), item.clone())),
                "each element coerces into the item"
            );
        }
        // `Done` carries the iterator back and `Yield` carries `(item, iter)`.
        let alternatives = match crate::typecheck::sum_through_implicit_wrapper(result) {
            Some(sum) => sum.alternatives.clone(),
            None => unreachable!(),
        };
        assert!(matches!(
            &alternatives[done.index],
            CheckedType::Wrapper { representation, .. } if representation.as_ref() == iterator
        ));
        assert_eq!(done.alternative, alternatives[done.index]);
        assert!(matches!(
            &alternatives[yield_.index],
            CheckedType::Wrapper { representation, .. }
                if representation.as_ref() == &positional_product(&[item.clone(), iterator.clone()])
        ));
    }

    #[test]
    fn product_formatting_preserves_plain_and_slotted_separators() {
        let (_, lowered) = lower(concat!(
            "use std.fmt.Formatter\n",
            "let plain: (I32, I32) = (1, 2)\n",
            "let slots: (I32; I32) = (3; 4)\n",
            "let a = Formatter.display plain\n",
            "let b = Formatter.display slots\n",
            "let c = Formatter.debug plain\n",
            "let d = Formatter.debug slots\n",
        ));
        for structural in [StructuralTraitMethod::Display, StructuralTraitMethod::Debug] {
            let plans = structural_plans(&lowered, structural);
            assert_eq!(plans.len(), 2);
            for plan in plans {
                let CheckedType::Product(product) = &plan.arguments[0] else {
                    panic!("product formatting target");
                };
                let StructuralBody::ProductDebug { steps, write } = &plan.body else {
                    panic!("product formatting body");
                };
                assert!(write.instance.is_some());
                let literals = steps
                    .iter()
                    .filter_map(|step| match step {
                        DebugStep::Write(literal) => Some(literal.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                assert_eq!(
                    literals,
                    ["(", if product.slotted { "; " } else { ", " }, ")"]
                );
                assert_eq!(
                    steps
                        .iter()
                        .filter(|step| matches!(step, DebugStep::Element { .. }))
                        .count(),
                    2
                );
            }
        }
    }

    #[test]
    fn product_debug_plans_literal_steps_and_element_delegates() {
        let (_, lowered) = lower(concat!(
            "def show_unnamed: (I32, I32) -> String = pair => \"${pair:?}\"\n",
            "def show_named: (left: I32, right: I32) -> String = pair => \"${pair:?}\"\n",
            "let a = show_unnamed (1, 2)\n",
            "let b = show_named (1, 2)\n",
        ));
        let plans = structural_plans(&lowered, StructuralTraitMethod::Debug);
        assert_eq!(
            plans.len(),
            2,
            "named and unnamed products are distinct keys"
        );
        let mut saw_unnamed = false;
        let mut saw_named = false;
        for plan in plans {
            let StructuralBody::ProductDebug { steps, write } = &plan.body else {
                panic!("product Debug plans steps: {:?}", plan.body);
            };
            assert!(write.instance.is_some(), "the write instance is bound");
            let writes = steps
                .iter()
                .filter_map(|step| match step {
                    DebugStep::Write(literal) => Some(literal.as_str()),
                    DebugStep::Element { .. } => None,
                })
                .collect::<Vec<_>>();
            let elements = steps
                .iter()
                .filter_map(|step| match step {
                    DebugStep::Element { index, delegate } => {
                        assert_eq!(delegate.value_type, CheckedType::I32);
                        Some(*index)
                    }
                    DebugStep::Write(_) => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(elements, vec![0, 1], "elements stay in product order");
            if writes.contains(&"left") {
                assert_eq!(
                    writes,
                    vec!["(", "left", ": ", ", ", "right", ": ", ")"],
                    "named elements write name then `: `"
                );
                saw_named = true;
            } else {
                assert_eq!(
                    writes,
                    vec!["(", ", ", ")"],
                    "unnamed elements write separators only"
                );
                saw_unnamed = true;
            }
        }
        assert!(
            saw_unnamed && saw_named,
            "both parameter shapes are covered"
        );
    }

    #[test]
    fn sum_debug_plans_one_delegate_per_alternative_without_literals() {
        let (_, lowered) = lower(concat!(
            "def pick: Bool -> (I32 | U8) = condition => when { condition => 1, else => (U8 :: 1) }\n",
            "def show_sum: (I32 | U8) -> String = value => \"${value:?}\"\n",
            "let chosen = show_sum (pick True)\n",
        ));
        let plans = structural_plans(&lowered, StructuralTraitMethod::Debug);
        assert_eq!(plans.len(), 1, "one sum Debug plan");
        let StructuralBody::SumDebug { alternatives } = &plans[0].body else {
            panic!(
                "a sum Debug has per-alternative delegates: {:?}",
                plans[0].body
            );
        };
        assert_eq!(alternatives.len(), 2);
        let mut value_types = alternatives
            .iter()
            .map(|delegate| delegate.value_type.clone())
            .collect::<Vec<_>>();
        value_types.sort_by_key(|value_type| format!("{value_type:?}"));
        assert_eq!(value_types, vec![CheckedType::I32, CheckedType::U8]);
        for delegate in alternatives {
            assert!(
                matches!(delegate.callee, PlannedCallee::Instance(_)),
                "I32 and U8 have explicit Debug implementations"
            );
        }
    }

    #[test]
    fn deref_index_loads_copy_products_and_delegates_heterogeneous_ones() {
        let (module, lowered) = lower(concat!(
            "use std.shared.(Shared)\n",
            "def deref_uniform: (Shared<(I32, I32)>) -> I32 = reference => reference[0]\n",
            "def deref_mixed: (Shared<(U8, I32)>) -> (I32 | U8) = reference => reference[0]\n",
            "let uniform = deref_uniform (Shared (1, 2))\n",
            "let mixed = deref_mixed (Shared ((U8 :: 1), 2))\n",
        ));
        let plans = structural_plans(&lowered, StructuralTraitMethod::DerefIndex);
        assert_eq!(plans.len(), 2);
        let mut saw_load = false;
        let mut saw_delegate = false;
        for plan in &plans {
            match &plan.body {
                StructuralBody::DerefIndexLoad {
                    element,
                    length,
                    output,
                } => {
                    assert_eq!(element, &CheckedType::I32);
                    assert_eq!(*length, 2);
                    assert_eq!(output, &CheckedType::I32);
                    // The owned `Copy` predicate must agree with the emitter
                    // per-function predicate the fast path uses.
                    assert_eq!(
                        lowered.program.concrete_is_copy(element),
                        module.is_copy_in_function(element, None),
                        "concrete_is_copy agrees with is_copy_in_function"
                    );
                    saw_load = true;
                }
                StructuralBody::DerefDelegate { payload, delegate } => {
                    assert_eq!(
                        payload,
                        &positional_product(&[CheckedType::U8, CheckedType::I32])
                    );
                    let PlannedCallee::Artifact(delegated) = &delegate.callee else {
                        panic!("the heterogeneous payload delegates to structural Index");
                    };
                    let artifact = lowered
                        .program
                        .artifacts
                        .get(LoweredArtifactRequestId::from_index(
                            delegated.artifact.expect("bound after closure").index(),
                        ))
                        .expect("delegated artifact");
                    assert!(matches!(
                        artifact.plan,
                        Some(LoweredArtifactPlan::StructuralMethod(
                            StructuralMethodPlan {
                                structural: StructuralTraitMethod::Index,
                                body: StructuralBody::IndexSwitch { .. },
                                ..
                            }
                        ))
                    ));
                    saw_delegate = true;
                }
                other => panic!("unexpected DerefIndex body {other:?}"),
            }
        }
        assert!(saw_load && saw_delegate);
    }

    #[test]
    fn deref_index_delegates_to_an_explicit_index_implementation() {
        let (_, lowered) = lower(concat!(
            "use std.shared.(Shared)\n",
            "type Row wrap (I32, I32)\n",
            "impl Index Row USize { type Output = I32; index = (row, position) => 7 }\n",
            "def deref_row: (Shared<Row>, USize) -> I32 = (reference, position) => reference[position]\n",
            "let value = deref_row (Shared (Row (1, 2)), 0)\n",
        ));
        let plans = structural_plans(&lowered, StructuralTraitMethod::DerefIndex);
        assert_eq!(plans.len(), 1);
        let StructuralBody::DerefDelegate { payload, delegate } = &plans[0].body else {
            panic!("a nominal payload delegates: {:?}", plans[0].body);
        };
        assert_eq!(
            delegate.trait_id,
            lowered.program.semantic_ids.index_trait.unwrap()
        );
        assert_eq!(
            payload,
            &lowered
                .program
                .types
                .iter()
                .find(|(_, _, metadata)| metadata.name == "Row")
                .map(|(_, id, _)| CheckedType::Wrapper {
                    id,
                    name: "Row".to_string(),
                    arguments: Vec::new(),
                    representation: Box::new(positional_product(&[
                        CheckedType::I32,
                        CheckedType::I32
                    ])),
                    introduction: crate::typecheck::WrapperIntroduction::Explicit,
                })
                .expect("Row metadata"),
            "the delegate names the payload type, not the reference"
        );
        assert!(
            matches!(delegate.callee, PlannedCallee::Instance(_)),
            "an explicit implementation selects an instance"
        );
    }

    #[test]
    fn deref_mutate_index_delegates_to_the_payloads_mutate_index() {
        let (_, lowered) = lower(concat!(
            "use std.shared.(Shared)\n",
            "def deref_replace: move (Shared<(I32, I32)>) -> Shared<(I32, I32)> = move reference => {\n",
            "  let mut own = reference\n",
            "  own[0] = 3\n",
            "  own\n",
            "}\n",
            "let replaced = deref_replace (Shared (1, 2))\n",
        ));
        let plans = structural_plans(&lowered, StructuralTraitMethod::DerefMutateIndex);
        assert_eq!(plans.len(), 1);
        let StructuralBody::DerefDelegate { payload, delegate } = &plans[0].body else {
            panic!("DerefMutateIndex always delegates: {:?}", plans[0].body);
        };
        assert_eq!(
            delegate.trait_id,
            lowered.program.semantic_ids.mutate_index_trait.unwrap()
        );
        assert_eq!(
            payload,
            &positional_product(&[CheckedType::I32, CheckedType::I32])
        );
        let PlannedCallee::Artifact(delegated) = &delegate.callee else {
            panic!("the payload's MutateIndex is structural");
        };
        let artifact = lowered
            .program
            .artifacts
            .get(LoweredArtifactRequestId::from_index(
                delegated.artifact.expect("bound after closure").index(),
            ))
            .expect("delegated artifact");
        assert!(matches!(
            artifact.plan,
            Some(LoweredArtifactPlan::StructuralMethod(
                StructuralMethodPlan {
                    structural: StructuralTraitMethod::MutateIndex,
                    body: StructuralBody::MutateReplace { .. },
                    ..
                }
            ))
        ));
    }

    #[test]
    fn debug_of_nested_products_requests_nested_structural_artifacts() {
        let (_, lowered) = lower(concat!(
            "def show_nested: ((I32, I32), (I32, I32)) -> String = nested => \"${nested:?}\"\n",
            "let text = show_nested ((1, 2), (3, 4))\n",
        ));
        let plans = structural_plans(&lowered, StructuralTraitMethod::Debug);
        assert_eq!(
            plans.len(),
            2,
            "the outer product and one shared inner product expand"
        );
        let outer = plans
            .iter()
            .find(|plan| {
                matches!(
                    &plan.arguments[0],
                    CheckedType::Product(product)
                        if product.position_count() == 2
                            && product.iter_positions().all(|element| matches!(
                                element.value_type,
                                CheckedType::Product(_)
                            ))
                )
            })
            .expect("the outer product Debug plan");
        let StructuralBody::ProductDebug { steps, .. } = &outer.body else {
            panic!("the outer product plans steps");
        };
        let mut nested_artifacts = 0;
        for step in steps {
            if let DebugStep::Element { delegate, .. } = step {
                let PlannedCallee::Artifact(nested) = &delegate.callee else {
                    panic!("an inner product delegates to a nested structural artifact");
                };
                let artifact = lowered
                    .program
                    .artifacts
                    .get(LoweredArtifactRequestId::from_index(
                        nested.artifact.expect("bound after closure").index(),
                    ))
                    .expect("nested artifact");
                assert!(matches!(
                    artifact.plan,
                    Some(LoweredArtifactPlan::StructuralMethod(
                        StructuralMethodPlan {
                            structural: StructuralTraitMethod::Debug,
                            body: StructuralBody::ProductDebug { .. },
                            ..
                        }
                    ))
                ));
                nested_artifacts += 1;
            }
        }
        assert_eq!(nested_artifacts, 2);
    }

    #[test]
    fn debug_delegates_to_an_explicit_generic_implementation_instance() {
        let (_, lowered) = lower(concat!(
            "type Held<T> wrap (T)\n",
            "impl<T where Debug T> Debug Held<T> { fmt = (Held value, mut formatter) => Debug.fmt (value, formatter) }\n",
            "def show_mixed: (Held<I32>, I32) -> String = pair => \"${pair:?}\"\n",
            "let text = show_mixed (Held 1, 2)\n",
        ));
        let plans = structural_plans(&lowered, StructuralTraitMethod::Debug);
        let outer = plans
            .iter()
            .find(|plan| {
                matches!(
                    &plan.arguments[0],
                    CheckedType::Product(product)
                        if product.position_count() == 2
                            && product.iter_positions().any(|element| matches!(
                                element.value_type,
                                CheckedType::Wrapper { .. }
                            ))
                )
            })
            .expect("the mixed product Debug plan");
        let StructuralBody::ProductDebug { steps, .. } = &outer.body else {
            panic!("the outer product plans steps");
        };
        let explicit = steps
            .iter()
            .find_map(|step| match step {
                DebugStep::Element { delegate, .. }
                    if matches!(delegate.value_type, CheckedType::Wrapper { .. }) =>
                {
                    Some(delegate)
                }
                _ => None,
            })
            .expect("the Held element delegates");
        let PlannedCallee::Instance(instance) = &explicit.callee else {
            panic!("the generic Debug implementation selects an instance");
        };
        // The artifact requested the instance, so the closure interned and
        // materialized it in the next round.
        let bound = instance.instance.expect("bound after closure");
        assert!(
            lowered
                .program
                .instances
                .get(bound)
                .is_some_and(|record| record.body.is_some()),
            "the delegate instance was materialized"
        );
    }

    #[test]
    fn closure_rounds_and_growth_stay_bounded() {
        let (_, lowered) = lower(concat!(
            "type Resource wrap I32\n",
            "impl Drop Resource { cleanup = Resource value => () }\n",
            "type Held<T> wrap (T)\n",
            "impl<T where Debug T> Debug Held<T> { fmt = (Held value, mut formatter) => Debug.fmt (value, formatter) }\n",
            "def index_pair: <T where Copy T> ((T, T), USize) -> T = <T where Copy T> (pair, position) => pair[position]\n",
            "def show_nested: ((I32, I32), (I32, I32)) -> String = nested => \"${nested:?}\"\n",
            "def show_mixed: (Held<I32>, I32) -> String = pair => \"${pair:?}\"\n",
            "def count_held: (Held<I32>, I32) -> I32 = pair => {\n",
            "  let mut count = 0\n",
            "  for item in pair { count = count + 1 }\n",
            "  count\n",
            "}\n",
            "def mutate_pair: move ((Resource, Resource)) -> (Resource, Resource) = move pair => {\n",
            "  let mut copy = pair\n",
            "  copy[0] = Resource 3\n",
            "  copy\n",
            "}\n",
            "let indexed: I32 = index_pair ((1, 2), 0)\n",
            "let text = show_nested ((1, 2), (3, 4))\n",
            "let held = show_mixed (Held 1, 2)\n",
            "let counted = count_held (Held 1, 2)\n",
            "let replaced = mutate_pair (Resource 1, Resource 2)\n",
        ));
        let stats = lowered
            .program
            .closure_stats
            .expect("the closure ran to completion");
        assert!(
            stats.rounds <= 8,
            "the fixture converges in a handful of rounds: {stats:?}"
        );
        assert!(
            stats.growth <= 256,
            "the fixture stays far below the growth budget: {stats:?}"
        );
    }

    #[test]
    fn structural_kinds_expand_for_each_generic_instantiation() {
        let (_, lowered) = lower(concat!(
            "def use_pair: <T where Copy T> (T, T) -> T = <T where Copy T> pair => {\n",
            "  let mut copy = pair\n",
            "  copy[0] = pair[1]\n",
            "  let mut last = copy[0]\n",
            "  for item in copy { last = item }\n",
            "  last\n",
            "}\n",
            "let used_i32: I32 = use_pair (1, 2)\n",
            "let used_u8: U8 = use_pair ((U8 :: 1), (U8 :: 2))\n",
        ));
        for kind in [
            StructuralTraitMethod::Index,
            StructuralTraitMethod::MutateIndex,
            StructuralTraitMethod::IntoIterator,
            StructuralTraitMethod::Iterator,
        ] {
            let plans = structural_plans(&lowered, kind);
            assert!(
                plans.len() >= 2,
                "{kind:?} expands once per generic instantiation: {}",
                plans.len()
            );
            for plan in plans {
                assert!(
                    plan.body != StructuralBody::Unexpanded,
                    "{kind:?} body is expanded"
                );
            }
        }
    }

    #[test]
    fn named_constructor_value_plans_positional_slots() {
        let (_, lowered) = lower(concat!(
            "type Named wrap (left: I32, right: I32)\n",
            "let make_named: () -> ((I32, I32) -> Named) = () => Named\n",
        ));
        let plans = constructor_plans(&lowered);
        assert_eq!(plans.len(), 1);
        let ConstructorConstruction::Value {
            parameters,
            product,
        } = &plans[0].1.construction
        else {
            panic!("named parameters still classify as Value");
        };
        assert_eq!(parameters, &[CheckedType::I32, CheckedType::I32]);
        assert_eq!(
            product,
            &positional_product(&[CheckedType::I32, CheckedType::I32])
        );
    }
}
