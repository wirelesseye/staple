//! NaNs that are the same on every compiler host, for code that computes a
//! constant.
//!
//! Hardware disagrees about NaNs: x86-64 produces a negative quiet NaN where
//! arm64 produces a positive one, and LLVM promises neither a NaN's sign nor
//! its payload. While a constant is computed, each float operation's NaN
//! result is replaced by the one the language reference names:
//!
//! - a NaN operand propagates quieted, with its sign and payload, and the
//!   leftmost NaN operand wins;
//! - a NaN produced from non-NaN operands is the positive quiet NaN.
//!
//! Each check is guarded by the library's constant switch, so the same object
//! code also runs macros, which keep the host's NaNs.
use inkwell::FloatPredicate;
use inkwell::values::{FloatValue, IntValue};

use super::{Backend, CodeGenerationResult, compiler_diagnostic};
use crate::FloatType;

impl<'program, 'context> Backend<'program, 'context> {
    /// The bit width, quiet bit and positive quiet NaN of `float`.
    fn nan_layout(float: FloatType) -> (u32, u64, u64) {
        match float {
            FloatType::F32 => (32, 1 << 22, 0x7FC0_0000),
            FloatType::F64 => (64, 1 << 51, 0x7FF8_0000_0000_0000),
        }
    }

    fn nan_int_type(&self, width: u32) -> inkwell::types::IntType<'context> {
        if width == 32 {
            self.context.i32_type()
        } else {
            self.context.i64_type()
        }
    }

    fn float_is_nan(
        &self,
        value: FloatValue<'context>,
    ) -> CodeGenerationResult<IntValue<'context>> {
        self.builder
            .build_float_compare(FloatPredicate::UNO, value, value, "nan.is")
            .map_err(compiler_diagnostic)
    }

    fn float_bits(
        &self,
        float: FloatType,
        value: FloatValue<'context>,
    ) -> CodeGenerationResult<IntValue<'context>> {
        let (width, _, _) = Self::nan_layout(float);
        self.builder
            .build_bit_cast(value, self.nan_int_type(width), "nan.bits")
            .map_err(compiler_diagnostic)
            .map(|bits| bits.into_int_value())
    }

    fn float_from_nan_bits(
        &self,
        float: FloatType,
        bits: IntValue<'context>,
    ) -> CodeGenerationResult<FloatValue<'context>> {
        self.builder
            .build_bit_cast(bits, self.compile_float_type(float), "nan.value")
            .map_err(compiler_diagnostic)
            .map(|value| value.into_float_value())
    }

    /// `value` with its quiet bit set, keeping its sign and payload.
    fn quieted(
        &self,
        float: FloatType,
        value: FloatValue<'context>,
    ) -> CodeGenerationResult<FloatValue<'context>> {
        let (width, quiet, _) = Self::nan_layout(float);
        let bits = self.float_bits(float, value)?;
        let bits = self
            .builder
            .build_or(
                bits,
                self.nan_int_type(width).const_int(quiet, false),
                "nan.quiet",
            )
            .map_err(compiler_diagnostic)?;
        self.float_from_nan_bits(float, bits)
    }

    fn select_float(
        &self,
        condition: IntValue<'context>,
        then: FloatValue<'context>,
        otherwise: FloatValue<'context>,
    ) -> CodeGenerationResult<FloatValue<'context>> {
        self.builder
            .build_select(condition, then, otherwise, "nan.select")
            .map_err(compiler_diagnostic)
            .map(|value| value.into_float_value())
    }

    /// The NaN an operation over `operands` gives while a constant is
    /// computed: the leftmost NaN operand, quieted, or the positive quiet NaN.
    fn propagated_nan(
        &self,
        float: FloatType,
        operands: &[FloatValue<'context>],
    ) -> CodeGenerationResult<FloatValue<'context>> {
        let (width, _, canonical) = Self::nan_layout(float);
        let mut nan =
            self.float_from_nan_bits(float, self.nan_int_type(width).const_int(canonical, false))?;
        for operand in operands.iter().rev() {
            let is_nan = self.float_is_nan(*operand)?;
            let quieted = self.quieted(float, *operand)?;
            nan = self.select_float(is_nan, quieted, nan)?;
        }
        Ok(nan)
    }

    /// `result`, or what `replace` computes when `condition` holds. The
    /// replacement is a cold block of its own, so the common path costs a
    /// compare and a branch.
    fn replace_when(
        &self,
        condition: IntValue<'context>,
        result: FloatValue<'context>,
        replace: impl FnOnce(&Self) -> CodeGenerationResult<FloatValue<'context>>,
    ) -> CodeGenerationResult<FloatValue<'context>> {
        let current = self.builder.get_insert_block().ok_or_else(|| {
            super::Diagnostic::new(super::Span::Compiler, "NaN check has no block")
        })?;
        let function = current.get_parent().ok_or_else(|| {
            super::Diagnostic::new(super::Span::Compiler, "NaN check has no function")
        })?;
        let fix = self.context.append_basic_block(function, "nan.fix");
        let done = self.context.append_basic_block(function, "nan.done");
        let branch = self
            .builder
            .build_conditional_branch(condition, fix, done)
            .map_err(compiler_diagnostic)?;
        let weights = self.context.metadata_node(&[
            self.context.metadata_string("branch_weights").into(),
            self.context.i32_type().const_int(1, false).into(),
            self.context.i32_type().const_int(1 << 20, false).into(),
        ]);
        branch
            .set_metadata(weights, self.context.get_kind_id("prof"))
            .map_err(|error| super::Diagnostic::new(super::Span::Compiler, error.to_string()))?;
        self.builder.position_at_end(fix);
        let replaced = replace(self)?;
        let fixed = self.builder.get_insert_block().unwrap_or(fix);
        self.builder
            .build_unconditional_branch(done)
            .map_err(compiler_diagnostic)?;
        self.builder.position_at_end(done);
        let phi = self
            .builder
            .build_phi(result.get_type(), "nan.result")
            .map_err(compiler_diagnostic)?;
        phi.add_incoming(&[(&result, current), (&replaced, fixed)]);
        Ok(phi.as_basic_value().into_float_value())
    }

    fn both(
        &self,
        left: IntValue<'context>,
        right: IntValue<'context>,
    ) -> CodeGenerationResult<IntValue<'context>> {
        self.builder
            .build_and(left, right, "nan.replace")
            .map_err(compiler_diagnostic)
    }

    /// Replaces a NaN `result` of an operation over `operands` with the
    /// reference's NaN when `enabled` (the constant switch) is on.
    pub(crate) fn build_constant_nan(
        &self,
        float: FloatType,
        result: FloatValue<'context>,
        operands: &[FloatValue<'context>],
        enabled: IntValue<'context>,
    ) -> CodeGenerationResult<FloatValue<'context>> {
        let is_nan = self.float_is_nan(result)?;
        let condition = self.both(enabled, is_nan)?;
        self.replace_when(condition, result, |backend| {
            backend.propagated_nan(float, operands)
        })
    }

    /// `min` or `max` while a constant is computed: a NaN operand is ignored,
    /// as the reference says, and two NaNs give the left one, quieted. LLVM's
    /// `minnum` and `maxnum` don't ignore a signaling NaN on every host.
    pub(crate) fn build_constant_min_max(
        &self,
        float: FloatType,
        result: FloatValue<'context>,
        left: FloatValue<'context>,
        right: FloatValue<'context>,
        enabled: IntValue<'context>,
    ) -> CodeGenerationResult<FloatValue<'context>> {
        let unordered = self
            .builder
            .build_float_compare(FloatPredicate::UNO, left, right, "nan.either")
            .map_err(compiler_diagnostic)?;
        let condition = self.both(enabled, unordered)?;
        self.replace_when(condition, result, |backend| {
            let left_nan = backend.float_is_nan(left)?;
            let right_nan = backend.float_is_nan(right)?;
            let both = backend.propagated_nan(float, &[left, right])?;
            let when_left_nan = backend.select_float(right_nan, both, right)?;
            backend.select_float(left_nan, when_left_nan, left)
        })
    }

    /// Converts a NaN between `F32` and `F64` while a constant is computed:
    /// the sign and the payload's leading bits carry over, quieted, as both
    /// arm64 and x86-64 convert, which LLVM does not promise.
    pub(crate) fn build_constant_nan_conversion(
        &self,
        from: FloatType,
        to: FloatType,
        value: FloatValue<'context>,
        converted: FloatValue<'context>,
        enabled: IntValue<'context>,
    ) -> CodeGenerationResult<FloatValue<'context>> {
        if from == to {
            return Ok(converted);
        }
        let is_nan = self.float_is_nan(value)?;
        let condition = self.both(enabled, is_nan)?;
        self.replace_when(condition, converted, |backend| {
            backend.converted_nan(from, to, value)
        })
    }

    /// The bits of the NaN `value`, of type `from`, converted to `to`.
    fn converted_nan(
        &self,
        from: FloatType,
        to: FloatType,
        value: FloatValue<'context>,
    ) -> CodeGenerationResult<FloatValue<'context>> {
        let (from_width, _, _) = Self::nan_layout(from);
        let (to_width, _, canonical) = Self::nan_layout(to);
        let wide = self.context.i64_type();
        let bits = self.float_bits(from, value)?;
        let bits = self
            .builder
            .build_int_z_extend_or_bit_cast(bits, wide, "nan.wide")
            .map_err(compiler_diagnostic)?;
        let sign = self
            .builder
            .build_right_shift(
                bits,
                wide.const_int(u64::from(from_width - 1), false),
                false,
                "nan.sign",
            )
            .map_err(compiler_diagnostic)?;
        let sign = self
            .builder
            .build_left_shift(
                sign,
                wide.const_int(u64::from(to_width - 1), false),
                "nan.sign.moved",
            )
            .map_err(compiler_diagnostic)?;
        // The 22 payload bits below `F32`'s quiet bit line up with the top of
        // `F64`'s 51, 29 bits higher.
        let payload = match from {
            FloatType::F32 => {
                let payload = self
                    .builder
                    .build_and(bits, wide.const_int((1 << 22) - 1, false), "nan.payload")
                    .map_err(compiler_diagnostic)?;
                self.builder
                    .build_left_shift(payload, wide.const_int(29, false), "nan.payload.moved")
                    .map_err(compiler_diagnostic)?
            }
            FloatType::F64 => {
                let payload = self
                    .builder
                    .build_right_shift(bits, wide.const_int(29, false), false, "nan.payload.moved")
                    .map_err(compiler_diagnostic)?;
                self.builder
                    .build_and(payload, wide.const_int((1 << 22) - 1, false), "nan.payload")
                    .map_err(compiler_diagnostic)?
            }
        };
        let nan = self
            .builder
            .build_or(sign, payload, "nan.signed")
            .map_err(compiler_diagnostic)?;
        let nan = self
            .builder
            .build_or(nan, wide.const_int(canonical, false), "nan.converted")
            .map_err(compiler_diagnostic)?;
        let nan = self
            .builder
            .build_int_truncate_or_bit_cast(nan, self.nan_int_type(to_width), "nan.narrow")
            .map_err(compiler_diagnostic)?;
        self.float_from_nan_bits(to, nan)
    }
}
