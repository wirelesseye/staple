//! Emission of validated structural method and formatting plans.
//!
//! Body variants prescribe projections, coercions, nested callees, and cleanup.
//! This module converts those decisions into LLVM instructions without selecting
//! trait implementations or reconstructing checked structural rules.

use super::*;
use crate::{DebugDelegate, DebugStep, PlannedCallee, StructuralBody, StructuralMethodPlan};

/// The structural method's first recorded argument type (its target).
fn structural_argument<'a>(
    plan: &'a StructuralMethodPlan,
    span: &staple_syntax::Span,
) -> CodeGenerationResult<&'a CheckedType> {
    plan.arguments
        .first()
        .ok_or_else(|| Diagnostic::new(span.clone(), "structural plan has no target argument"))
}

impl<'program, 'context> LoweredEmitter<'program, 'context> {
    fn structural_unit(
        &self,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<BasicValueEnum<'context>> {
        value_as_basic(self.backend.unit_value())
            .ok_or_else(|| Diagnostic::new(span.clone(), "invalid unit value"))
    }

    fn planned_function(
        &self,
        callee: &PlannedCallee,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<FunctionValue<'context>> {
        let function = match callee {
            PlannedCallee::Instance(planned) => planned
                .instance
                .and_then(|id| self.instances.get(&id).copied()),
            PlannedCallee::Artifact(planned) => planned
                .artifact
                .and_then(|id| self.artifacts.get(&id))
                .and_then(|functions| functions.first())
                .copied(),
        };
        function.ok_or_else(|| Diagnostic::new(span.clone(), "missing planned structural callee"))
    }

    fn emit_debug_delegate(
        &self,
        delegate: &DebugDelegate,
        value: BasicValueEnum<'context>,
        formatter: BasicValueEnum<'context>,
        name: &str,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<()> {
        let function = self.planned_function(&delegate.callee, span)?;
        if function.get_type()
            != self
                .backend
                .compile_closure_function_type(&delegate.callee_type)?
        {
            return Err(Diagnostic::new(
                span.clone(),
                "planned Debug delegate ABI disagrees with its declaration",
            ));
        }
        self.backend
            .build_debug_delegate(function, value, formatter, name)
    }

    /// Calls one element's or alternative's `Hash.hash` delegate with the
    /// hasher pointer already in its mutable ABI form.
    fn emit_hash_delegate(
        &self,
        delegate: &DebugDelegate,
        value: BasicValueEnum<'context>,
        hasher: BasicValueEnum<'context>,
        name: &str,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<()> {
        let arguments = self.backend.build_trait_arguments(
            &delegate.callee_type,
            &[value, hasher],
            span.clone(),
        )?;
        let callee = self.planned_function(&delegate.callee, span)?;
        self.backend
            .builder
            .build_direct_call(callee, &arguments, name)
            .map_err(compiler_diagnostic)?;
        Ok(())
    }

    /// Calls one element's or alternative's `Lift.lift` delegate and returns
    /// the `Expr` it built.
    fn emit_lift_delegate(
        &self,
        delegate: &DebugDelegate,
        value: BasicValueEnum<'context>,
        name: &str,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<BasicValueEnum<'context>> {
        // A product argument is passed as its elements.
        let values = match (&delegate.value_type, value) {
            (CheckedType::Product(product), BasicValueEnum::StructValue(product_value)) => (0
                ..product.iter_positions().count())
                .map(|index| {
                    self.backend
                        .extract_product_element(product_value, index, "lift.argument")
                })
                .collect::<CodeGenerationResult<Vec<_>>>()?,
            _ => vec![value],
        };
        let arguments =
            self.backend
                .build_trait_arguments(&delegate.callee_type, &values, span.clone())?;
        let callee = self.planned_function(&delegate.callee, span)?;
        self.backend
            .builder
            .build_direct_call(callee, &arguments, name)
            .map_err(compiler_diagnostic)?
            .try_as_basic_value()
            .basic()
            .ok_or_else(|| Diagnostic::new(span.clone(), "Lift delegate has no result"))
    }

    /// Calls one element's or alternative's `Eq.eq` delegate and reads its
    /// `Bool` result as an `i1`.
    fn emit_equality_delegate(
        &self,
        delegate: &DebugDelegate,
        left: BasicValueEnum<'context>,
        right: BasicValueEnum<'context>,
        name: &str,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<inkwell::values::IntValue<'context>> {
        let arguments = self.backend.build_trait_arguments(
            &delegate.callee_type,
            &[left, right],
            span.clone(),
        )?;
        let callee = self.planned_function(&delegate.callee, span)?;
        let compared = self
            .backend
            .builder
            .build_direct_call(callee, &arguments, name)
            .map_err(compiler_diagnostic)?
            .try_as_basic_value()
            .basic()
            .ok_or_else(|| Diagnostic::new(span.clone(), "equality delegate has no result"))?;
        let BasicValueEnum::StructValue(compared) = compared else {
            return Err(Diagnostic::new(
                span.clone(),
                "equality delegate has an invalid Bool representation",
            ));
        };
        let tag = self.backend.build_sum_tag(compared, "equality.tag")?;
        self.backend
            .build_sum_tag_compare(tag, crate::codegen::ir::BOOL_TRUE_TAG, "equality.equal")
    }

    /// Wraps a structural equality's `i1` outcome as the method's `Bool`
    /// result, negating it for `Eq.ne`.
    fn emit_equality_result(
        &self,
        mut equal: inkwell::values::IntValue<'context>,
        negate: bool,
        plan: &StructuralMethodPlan,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<BasicValueEnum<'context>> {
        if negate {
            equal = self
                .backend
                .builder
                .build_not(equal, "equality.negated")
                .map_err(compiler_diagnostic)?;
        }
        value_as_basic(
            self.backend.build_bool_value(
                equal,
                self.backend
                    .compile_type(&plan.callable_type.result)?
                    .into_struct_type(),
                span.clone(),
            )?,
        )
        .ok_or_else(|| Diagnostic::new(span.clone(), "equality result is not first-class"))
    }

    /// Inject through the alternative's recorded coercion plan; the emitter
    /// never plans the injection itself.
    fn emit_structural_alternative(
        &mut self,
        value: BasicValueEnum<'context>,
        alternative: &crate::SumAlternative,
        result: &CheckedType,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<BasicValueEnum<'context>> {
        value_as_basic(self.emit_coercion(
            value.as_any_value_enum(),
            &alternative.alternative,
            result,
            &alternative.coercion_plan,
            span,
        )?)
        .ok_or_else(|| Diagnostic::new(span.clone(), "iterator step is not first-class"))
    }

    pub(super) fn emit_structural_body(
        &mut self,
        ordinal: ArtifactOrdinal,
        plan: &StructuralMethodPlan,
        span: &staple_syntax::Span,
    ) -> CodeGenerationResult<()> {
        let function = self
            .artifacts
            .get(&ordinal)
            .and_then(|functions| functions.first())
            .copied()
            .ok_or_else(|| Diagnostic::new(span.clone(), "missing structural declaration"))?;
        let entry = self.backend.context.append_basic_block(function, "entry");
        self.backend.builder.position_at_end(entry);
        let values = self
            .backend
            .load_structural_parameters(function, &plan.callable_type)?;
        let result = match &plan.body {
            StructuralBody::ProductEquality { elements, negate } => {
                let [
                    BasicValueEnum::StructValue(left),
                    BasicValueEnum::StructValue(right),
                ] = values.as_slice()
                else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "invalid structural equality arguments",
                    ));
                };
                let failed = self
                    .backend
                    .context
                    .append_basic_block(function, "equality.failed");
                let merge = self
                    .backend
                    .context
                    .append_basic_block(function, "equality.merge");
                for (index, delegate) in elements.iter().enumerate() {
                    let left_field =
                        self.backend
                            .extract_product_element(*left, index, "equality.left")?;
                    let right_field =
                        self.backend
                            .extract_product_element(*right, index, "equality.right")?;
                    let equal = self.emit_equality_delegate(
                        delegate,
                        left_field,
                        right_field,
                        "equality.element",
                        span,
                    )?;
                    let next = self
                        .backend
                        .context
                        .append_basic_block(function, "equality.next");
                    self.backend
                        .builder
                        .build_conditional_branch(equal, next, failed)
                        .map_err(compiler_diagnostic)?;
                    self.backend.builder.position_at_end(next);
                }
                let succeeded = self
                    .backend
                    .builder
                    .get_insert_block()
                    .expect("equality body has a block");
                self.backend
                    .builder
                    .build_unconditional_branch(merge)
                    .map_err(compiler_diagnostic)?;
                self.backend.builder.position_at_end(failed);
                self.backend
                    .builder
                    .build_unconditional_branch(merge)
                    .map_err(compiler_diagnostic)?;
                self.backend.builder.position_at_end(merge);
                let condition = self
                    .backend
                    .builder
                    .build_phi(self.backend.context.bool_type(), "equality.result")
                    .map_err(compiler_diagnostic)?;
                condition.add_incoming(&[
                    (
                        &self.backend.context.bool_type().const_int(1, false),
                        succeeded,
                    ),
                    (&self.backend.context.bool_type().const_zero(), failed),
                ]);
                self.emit_equality_result(
                    condition.as_basic_value().into_int_value(),
                    *negate,
                    plan,
                    span,
                )?
            }
            StructuralBody::ProductHash { elements } => {
                let [BasicValueEnum::StructValue(value), hasher] = values.as_slice() else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "invalid structural Hash arguments",
                    ));
                };
                for (index, delegate) in elements.iter().enumerate() {
                    let field =
                        self.backend
                            .extract_product_element(*value, index, "hash.element")?;
                    self.emit_hash_delegate(delegate, field, *hasher, "hash.element", span)?;
                }
                self.structural_unit(span)?
            }
            StructuralBody::SumHash {
                alternatives,
                write_tag,
                write_tag_type,
            } => {
                let [BasicValueEnum::StructValue(value), hasher] = values.as_slice() else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "invalid structural Hash arguments",
                    ));
                };
                let Some(CheckedType::Sum(sum)) = plan.arguments.first() else {
                    return Err(Diagnostic::new(span.clone(), "invalid structural Hash sum"));
                };
                let write = write_tag
                    .instance
                    .and_then(|id| self.instances.get(&id))
                    .copied()
                    .ok_or_else(|| {
                        Diagnostic::new(span.clone(), "missing Hasher.write_usize declaration")
                    })?;
                let tag = self.backend.build_sum_tag(*value, "hash.tag")?;
                let tag = self
                    .backend
                    .builder
                    .build_int_z_extend(tag, self.backend.size_type, "hash.tag.usize")
                    .map_err(compiler_diagnostic)?;
                let arguments = self.backend.build_trait_arguments(
                    write_tag_type,
                    &[*hasher, BasicValueEnum::IntValue(tag)],
                    span.clone(),
                )?;
                self.backend
                    .builder
                    .build_direct_call(write, &arguments, "hash.tag.write")
                    .map_err(compiler_diagnostic)?;
                let (merge, cases) =
                    self.backend
                        .begin_debug_sum(*value, alternatives.len(), span.clone())?;
                for (index, delegate) in alternatives.iter().enumerate() {
                    self.backend.builder.position_at_end(cases[index]);
                    let payload =
                        self.backend
                            .extract_sum_alternative(*value, sum, index, span.clone())?;
                    self.emit_hash_delegate(delegate, payload, *hasher, "hash.alternative", span)?;
                    self.backend
                        .builder
                        .build_unconditional_branch(merge)
                        .map_err(compiler_diagnostic)?;
                }
                self.backend.builder.position_at_end(merge);
                self.structural_unit(span)?
            }
            StructuralBody::SumEquality {
                alternatives,
                negate,
            } => {
                let [
                    BasicValueEnum::StructValue(left),
                    BasicValueEnum::StructValue(right),
                ] = values.as_slice()
                else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "invalid structural equality arguments",
                    ));
                };
                let Some(CheckedType::Sum(sum)) = plan.arguments.first() else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "invalid structural equality sum",
                    ));
                };
                let left_tag = self.backend.build_sum_tag(*left, "equality.left.tag")?;
                let right_tag = self.backend.build_sum_tag(*right, "equality.right.tag")?;
                let same_tag = self
                    .backend
                    .builder
                    .build_int_compare(
                        inkwell::IntPredicate::EQ,
                        left_tag,
                        right_tag,
                        "equality.same_tag",
                    )
                    .map_err(compiler_diagnostic)?;
                let differing = self
                    .backend
                    .builder
                    .get_insert_block()
                    .expect("equality body has a block");
                let dispatch = self
                    .backend
                    .context
                    .append_basic_block(function, "equality.dispatch");
                let merge = self
                    .backend
                    .context
                    .append_basic_block(function, "equality.merge");
                self.backend
                    .builder
                    .build_conditional_branch(same_tag, dispatch, merge)
                    .map_err(compiler_diagnostic)?;
                self.backend.builder.position_at_end(dispatch);
                let (unknown_tag, cases) =
                    self.backend
                        .begin_debug_sum(*left, alternatives.len(), span.clone())?;
                let mut incoming = vec![(self.backend.context.bool_type().const_zero(), differing)];
                for (index, delegate) in alternatives.iter().enumerate() {
                    self.backend.builder.position_at_end(cases[index]);
                    let left_payload =
                        self.backend
                            .extract_sum_alternative(*left, sum, index, span.clone())?;
                    let right_payload =
                        self.backend
                            .extract_sum_alternative(*right, sum, index, span.clone())?;
                    let equal = self.emit_equality_delegate(
                        delegate,
                        left_payload,
                        right_payload,
                        "equality.alternative",
                        span,
                    )?;
                    let compared = self
                        .backend
                        .builder
                        .get_insert_block()
                        .expect("equality case has a block");
                    self.backend
                        .builder
                        .build_unconditional_branch(merge)
                        .map_err(compiler_diagnostic)?;
                    incoming.push((equal, compared));
                }
                self.backend.builder.position_at_end(unknown_tag);
                self.backend
                    .builder
                    .build_unreachable()
                    .map_err(compiler_diagnostic)?;
                self.backend.builder.position_at_end(merge);
                let condition = self
                    .backend
                    .builder
                    .build_phi(self.backend.context.bool_type(), "equality.result")
                    .map_err(compiler_diagnostic)?;
                for (value, block) in &incoming {
                    condition.add_incoming(&[(value, *block)]);
                }
                self.emit_equality_result(
                    condition.as_basic_value().into_int_value(),
                    *negate,
                    plan,
                    span,
                )?
            }
            StructuralBody::ProductDefault { elements } => {
                let mut fields = Vec::with_capacity(elements.len());
                for delegate in elements {
                    let arguments = self.backend.build_trait_arguments(
                        &delegate.callee_type,
                        &[],
                        span.clone(),
                    )?;
                    let callee = self.planned_function(&delegate.callee, span)?;
                    fields.push(
                        self.backend
                            .builder
                            .build_direct_call(callee, &arguments, "default.element")
                            .map_err(compiler_diagnostic)?
                            .try_as_basic_value()
                            .basic()
                            .ok_or_else(|| {
                                Diagnostic::new(span.clone(), "default delegate has no result")
                            })?,
                    );
                }
                match crate::product_representation(structural_argument(plan, span)?) {
                    _ if fields.is_empty() => self.structural_unit(span)?,
                    Some(product) => {
                        self.backend
                            .build_checked_product_value(product, &fields, span.clone())?
                    }
                    None => {
                        return Err(Diagnostic::new(
                            span.clone(),
                            "structural Default target is not a product",
                        ));
                    }
                }
            }
            StructuralBody::ProductDebug { steps, write } => {
                let [BasicValueEnum::StructValue(value), formatter] = values.as_slice() else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "invalid structural Debug arguments",
                    ));
                };
                let write = write
                    .instance
                    .and_then(|id| self.instances.get(&id))
                    .copied()
                    .ok_or_else(|| {
                        Diagnostic::new(span.clone(), "missing Formatter.write declaration")
                    })?;
                for step in steps {
                    match step {
                        DebugStep::Write(literal) => self.backend.build_formatter_write_literal(
                            write,
                            *formatter,
                            literal,
                            span.clone(),
                        )?,
                        DebugStep::Element { index, delegate } => {
                            let field = self.backend.extract_product_element(
                                *value,
                                *index,
                                "debug.element",
                            )?;
                            self.emit_debug_delegate(
                                delegate,
                                field,
                                *formatter,
                                "debug.fmt",
                                span,
                            )?;
                        }
                    }
                }
                self.structural_unit(span)?
            }
            StructuralBody::SumDebug { alternatives } => {
                let [BasicValueEnum::StructValue(value), formatter] = values.as_slice() else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "invalid structural Debug arguments",
                    ));
                };
                let Some(CheckedType::Sum(sum)) = plan.arguments.first() else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "invalid structural Debug sum",
                    ));
                };
                let (merge, cases) =
                    self.backend
                        .begin_debug_sum(*value, alternatives.len(), span.clone())?;
                for (index, delegate) in alternatives.iter().enumerate() {
                    self.backend.builder.position_at_end(cases[index]);
                    let payload =
                        self.backend
                            .extract_sum_alternative(*value, sum, index, span.clone())?;
                    self.emit_debug_delegate(delegate, payload, *formatter, "debug.sum.fmt", span)?;
                    self.backend
                        .builder
                        .build_unconditional_branch(merge)
                        .map_err(compiler_diagnostic)?;
                }
                self.backend.builder.position_at_end(merge);
                self.structural_unit(span)?
            }
            StructuralBody::ProductLift {
                steps,
                begin,
                begin_type,
                append,
                append_type,
                finish,
                finish_type,
            } => {
                // A unary method's product parameter arrives as its elements.
                let instance = |planned: &crate::PlannedInstance, name: &str| {
                    planned
                        .instance
                        .and_then(|id| self.instances.get(&id))
                        .copied()
                        .ok_or_else(|| {
                            Diagnostic::new(span.clone(), format!("missing {name} declaration"))
                        })
                };
                let begin = instance(begin, "std.syntax.__lift_begin")?;
                let append = instance(append, "std.syntax.__lift_append")?;
                let finish = instance(finish, "std.syntax.__lift_finish")?;
                let empty = self.backend.build_string_literal("").into();
                let arguments =
                    self.backend
                        .build_trait_arguments(begin_type, &[empty], span.clone())?;
                let mut text = self
                    .backend
                    .builder
                    .build_direct_call(begin, &arguments, "lift.begin")
                    .map_err(compiler_diagnostic)?
                    .try_as_basic_value()
                    .basic()
                    .ok_or_else(|| Diagnostic::new(span.clone(), "Lift begin has no result"))?;
                let mut pending = String::new();
                for step in steps {
                    match step {
                        DebugStep::Write(literal) => pending.push_str(literal),
                        DebugStep::Element { index, delegate } => {
                            let field = *values.get(*index).ok_or_else(|| {
                                Diagnostic::new(span.clone(), "invalid structural Lift arguments")
                            })?;
                            let expression =
                                self.emit_lift_delegate(delegate, field, "lift.element", span)?;
                            let literal = self
                                .backend
                                .build_string_literal(&std::mem::take(&mut pending))
                                .into();
                            let arguments = self.backend.build_trait_arguments(
                                append_type,
                                &[text, literal, expression],
                                span.clone(),
                            )?;
                            text = self
                                .backend
                                .builder
                                .build_direct_call(append, &arguments, "lift.append")
                                .map_err(compiler_diagnostic)?
                                .try_as_basic_value()
                                .basic()
                                .ok_or_else(|| {
                                    Diagnostic::new(span.clone(), "Lift append has no result")
                                })?;
                        }
                    }
                }
                let literal = self.backend.build_string_literal(&pending).into();
                let arguments =
                    self.backend
                        .build_trait_arguments(finish_type, &[text, literal], span.clone())?;
                self.backend
                    .builder
                    .build_direct_call(finish, &arguments, "lift.finish")
                    .map_err(compiler_diagnostic)?
                    .try_as_basic_value()
                    .basic()
                    .ok_or_else(|| Diagnostic::new(span.clone(), "Lift finish has no result"))?
            }
            StructuralBody::SumLift { alternatives } => {
                let [BasicValueEnum::StructValue(value)] = values.as_slice() else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "invalid structural Lift arguments",
                    ));
                };
                let Some(CheckedType::Sum(sum)) = plan.arguments.first() else {
                    return Err(Diagnostic::new(span.clone(), "invalid structural Lift sum"));
                };
                let merge = self
                    .backend
                    .context
                    .append_basic_block(function, "lift.merge");
                let (unknown_tag, cases) =
                    self.backend
                        .begin_debug_sum(*value, alternatives.len(), span.clone())?;
                let mut incoming = Vec::with_capacity(alternatives.len());
                for (index, delegate) in alternatives.iter().enumerate() {
                    self.backend.builder.position_at_end(cases[index]);
                    let payload =
                        self.backend
                            .extract_sum_alternative(*value, sum, index, span.clone())?;
                    let expression =
                        self.emit_lift_delegate(delegate, payload, "lift.alternative", span)?;
                    let lifted = self
                        .backend
                        .builder
                        .get_insert_block()
                        .expect("Lift case has a block");
                    self.backend
                        .builder
                        .build_unconditional_branch(merge)
                        .map_err(compiler_diagnostic)?;
                    incoming.push((expression, lifted));
                }
                self.backend.builder.position_at_end(unknown_tag);
                self.backend
                    .builder
                    .build_unreachable()
                    .map_err(compiler_diagnostic)?;
                self.backend.builder.position_at_end(merge);
                let Some((first, _)) = incoming.first() else {
                    return Err(Diagnostic::new(span.clone(), "structural Lift of an empty sum"));
                };
                let result = self
                    .backend
                    .builder
                    .build_phi(first.get_type(), "lift.result")
                    .map_err(compiler_diagnostic)?;
                for (expression, block) in &incoming {
                    result.add_incoming(&[(expression, *block)]);
                }
                result.as_basic_value()
            }
            StructuralBody::IndexSwitch { elements, output } => {
                let [
                    BasicValueEnum::StructValue(value),
                    BasicValueEnum::IntValue(position),
                ] = values.as_slice()
                else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "invalid structural Index arguments",
                    ));
                };
                let crate::codegen::ir::StructuralIndexBlocks {
                    output_type,
                    slot,
                    merge,
                    cases,
                } = self.backend.begin_structural_index(
                    *position,
                    elements.len(),
                    output,
                    span.clone(),
                )?;
                for element in elements {
                    self.backend.builder.position_at_end(cases[element.index].1);
                    let field = self.backend.extract_product_element(
                        *value,
                        element.index,
                        "index.field",
                    )?;
                    let field = self.emit_coercion(
                        field.as_any_value_enum(),
                        &element.element,
                        output,
                        &element.coercion_plan,
                        span,
                    )?;
                    self.backend
                        .builder
                        .build_store(
                            slot,
                            value_as_basic(field).ok_or_else(|| {
                                Diagnostic::new(span.clone(), "indexed field is not first-class")
                            })?,
                        )
                        .map_err(compiler_diagnostic)?;
                    self.backend
                        .builder
                        .build_unconditional_branch(merge)
                        .map_err(compiler_diagnostic)?;
                }
                self.backend.builder.position_at_end(merge);
                self.backend
                    .builder
                    .build_load(output_type, slot, "index.value")
                    .map_err(compiler_diagnostic)?
            }
            StructuralBody::IndexLoad { length, output, .. } => {
                let [value, BasicValueEnum::IntValue(position)] = values.as_slice() else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "invalid structural Index arguments",
                    ));
                };
                let pointer = self
                    .backend
                    .entry_builder()
                    .build_alloca(
                        self.backend
                            .compile_type(structural_argument(plan, span)?)?,
                        "index.product",
                    )
                    .map_err(compiler_diagnostic)?;
                self.backend
                    .builder
                    .build_store(pointer, *value)
                    .map_err(compiler_diagnostic)?;
                self.backend.build_index_load(
                    pointer,
                    *position,
                    self.backend.size_type.const_int(*length as u64, false),
                    output,
                    span.clone(),
                )?
            }
            StructuralBody::DerefIndexLoad { length, output, .. } => {
                let [
                    BasicValueEnum::PointerValue(pointer),
                    BasicValueEnum::IntValue(position),
                ] = values.as_slice()
                else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "invalid structural DerefIndex arguments",
                    ));
                };
                self.backend.build_index_load(
                    *pointer,
                    *position,
                    self.backend.size_type.const_int(*length as u64, false),
                    output,
                    span.clone(),
                )?
            }
            StructuralBody::MutateReplace {
                element,
                length,
                drop_previous,
            } => {
                let [
                    BasicValueEnum::PointerValue(pointer),
                    BasicValueEnum::IntValue(position),
                    replacement,
                ] = values.as_slice()
                else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "invalid structural MutateIndex arguments",
                    ));
                };
                let element_type = self.backend.compile_type(element)?;
                let slot = self.backend.build_index_pointer(
                    *pointer,
                    *position,
                    self.backend.size_type.const_int(*length as u64, false),
                    element_type,
                    span.clone(),
                )?;
                if let Some(glue) = drop_previous {
                    let old = self
                        .backend
                        .builder
                        .build_load(element_type, slot, "index.old")
                        .map_err(compiler_diagnostic)?;
                    self.emit_drop_glue(old, self.planned_drop_glue(glue, span)?, span)?;
                }
                self.backend
                    .builder
                    .build_store(slot, *replacement)
                    .map_err(compiler_diagnostic)?;
                self.structural_unit(span)?
            }
            StructuralBody::DerefDelegate { payload, delegate } => {
                let mut values = values;
                let Some(BasicValueEnum::PointerValue(target)) = values.first().copied() else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "invalid structural dereference arguments",
                    ));
                };
                let (pointer, name) = match plan.structural {
                    crate::StructuralTraitMethod::DerefIndex => {
                        let pointer = target;
                        values[0] = self
                            .backend
                            .builder
                            .build_load(self.backend.compile_type(payload)?, pointer, "deref.value")
                            .map_err(compiler_diagnostic)?;
                        (None, "index.deref")
                    }
                    crate::StructuralTraitMethod::DerefMutateIndex => {
                        let reference = self
                            .backend
                            .builder
                            .build_load(
                                self.backend
                                    .compile_type(structural_argument(plan, span)?)?,
                                target,
                                "mutation.target",
                            )
                            .map_err(compiler_diagnostic)?;
                        (Some(reference), "mutate_index.deref")
                    }
                    other @ (crate::StructuralTraitMethod::Equality
                    | crate::StructuralTraitMethod::Hash
                    | crate::StructuralTraitMethod::Default
                    | crate::StructuralTraitMethod::Display
                    | crate::StructuralTraitMethod::Debug
                    | crate::StructuralTraitMethod::Lift
                    | crate::StructuralTraitMethod::Index
                    | crate::StructuralTraitMethod::MutateIndex
                    | crate::StructuralTraitMethod::IntoIterator
                    | crate::StructuralTraitMethod::Iterator) => {
                        return Err(Diagnostic::new(
                            span.clone(),
                            format!("invalid dereference plan {other:?}"),
                        ));
                    }
                };
                if let Some(pointer) = pointer {
                    values[0] = pointer;
                }
                let arguments = self.backend.build_trait_arguments(
                    &delegate.callee_type,
                    &values,
                    span.clone(),
                )?;
                let function = self.planned_function(&delegate.callee, span)?;
                self.backend
                    .builder
                    .build_direct_call(function, &arguments, name)
                    .map_err(compiler_diagnostic)?
                    .try_as_basic_value()
                    .basic()
                    .ok_or_else(|| {
                        Diagnostic::new(span.clone(), "trait method result is not first-class")
                    })?
            }
            StructuralBody::IntoIterator { source, iterator } => {
                let cursor = self.backend.size_type.const_zero();
                let source_value = if let Some(product) = crate::product_representation(source) {
                    self.backend
                        .build_checked_product_value(product, &values, span.clone())?
                } else {
                    self.backend.build_product_value(&values, span.clone())?
                };
                if let Some(product) = crate::product_representation(iterator) {
                    self.backend.build_checked_product_value(
                        product,
                        &[source_value, cursor.into()],
                        span.clone(),
                    )?
                } else {
                    self.backend
                        .build_product_value(&[source_value, cursor.into()], span.clone())?
                }
            }
            StructuralBody::Next {
                elements,
                iterator,
                item,
                result,
                done,
                yield_,
                ..
            } => {
                let [
                    product @ BasicValueEnum::StructValue(product_value),
                    BasicValueEnum::IntValue(cursor),
                ] = values.as_slice()
                else {
                    return Err(Diagnostic::new(
                        span.clone(),
                        "invalid structural Iterator arguments",
                    ));
                };
                let crate::codegen::ir::StructuralNextBlocks {
                    result_type,
                    slot,
                    done: done_block,
                    dispatch,
                    unreachable,
                    merge,
                } = self
                    .backend
                    .begin_structural_next(*cursor, elements.len(), result)?;
                self.backend.builder.position_at_end(done_block);
                let iter_value = if let Some(product_type) = crate::product_representation(iterator)
                {
                    self.backend.build_checked_product_value(
                        product_type,
                        &[*product, (*cursor).into()],
                        span.clone(),
                    )?
                } else {
                    self.backend
                        .build_product_value(&[*product, (*cursor).into()], span.clone())?
                };
                let done_value =
                    self.emit_structural_alternative(iter_value, done, result, span)?;
                self.backend
                    .builder
                    .build_store(slot, done_value)
                    .map_err(compiler_diagnostic)?;
                self.backend
                    .builder
                    .build_unconditional_branch(merge)
                    .map_err(compiler_diagnostic)?;
                self.backend.builder.position_at_end(dispatch);
                let cases =
                    self.backend
                        .begin_next_dispatch(*cursor, elements.len(), unreachable)?;
                for element in elements {
                    self.backend.builder.position_at_end(cases[element.index].1);
                    let field = self.backend.extract_product_element(
                        *product_value,
                        element.index,
                        "next.field",
                    )?;
                    let field = self.emit_coercion(
                        field.as_any_value_enum(),
                        &element.element,
                        item,
                        &element.coercion_plan,
                        span,
                    )?;
                    let field = value_as_basic(field).ok_or_else(|| {
                        Diagnostic::new(span.clone(), "iterated field is not first-class")
                    })?;
                    let next_index = self
                        .backend
                        .size_type
                        .const_int((element.index + 1) as u64, false);
                    let next_iter =
                        if let Some(product_type) = crate::product_representation(iterator) {
                            self.backend.build_checked_product_value(
                                product_type,
                                &[*product, next_index.into()],
                                span.clone(),
                            )?
                        } else {
                            self.backend
                                .build_product_value(&[*product, next_index.into()], span.clone())?
                        };
                    let yielded = if let Some(product_type) =
                        crate::product_representation(&yield_.alternative)
                    {
                        self.backend.build_checked_product_value(
                            product_type,
                            &[field, next_iter],
                            span.clone(),
                        )?
                    } else {
                        self.backend
                            .build_product_value(&[field, next_iter], span.clone())?
                    };
                    let yielded =
                        self.emit_structural_alternative(yielded, yield_, result, span)?;
                    self.backend
                        .builder
                        .build_store(slot, yielded)
                        .map_err(compiler_diagnostic)?;
                    self.backend
                        .builder
                        .build_unconditional_branch(merge)
                        .map_err(compiler_diagnostic)?;
                }
                self.backend.builder.position_at_end(merge);
                self.backend
                    .builder
                    .build_load(result_type, slot, "next.value")
                    .map_err(compiler_diagnostic)?
            }
            StructuralBody::Unexpanded => {
                return Err(Diagnostic::new(
                    span.clone(),
                    "structural artifact plan is unexpanded",
                ));
            }
        };
        self.backend
            .builder
            .build_return(Some(&result))
            .map_err(compiler_diagnostic)?;
        Ok(())
    }
}
