//! Backend-local LLVM instruction primitives.
//!
//! Small IR constructs the emitter uses: GC allocation, finalizer and root
//! registration, traps, unit values, and the byte helpers the UTF-8 validator
//! uses. Nothing here consults checked-program queries.

use crate::lower::internal_invariant;
use inkwell::{
    AddressSpace,
    basic_block::BasicBlock,
    types::{BasicType, BasicTypeEnum, StructType},
    values::{AnyValue, AnyValueEnum, BasicValueEnum, FunctionValue, IntValue, PointerValue},
};

use super::{Backend, CodeGenerationResult, Diagnostic, Span, compiler_diagnostic};

/// The tag of `True` in the `Bool` sum; `False` is tag 0.
pub(crate) const BOOL_TRUE_TAG: usize = 1;
/// The file a caller location names when the caller is not known.
pub(crate) const UNKNOWN_CALLER_FILE: &str = "<unknown>";

impl<'program, 'context> Backend<'program, 'context> {
    /// Registers a GC heap region `[pointer, pointer + size)` as a root.
    pub(crate) fn register_gc_root_region(
        &self,
        pointer: inkwell::values::PointerValue<'context>,
        size: u64,
        span: Span,
    ) -> CodeGenerationResult<()> {
        let register = self
            .llvm_module
            .get_function("__staple_gc_register_root")
            .ok_or_else(|| {
                internal_invariant(
                    staple_syntax::Span::Compiler,
                    "GC root registration runtime is linked before emission",
                )
            })?;
        self.builder
            .build_direct_call(
                register,
                &[pointer.into(), self.size_type.const_int(size, false).into()],
                "",
            )
            .map(|_| ())
            .map_err(|error| Diagnostic::new(span, error.to_string()))
    }

    /// Allocates `size` bytes from the GC heap.
    pub(crate) fn build_gc_allocation(
        &self,
        size: inkwell::values::IntValue<'context>,
        name: &str,
        span: Span,
    ) -> CodeGenerationResult<inkwell::values::PointerValue<'context>> {
        let allocator = self
            .llvm_module
            .get_function("__staple_gc_alloc")
            .unwrap_or_else(|| {
                let function_type = self
                    .context
                    .ptr_type(AddressSpace::default())
                    .fn_type(&[self.size_type.into()], false);
                self.llvm_module
                    .add_function("__staple_gc_alloc", function_type, None)
            });
        let pointer = self
            .builder
            .build_direct_call(allocator, &[size.into()], name)
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?
            .try_as_basic_value()
            .unwrap_basic()
            .into_pointer_value();
        Ok(pointer)
    }

    /// Allocates `size` bytes from the GC heap for a library `MemLayout`,
    /// trapping unless `align` is a power of two the collector guarantees.
    pub(crate) fn build_gc_layout_allocation(
        &self,
        size: IntValue<'context>,
        align: IntValue<'context>,
        span: Span,
    ) -> CodeGenerationResult<PointerValue<'context>> {
        let supported = super::runtime::gc_payload_alignment(self.context, &self.target_data);
        let too_aligned = self
            .builder
            .build_int_compare(
                inkwell::IntPredicate::UGT,
                align,
                self.size_type.const_int(supported, false),
                "layout.align.unsupported",
            )
            .map_err(compiler_diagnostic)?;
        let zero = self
            .builder
            .build_int_compare(
                inkwell::IntPredicate::EQ,
                align,
                self.size_type.const_zero(),
                "layout.align.zero",
            )
            .map_err(compiler_diagnostic)?;
        let below = self
            .builder
            .build_int_sub(
                align,
                self.size_type.const_int(1, false),
                "layout.align.decrement",
            )
            .map_err(compiler_diagnostic)?;
        let mask = self
            .builder
            .build_and(below, align, "layout.align.mask")
            .map_err(compiler_diagnostic)?;
        let not_power_of_two = self
            .builder
            .build_int_compare(
                inkwell::IntPredicate::NE,
                mask,
                self.size_type.const_zero(),
                "layout.align.not_power_of_two",
            )
            .map_err(compiler_diagnostic)?;
        let invalid = self
            .builder
            .build_or(too_aligned, zero, "layout.align.invalid")
            .map_err(compiler_diagnostic)?;
        let invalid = self
            .builder
            .build_or(invalid, not_power_of_two, "layout.align.invalid")
            .map_err(compiler_diagnostic)?;
        self.build_trap_if(invalid, span.clone())?;
        self.build_gc_allocation(size, "gc.allocate", span)
    }

    /// The layout of a boxed syntax node: its representation followed by the
    /// hidden origin.
    pub(crate) fn syntax_node_box_type(
        &self,
        representation: BasicTypeEnum<'context>,
    ) -> StructType<'context> {
        self.context
            .struct_type(&[representation, self.context.i64_type().into()], false)
    }

    /// Allocates a syntax node box holding `representation` and `origin`
    /// (zero when `None`).
    pub(crate) fn build_syntax_node_box(
        &self,
        representation: BasicValueEnum<'context>,
        origin: Option<IntValue<'context>>,
        span: Span,
    ) -> CodeGenerationResult<PointerValue<'context>> {
        let box_type = self.syntax_node_box_type(representation.get_type());
        let size = self.target_data.get_abi_size(&box_type);
        let pointer = self.build_gc_allocation(
            self.size_type.const_int(size, false),
            "syntax.node",
            span.clone(),
        )?;
        let pointer_type = self.context.ptr_type(AddressSpace::default());
        let typed = self
            .builder
            .build_pointer_cast(pointer, pointer_type, "syntax.node.typed")
            .map_err(compiler_diagnostic)?;
        let field = self
            .builder
            .build_struct_gep(box_type, typed, 0, "syntax.node.representation")
            .map_err(compiler_diagnostic)?;
        self.builder
            .build_store(field, representation)
            .map_err(compiler_diagnostic)?;
        let origin_field = self
            .builder
            .build_struct_gep(box_type, typed, 1, "syntax.node.origin")
            .map_err(compiler_diagnostic)?;
        let origin = origin.unwrap_or_else(|| self.context.i64_type().const_zero());
        self.builder
            .build_store(origin_field, origin)
            .map_err(compiler_diagnostic)?;
        Ok(typed)
    }

    /// The address of the representation inside a syntax node box.
    pub(crate) fn syntax_node_representation_pointer(
        &self,
        pointer: PointerValue<'context>,
        representation: BasicTypeEnum<'context>,
    ) -> CodeGenerationResult<PointerValue<'context>> {
        let box_type = self.syntax_node_box_type(representation);
        let pointer_type = self.context.ptr_type(AddressSpace::default());
        let typed = self
            .builder
            .build_pointer_cast(pointer, pointer_type, "syntax.node.typed")
            .map_err(compiler_diagnostic)?;
        self.builder
            .build_struct_gep(box_type, typed, 0, "syntax.node.representation")
            .map_err(compiler_diagnostic)
    }

    /// The representation stored in a syntax node box.
    pub(crate) fn load_syntax_node_representation(
        &self,
        pointer: PointerValue<'context>,
        representation: BasicTypeEnum<'context>,
    ) -> CodeGenerationResult<BasicValueEnum<'context>> {
        let field = self.syntax_node_representation_pointer(pointer, representation)?;
        self.builder
            .build_load(representation, field, "syntax.node.value")
            .map_err(compiler_diagnostic)
    }

    /// The origin stored in a syntax node box.
    pub(crate) fn load_syntax_node_origin(
        &self,
        pointer: PointerValue<'context>,
        representation: BasicTypeEnum<'context>,
    ) -> CodeGenerationResult<IntValue<'context>> {
        let box_type = self.syntax_node_box_type(representation);
        let pointer_type = self.context.ptr_type(AddressSpace::default());
        let typed = self
            .builder
            .build_pointer_cast(pointer, pointer_type, "syntax.node.typed")
            .map_err(compiler_diagnostic)?;
        let field = self
            .builder
            .build_struct_gep(box_type, typed, 1, "syntax.node.origin")
            .map_err(compiler_diagnostic)?;
        self.builder
            .build_load(self.context.i64_type(), field, "syntax.node.origin")
            .map_err(compiler_diagnostic)
            .map(|value| value.into_int_value())
    }

    /// A copy of the box at `pointer` with a different origin.
    pub(crate) fn build_syntax_node_with_origin(
        &self,
        pointer: PointerValue<'context>,
        representation: BasicTypeEnum<'context>,
        origin: IntValue<'context>,
        span: Span,
    ) -> CodeGenerationResult<PointerValue<'context>> {
        let value = self.load_syntax_node_representation(pointer, representation)?;
        self.build_syntax_node_box(value, Some(origin), span)
    }

    /// Attaches a finalizer to a GC allocation.
    pub(crate) fn set_gc_finalizer(
        &self,
        pointer: inkwell::values::PointerValue<'context>,
        finalizer: inkwell::values::FunctionValue<'context>,
    ) -> CodeGenerationResult<()> {
        let setter_type = self.context.void_type().fn_type(
            &[
                self.context.ptr_type(AddressSpace::default()).into(),
                self.context.ptr_type(AddressSpace::default()).into(),
            ],
            false,
        );
        let setter = self
            .llvm_module
            .get_function("__staple_gc_set_finalizer")
            .unwrap_or_else(|| {
                self.llvm_module
                    .add_function("__staple_gc_set_finalizer", setter_type, None)
            });
        self.builder
            .build_direct_call(
                setter,
                &[
                    pointer.into(),
                    finalizer.as_global_value().as_pointer_value().into(),
                ],
                "gc.finalizer",
            )
            .map_err(compiler_diagnostic)?;
        Ok(())
    }

    /// Allocate an independently owned payload from the GC heap. The
    /// collector traces it through its owner like any managed object, so
    /// owners inside managed objects can form collectable cycles; the owner
    /// still releases it eagerly when dropped. Zero-sized values still get a
    /// distinct non-null allocation.
    pub(crate) fn build_unique_allocation(
        &self,
        size: inkwell::values::IntValue<'context>,
        span: Span,
    ) -> CodeGenerationResult<inkwell::values::PointerValue<'context>> {
        self.build_gc_allocation(size, "unique.allocate", span)
    }

    /// Keeps an owned payload alive while its only reference is a raw pointer
    /// the collector cannot see.
    pub(crate) fn pin_unique_payload(
        &self,
        pointer: PointerValue<'context>,
        span: Span,
    ) -> CodeGenerationResult<()> {
        self.call_gc_payload_runtime("__staple_gc_pin", pointer, span)
    }

    /// Undoes `pin_unique_payload` once an owner adopts the raw pointer again.
    pub(crate) fn unpin_unique_payload(
        &self,
        pointer: PointerValue<'context>,
        span: Span,
    ) -> CodeGenerationResult<()> {
        self.call_gc_payload_runtime("__staple_gc_unpin", pointer, span)
    }

    /// Frees an owned payload whose cleanup has already run.
    pub(crate) fn build_unique_free(
        &self,
        pointer: PointerValue<'context>,
        span: Span,
    ) -> CodeGenerationResult<()> {
        self.call_gc_payload_runtime("__staple_gc_release", pointer, span)
    }

    fn call_gc_payload_runtime(
        &self,
        name: &str,
        pointer: PointerValue<'context>,
        span: Span,
    ) -> CodeGenerationResult<()> {
        let function = self
            .llvm_module
            .get_function(name)
            .ok_or_else(|| Diagnostic::new(span, format!("missing Unique runtime `{name}`")))?;
        self.builder
            .build_direct_call(function, &[pointer.into()], "")
            .map_err(compiler_diagnostic)?;
        Ok(())
    }

    /// Emits an unconditional `llvm.trap` and an unreachable terminator.
    pub(crate) fn build_trap(&self, span: Span) -> CodeGenerationResult<()> {
        let trap = self
            .llvm_module
            .get_function("llvm.trap")
            .unwrap_or_else(|| {
                self.llvm_module.add_function(
                    "llvm.trap",
                    self.context.void_type().fn_type(&[], false),
                    None,
                )
            });
        self.builder
            .build_direct_call(trap, &[], "")
            .map(|_| ())
            .map_err(|error| Diagnostic::new(span, error.to_string()))
    }

    /// Multiplies two `USize` values, trapping on unsigned overflow.
    pub(crate) fn build_checked_mul(
        &self,
        left: IntValue<'context>,
        right: IntValue<'context>,
        span: Span,
    ) -> CodeGenerationResult<IntValue<'context>> {
        let size = self.size_type;
        let pair = self
            .context
            .struct_type(&[size.into(), self.context.bool_type().into()], false);
        let name = format!("llvm.umul.with.overflow.i{}", size.get_bit_width());
        let function = self.llvm_module.get_function(&name).unwrap_or_else(|| {
            self.llvm_module.add_function(
                &name,
                pair.fn_type(&[size.into(), size.into()], false),
                None,
            )
        });
        let result = self
            .builder
            .build_direct_call(function, &[left.into(), right.into()], "checked.mul")
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?
            .try_as_basic_value()
            .basic()
            .ok_or_else(|| Diagnostic::new(span.clone(), "checked multiply returned no value"))?
            .into_struct_value();
        let value = self
            .builder
            .build_extract_value(result, 0, "checked.mul.value")
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?
            .into_int_value();
        let overflow = self
            .builder
            .build_extract_value(result, 1, "checked.mul.overflow")
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?
            .into_int_value();
        self.builder
            .build_select(
                overflow,
                self.size_type.const_zero(),
                value,
                "checked.mul.checked",
            )
            .map(|value| value.into_int_value())
            .map_err(|error| Diagnostic::new(span, error.to_string()))
    }

    /// Branches to a trap when condition holds.
    pub(crate) fn build_trap_if(
        &self,
        condition: inkwell::values::IntValue<'context>,
        span: Span,
    ) -> CodeGenerationResult<()> {
        let current = self
            .builder
            .get_insert_block()
            .and_then(|block| block.get_parent())
            .ok_or_else(|| Diagnostic::new(span.clone(), "trap has no containing function"))?;
        let trap_block = self.context.append_basic_block(current, "trap");
        let continue_block = self.context.append_basic_block(current, "trap.continue");
        self.builder
            .build_conditional_branch(condition, trap_block, continue_block)
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
        self.builder.position_at_end(trap_block);
        let trap = self
            .llvm_module
            .get_function("llvm.trap")
            .unwrap_or_else(|| {
                self.llvm_module.add_function(
                    "llvm.trap",
                    self.context.void_type().fn_type(&[], false),
                    None,
                )
            });
        self.builder
            .build_direct_call(trap, &[], "")
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
        self.builder
            .build_unreachable()
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
        self.builder.position_at_end(continue_block);
        Ok(())
    }

    pub(crate) fn unit_value(&self) -> inkwell::values::AnyValueEnum<'context> {
        self.context
            .struct_type(&[], false)
            .const_zero()
            .as_any_value_enum()
    }

    pub(crate) fn increment_utf8_index(
        &self,
        slot: inkwell::values::PointerValue<'context>,
        index: inkwell::values::IntValue<'context>,
        destination: inkwell::basic_block::BasicBlock<'context>,
    ) -> CodeGenerationResult<()> {
        let next = self
            .builder
            .build_int_add(index, self.size_type.const_int(1, false), "next_index")
            .map_err(compiler_diagnostic)?;
        self.builder
            .build_store(slot, next)
            .map_err(compiler_diagnostic)?;
        self.builder
            .build_unconditional_branch(destination)
            .map_err(compiler_diagnostic)?;
        Ok(())
    }

    pub(crate) fn byte_in_range(
        &self,
        byte: inkwell::values::IntValue<'context>,
        minimum: u64,
        maximum: u64,
    ) -> CodeGenerationResult<inkwell::values::IntValue<'context>> {
        let ty = self.context.i8_type();
        let lower = self
            .builder
            .build_int_compare(
                inkwell::IntPredicate::UGE,
                byte,
                ty.const_int(minimum, false),
                "byte.lower",
            )
            .map_err(compiler_diagnostic)?;
        let upper = self
            .builder
            .build_int_compare(
                inkwell::IntPredicate::ULE,
                byte,
                ty.const_int(maximum, false),
                "byte.upper",
            )
            .map_err(compiler_diagnostic)?;
        self.builder
            .build_and(lower, upper, "byte.in_range")
            .map_err(compiler_diagnostic)
    }

    pub(crate) fn byte_equals(
        &self,
        byte: inkwell::values::IntValue<'context>,
        expected: u64,
    ) -> CodeGenerationResult<inkwell::values::IntValue<'context>> {
        self.builder
            .build_int_compare(
                inkwell::IntPredicate::EQ,
                byte,
                self.context.i8_type().const_int(expected, false),
                "byte.equals",
            )
            .map_err(compiler_diagnostic)
    }

    /// Allocates a NUL-terminated copy of a C-string payload with malloc.
    pub(crate) fn build_owned_c_string(
        &self,
        value: &str,
        span: Span,
    ) -> CodeGenerationResult<AnyValueEnum<'context>> {
        let source = self
            .builder
            .build_global_string_ptr(value, "c_string.literal")
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?
            .as_pointer_value();
        let length = self
            .size_type
            .const_int((value.len() as u64).saturating_add(1), false);
        let pointer = self
            .builder
            .build_array_malloc(self.context.i8_type(), length, "c_string.data")
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
        self.builder
            .build_memcpy(pointer, 1, source, 1, length)
            .map_err(|error| Diagnostic::new(span, error.to_string()))?;
        Ok(pointer.as_any_value_enum())
    }

    /// Defines length-delimited bytes without LLVM's C-string builder, which
    /// truncates input at an embedded NUL before creating the global.
    fn constant_bytes(&self, value: &str, name: &str) -> PointerValue<'context> {
        let bytes = self.context.const_string(value.as_bytes(), true);
        let global = self.llvm_module.add_global(bytes.get_type(), None, name);
        global.set_initializer(&bytes);
        global.set_constant(true);
        global.set_linkage(inkwell::module::Linkage::Private);
        global.as_pointer_value()
    }

    /// The emitter's String literal: a constant buffer header with the bytes
    /// inline, shared by every literal with the same text in this module. The
    /// caller decodes literal text.
    ///
    /// The conservative collector ignores pointers outside its own payloads,
    /// so the constant is never marked, finalized or swept. This relies on
    /// String being immutable and never released or pinned as a GC payload.
    pub(crate) fn build_string_literal(&self, value: &str) -> PointerValue<'context> {
        if let Some(pointer) = self.string_literals.borrow().get(value) {
            return *pointer;
        }
        let length = self.size_type.const_int(value.len() as u64, false);
        let bytes = self.context.const_string(value.as_bytes(), false);
        let constant = self
            .context
            .const_struct(&[length.into(), length.into(), bytes.into()], false);
        let global = self
            .llvm_module
            .add_global(constant.get_type(), None, "string");
        global.set_constant(true);
        global.set_unnamed_addr(true);
        global.set_linkage(inkwell::module::Linkage::Private);
        global.set_alignment(
            self.target_data
                .get_abi_alignment(&self.buffer_header_type(self.context.i8_type().into())),
        );
        global.set_initializer(&constant);
        let pointer = global.as_pointer_value();
        self.string_literals
            .borrow_mut()
            .insert(value.to_owned(), pointer);
        pointer
    }

    /// Copies `length` bytes at `source` into a fresh GC String.
    pub(crate) fn build_string_from_bytes(
        &self,
        source: inkwell::values::PointerValue<'context>,
        length: IntValue<'context>,
        span: Span,
    ) -> CodeGenerationResult<inkwell::values::PointerValue<'context>> {
        let (string, data) = self.build_string_allocation(length, span.clone())?;
        self.builder
            .build_memcpy(data, 1, source, 1, length)
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
        Ok(string)
    }

    /// The layout of a `@track_caller` reference position, the closure
    /// environment of such a function: `{ file bytes, file length, line,
    /// column }`.
    pub(crate) fn caller_site_type(&self) -> StructType<'context> {
        self.context.struct_type(
            &[
                self.context.ptr_type(AddressSpace::default()).into(),
                self.size_type.into(),
                self.context.i32_type().into(),
                self.context.i32_type().into(),
            ],
            false,
        )
    }

    /// The position a `@track_caller` function receives when its caller is
    /// not known, as through a run-time trait dictionary: file
    /// `UNKNOWN_CALLER_FILE`, line 0, column 0.
    pub(crate) fn unknown_caller_site(&self) -> PointerValue<'context> {
        self.caller_site_global(UNKNOWN_CALLER_FILE, 0, 0)
    }

    /// The private constant holding one reference position, shared by every
    /// reference to the same position in this module.
    pub(crate) fn caller_site_global(
        &self,
        file: &str,
        line: u32,
        column: u32,
    ) -> PointerValue<'context> {
        let key = (file.to_owned(), line, column);
        if let Some(pointer) = self.caller_sites.borrow().get(&key) {
            return *pointer;
        }
        let bytes = self.context.const_string(file.as_bytes(), false);
        let file_global = self
            .llvm_module
            .add_global(bytes.get_type(), None, "caller.file");
        file_global.set_constant(true);
        file_global.set_unnamed_addr(true);
        file_global.set_linkage(inkwell::module::Linkage::Private);
        file_global.set_initializer(&bytes);
        let value = self.context.const_struct(
            &[
                file_global.as_pointer_value().into(),
                self.size_type.const_int(file.len() as u64, false).into(),
                self.context
                    .i32_type()
                    .const_int(u64::from(line), false)
                    .into(),
                self.context
                    .i32_type()
                    .const_int(u64::from(column), false)
                    .into(),
            ],
            false,
        );
        let global = self
            .llvm_module
            .add_global(self.caller_site_type(), None, "caller.site");
        global.set_constant(true);
        global.set_unnamed_addr(true);
        global.set_linkage(inkwell::module::Linkage::Private);
        global.set_initializer(&value);
        let pointer = global.as_pointer_value();
        self.caller_sites.borrow_mut().insert(key, pointer);
        pointer
    }

    /// Allocates a String: a GC buffer header of U8 whose length and capacity
    /// are both `length`. Returns the header pointer and its (zeroed) data
    /// pointer for the caller to fill. U8 needs no finalizer.
    pub(crate) fn build_string_allocation(
        &self,
        length: inkwell::values::IntValue<'context>,
        span: Span,
    ) -> CodeGenerationResult<(
        inkwell::values::PointerValue<'context>,
        inkwell::values::PointerValue<'context>,
    )> {
        let byte: BasicTypeEnum<'context> = self.context.i8_type().into();
        let header = self.buffer_header_type(byte);
        self.trap_if_buffer_capacity_overflows(length, byte, header, span.clone())?;
        let string =
            self.build_buffer_allocation(length, byte, header, "string", false, span.clone())?;
        self.build_buffer_capacity_store(string, header, length, "string.capacity.slot")?;
        let length_slot = self
            .builder
            .build_struct_gep(header, string, 0, "string.length.slot")
            .map_err(compiler_diagnostic)?;
        self.builder
            .build_store(length_slot, length)
            .map_err(compiler_diagnostic)?;
        let data = self.buffer_data_pointer(string, byte)?;
        Ok((string, data))
    }

    /// The data pointer and byte length of a String.
    pub(crate) fn string_parts(
        &self,
        string: inkwell::values::PointerValue<'context>,
    ) -> CodeGenerationResult<(
        inkwell::values::PointerValue<'context>,
        inkwell::values::IntValue<'context>,
    )> {
        let byte: BasicTypeEnum<'context> = self.context.i8_type().into();
        let header = self.buffer_header_type(byte);
        let length =
            self.build_buffer_length(string, header, "string.length.slot", "string.length")?;
        let data = self.buffer_data_pointer(string, byte)?;
        Ok((data, length))
    }

    /// The emitter's integer binary builder with its SSA names
    /// (`{type}.add`/`.subtract`/`.multiply`/`.divide`/`.remainder`).
    ///
    /// Division and remainder are emitted unguarded. Their only callers are
    /// the `Divide` and `Remainder` implementations in `std.number`, which
    /// rule out a zero divisor and the overflowing `MIN / -1` and `MIN % -1`
    /// before calling the intrinsic.
    pub(crate) fn build_integer_binary(
        &self,
        integer: crate::IntegerType,
        operation: crate::IntegerBinaryOperation,
        left: inkwell::values::IntValue<'context>,
        right: inkwell::values::IntValue<'context>,
    ) -> CodeGenerationResult<inkwell::values::IntValue<'context>> {
        use crate::IntegerBinaryOperation;
        let name = match operation {
            IntegerBinaryOperation::Add => "add",
            IntegerBinaryOperation::Subtract => "subtract",
            IntegerBinaryOperation::Multiply => "multiply",
            IntegerBinaryOperation::Divide => "divide",
            IntegerBinaryOperation::Remainder => "remainder",
        };
        let name = format!("{}.{}", integer.intrinsic_name(), name);
        let signed = integer.is_signed();
        let value = match operation {
            IntegerBinaryOperation::Add => self.builder.build_int_add(left, right, &name),
            IntegerBinaryOperation::Subtract => self.builder.build_int_sub(left, right, &name),
            IntegerBinaryOperation::Multiply => self.builder.build_int_mul(left, right, &name),
            IntegerBinaryOperation::Divide if signed => {
                self.builder.build_int_signed_div(left, right, &name)
            }
            IntegerBinaryOperation::Divide => {
                self.builder.build_int_unsigned_div(left, right, &name)
            }
            IntegerBinaryOperation::Remainder if signed => {
                self.builder.build_int_signed_rem(left, right, &name)
            }
            IntegerBinaryOperation::Remainder => {
                self.builder.build_int_unsigned_rem(left, right, &name)
            }
        }
        .map_err(compiler_diagnostic)?;
        Ok(value)
    }

    /// The emitter's integer bitwise builder with its SSA names
    /// (`{type}.and`/`.or`/`.xor`/`.shift_left`/`.shift_right`). Right shifts
    /// are arithmetic for signed integers and logical for unsigned integers.
    /// Shift callers guarantee the count is in `0..Bits`; LLVM treats any
    /// other count as poison.
    pub(crate) fn build_integer_bitwise(
        &self,
        integer: crate::IntegerType,
        operation: crate::IntegerBitwiseOperation,
        left: inkwell::values::IntValue<'context>,
        right: inkwell::values::IntValue<'context>,
    ) -> CodeGenerationResult<inkwell::values::IntValue<'context>> {
        use crate::IntegerBitwiseOperation;
        let name = format!(
            "{}.{}",
            integer.intrinsic_name(),
            match operation {
                IntegerBitwiseOperation::And => "and",
                IntegerBitwiseOperation::Or => "or",
                IntegerBitwiseOperation::Xor => "xor",
                IntegerBitwiseOperation::ShiftLeft => "shift_left",
                IntegerBitwiseOperation::ShiftRight => "shift_right",
            }
        );
        let value = match operation {
            IntegerBitwiseOperation::And => self.builder.build_and(left, right, &name),
            IntegerBitwiseOperation::Or => self.builder.build_or(left, right, &name),
            IntegerBitwiseOperation::Xor => self.builder.build_xor(left, right, &name),
            IntegerBitwiseOperation::ShiftLeft => self.builder.build_left_shift(left, right, &name),
            IntegerBitwiseOperation::ShiftRight => {
                self.builder
                    .build_right_shift(left, right, integer.is_signed(), &name)
            }
        }
        .map_err(compiler_diagnostic)?;
        Ok(value)
    }

    /// The emitter's integer bitwise negation builder with its SSA name
    /// (`{type}.not`).
    pub(crate) fn build_integer_not(
        &self,
        integer: crate::IntegerType,
        value: inkwell::values::IntValue<'context>,
    ) -> CodeGenerationResult<inkwell::values::IntValue<'context>> {
        self.builder
            .build_not(value, &format!("{}.not", integer.intrinsic_name()))
            .map_err(compiler_diagnostic)
    }

    /// Emits wrapping integer arithmetic together with whether it overflowed,
    /// as the `(U8, T)` product the companion converts into `Option` or
    /// `(T, Bool)`.
    pub(crate) fn build_integer_overflowing(
        &self,
        integer: crate::IntegerType,
        operation: crate::IntegerOverflowOperation,
        left: inkwell::values::IntValue<'context>,
        right: inkwell::values::IntValue<'context>,
    ) -> CodeGenerationResult<BasicValueEnum<'context>> {
        use crate::IntegerOverflowOperation;
        let ty = self.compile_integer_type(integer);
        let signed = integer.is_signed();
        let operation = match operation {
            IntegerOverflowOperation::Add => "add",
            IntegerOverflowOperation::Subtract => "sub",
            IntegerOverflowOperation::Multiply => "mul",
        };
        let kind = if signed { "s" } else { "u" };
        let name = format!(
            "llvm.{kind}{operation}.with.overflow.i{}",
            ty.get_bit_width()
        );
        let pair = self
            .context
            .struct_type(&[ty.into(), self.context.bool_type().into()], false);
        let function = self.llvm_module.get_function(&name).unwrap_or_else(|| {
            self.llvm_module
                .add_function(&name, pair.fn_type(&[ty.into(), ty.into()], false), None)
        });
        let result = self
            .builder
            .build_direct_call(function, &[left.into(), right.into()], "integer.overflow")
            .map_err(compiler_diagnostic)?
            .try_as_basic_value()
            .basic()
            .ok_or_else(|| {
                Diagnostic::new(
                    Span::Compiler,
                    "integer overflow intrinsic returned no value",
                )
            })?
            .into_struct_value();
        let value = self
            .builder
            .build_extract_value(result, 0, "integer.overflow.value")
            .map_err(compiler_diagnostic)?
            .into_int_value();
        let overflow = self
            .builder
            .build_extract_value(result, 1, "integer.overflow.flag")
            .map_err(compiler_diagnostic)?
            .into_int_value();
        let status = self
            .builder
            .build_int_z_extend(overflow, self.context.i8_type(), "integer.overflow.status")
            .map_err(compiler_diagnostic)?;
        let product = crate::CheckedProductType::from_elements(
            false,
            Vec::new(),
            vec![
                crate::CheckedTypeElement {
                    name: None,
                    label: None,
                    value_type: crate::CheckedType::U8,
                    default: None,
                },
                crate::CheckedTypeElement {
                    name: None,
                    label: None,
                    value_type: crate::CheckedType::integer(integer),
                    default: None,
                },
            ],
            false,
        );
        self.build_checked_product_value(&product, &[status.into(), value.into()], Span::Compiler)
    }

    /// Emits a bit count and widens or truncates it to the companion's `U32`.
    pub(crate) fn build_integer_count(
        &self,
        integer: crate::IntegerType,
        operation: crate::IntegerCountOperation,
        value: inkwell::values::IntValue<'context>,
    ) -> CodeGenerationResult<inkwell::values::IntValue<'context>> {
        use crate::IntegerCountOperation;
        let ty = self.compile_integer_type(integer);
        let width = ty.get_bit_width();
        let (operation, zero_is_poison) = match operation {
            IntegerCountOperation::CountOnes => ("ctpop", None),
            IntegerCountOperation::LeadingZeros => ("ctlz", Some(false)),
            IntegerCountOperation::TrailingZeros => ("cttz", Some(false)),
        };
        let name = format!("llvm.{operation}.i{width}");
        let function = self.llvm_module.get_function(&name).unwrap_or_else(|| {
            let parameters = match zero_is_poison {
                Some(_) => vec![ty.into(), self.context.bool_type().into()],
                None => vec![ty.into()],
            };
            self.llvm_module
                .add_function(&name, ty.fn_type(&parameters, false), None)
        });
        let mut arguments = vec![value.into()];
        if let Some(zero_is_poison) = zero_is_poison {
            arguments.push(
                self.context
                    .bool_type()
                    .const_int(u64::from(zero_is_poison), false)
                    .into(),
            );
        }
        let count = self
            .builder
            .build_direct_call(function, &arguments, "integer.count")
            .map_err(compiler_diagnostic)?
            .try_as_basic_value()
            .basic()
            .ok_or_else(|| {
                Diagnostic::new(Span::Compiler, "bit count intrinsic returned no value")
            })?
            .into_int_value();
        let target = self.context.i32_type();
        let target_width = target.get_bit_width();
        if width < target_width {
            self.builder
                .build_int_z_extend(count, target, "integer.count.value")
                .map_err(compiler_diagnostic)
        } else if width > target_width {
            self.builder
                .build_int_truncate(count, target, "integer.count.value")
                .map_err(compiler_diagnostic)
        } else {
            Ok(count)
        }
    }

    /// Emits `swap_bytes` or `reverse_bits` within the integer's width.
    pub(crate) fn build_integer_unary(
        &self,
        integer: crate::IntegerType,
        operation: crate::IntegerUnaryOperation,
        value: inkwell::values::IntValue<'context>,
    ) -> CodeGenerationResult<inkwell::values::IntValue<'context>> {
        use crate::IntegerUnaryOperation;
        let ty = self.compile_integer_type(integer);
        let width = ty.get_bit_width();
        let operation = match operation {
            IntegerUnaryOperation::SwapBytes => "bswap",
            IntegerUnaryOperation::ReverseBits => "bitreverse",
        };
        if operation == "bswap" && width == 8 {
            return Ok(value);
        }
        let name = format!("llvm.{operation}.i{width}");
        let function = self.llvm_module.get_function(&name).unwrap_or_else(|| {
            self.llvm_module
                .add_function(&name, ty.fn_type(&[ty.into()], false), None)
        });
        self.builder
            .build_direct_call(function, &[value.into()], "integer.unary")
            .map_err(compiler_diagnostic)?
            .try_as_basic_value()
            .basic()
            .ok_or_else(|| {
                Diagnostic::new(Span::Compiler, "integer unary intrinsic returned no value")
            })
            .map(|value| value.into_int_value())
    }

    /// Emits a left or right rotation. The count is reduced to the integer's
    /// width and funnel shifts already take it modulo that width.
    pub(crate) fn build_integer_rotate(
        &self,
        integer: crate::IntegerType,
        direction: crate::IntegerRotateDirection,
        value: inkwell::values::IntValue<'context>,
        count: inkwell::values::IntValue<'context>,
    ) -> CodeGenerationResult<inkwell::values::IntValue<'context>> {
        use crate::IntegerRotateDirection;
        let ty = self.compile_integer_type(integer);
        let width = ty.get_bit_width();
        let count = if count.get_type().get_bit_width() < width {
            self.builder
                .build_int_z_extend(count, ty, "integer.rotate.count")
                .map_err(compiler_diagnostic)?
        } else if count.get_type().get_bit_width() > width {
            self.builder
                .build_int_truncate(count, ty, "integer.rotate.count")
                .map_err(compiler_diagnostic)?
        } else {
            count
        };
        let direction = match direction {
            IntegerRotateDirection::Left => "l",
            IntegerRotateDirection::Right => "r",
        };
        let name = format!("llvm.fsh{direction}.i{width}");
        let function = self.llvm_module.get_function(&name).unwrap_or_else(|| {
            self.llvm_module.add_function(
                &name,
                ty.fn_type(&[ty.into(), ty.into(), ty.into()], false),
                None,
            )
        });
        self.builder
            .build_direct_call(
                function,
                &[value.into(), value.into(), count.into()],
                "integer.rotate",
            )
            .map_err(compiler_diagnostic)?
            .try_as_basic_value()
            .basic()
            .ok_or_else(|| {
                Diagnostic::new(Span::Compiler, "integer rotate intrinsic returned no value")
            })
            .map(|value| value.into_int_value())
    }

    /// The emitter's integer compare builder with its SSA name
    /// (`{type}.compare`).
    pub(crate) fn build_integer_compare(
        &self,
        integer: crate::IntegerType,
        operation: crate::IntegerCompareOperation,
        left: inkwell::values::IntValue<'context>,
        right: inkwell::values::IntValue<'context>,
    ) -> CodeGenerationResult<inkwell::values::IntValue<'context>> {
        use crate::IntegerCompareOperation;
        let predicate = match (operation, integer.is_signed()) {
            (IntegerCompareOperation::Equal, _) => inkwell::IntPredicate::EQ,
            (IntegerCompareOperation::NotEqual, _) => inkwell::IntPredicate::NE,
            (IntegerCompareOperation::LessThan, true) => inkwell::IntPredicate::SLT,
            (IntegerCompareOperation::LessThan, false) => inkwell::IntPredicate::ULT,
            (IntegerCompareOperation::LessThanOrEqual, true) => inkwell::IntPredicate::SLE,
            (IntegerCompareOperation::LessThanOrEqual, false) => inkwell::IntPredicate::ULE,
            (IntegerCompareOperation::GreaterThan, true) => inkwell::IntPredicate::SGT,
            (IntegerCompareOperation::GreaterThan, false) => inkwell::IntPredicate::UGT,
            (IntegerCompareOperation::GreaterThanOrEqual, true) => inkwell::IntPredicate::SGE,
            (IntegerCompareOperation::GreaterThanOrEqual, false) => inkwell::IntPredicate::UGE,
        };
        self.builder
            .build_int_compare(
                predicate,
                left,
                right,
                &format!("{}.compare", integer.intrinsic_name()),
            )
            .map_err(compiler_diagnostic)
    }

    /// Emits floating-point arithmetic with the operation's stable SSA name.
    /// `min`, `max` and `copysign` call the corresponding LLVM intrinsic.
    pub(crate) fn build_float_binary(
        &self,
        float: crate::FloatType,
        operation: crate::FloatBinaryOperation,
        left: inkwell::values::FloatValue<'context>,
        right: inkwell::values::FloatValue<'context>,
    ) -> CodeGenerationResult<inkwell::values::FloatValue<'context>> {
        use crate::FloatBinaryOperation;
        let name = format!(
            "{}.{}",
            float.intrinsic_name(),
            match operation {
                FloatBinaryOperation::Add => "add",
                FloatBinaryOperation::Subtract => "subtract",
                FloatBinaryOperation::Multiply => "multiply",
                FloatBinaryOperation::Divide => "divide",
                FloatBinaryOperation::Remainder => "remainder",
                FloatBinaryOperation::Min => "min",
                FloatBinaryOperation::Max => "max",
                FloatBinaryOperation::CopySign => "copysign",
            }
        );
        let value = match operation {
            FloatBinaryOperation::Add => self
                .builder
                .build_float_add(left, right, &name)
                .map_err(compiler_diagnostic),
            FloatBinaryOperation::Subtract => self
                .builder
                .build_float_sub(left, right, &name)
                .map_err(compiler_diagnostic),
            FloatBinaryOperation::Multiply => self
                .builder
                .build_float_mul(left, right, &name)
                .map_err(compiler_diagnostic),
            FloatBinaryOperation::Divide => self
                .builder
                .build_float_div(left, right, &name)
                .map_err(compiler_diagnostic),
            FloatBinaryOperation::Remainder => self
                .builder
                .build_float_rem(left, right, &name)
                .map_err(compiler_diagnostic),
            FloatBinaryOperation::Min => self.build_float_intrinsic(
                float,
                "llvm.minnum",
                &[self.compile_float_type(float).into()],
                &[left.into(), right.into()],
                &name,
            ),
            FloatBinaryOperation::Max => self.build_float_intrinsic(
                float,
                "llvm.maxnum",
                &[self.compile_float_type(float).into()],
                &[left.into(), right.into()],
                &name,
            ),
            FloatBinaryOperation::CopySign => self.build_float_intrinsic(
                float,
                "llvm.copysign",
                &[self.compile_float_type(float).into()],
                &[left.into(), right.into()],
                &name,
            ),
        };
        value
    }

    /// Emits a one-operand float operation backed by an LLVM intrinsic.
    pub(crate) fn build_float_unary(
        &self,
        float: crate::FloatType,
        operation: crate::FloatUnaryOperation,
        value: inkwell::values::FloatValue<'context>,
    ) -> CodeGenerationResult<inkwell::values::FloatValue<'context>> {
        use crate::FloatUnaryOperation;
        let (suffix, intrinsic) = match operation {
            FloatUnaryOperation::Floor => ("floor", "llvm.floor"),
            FloatUnaryOperation::Ceil => ("ceil", "llvm.ceil"),
            FloatUnaryOperation::Trunc => ("trunc", "llvm.trunc"),
            FloatUnaryOperation::Round => ("round", "llvm.round"),
            FloatUnaryOperation::RoundEven => ("round_even", "llvm.roundeven"),
            FloatUnaryOperation::Abs => ("abs", "llvm.fabs"),
            FloatUnaryOperation::Sqrt => ("sqrt", "llvm.sqrt"),
        };
        let name = format!("{}.{suffix}", float.intrinsic_name());
        self.build_float_intrinsic(
            float,
            intrinsic,
            &[self.compile_float_type(float).into()],
            &[value.into()],
            &name,
        )
    }

    /// Emits a three-operand float operation backed by an LLVM intrinsic.
    pub(crate) fn build_float_ternary(
        &self,
        float: crate::FloatType,
        operation: crate::FloatTernaryOperation,
        first: inkwell::values::FloatValue<'context>,
        second: inkwell::values::FloatValue<'context>,
        third: inkwell::values::FloatValue<'context>,
    ) -> CodeGenerationResult<inkwell::values::FloatValue<'context>> {
        use crate::FloatTernaryOperation;
        let FloatTernaryOperation::MulAdd = operation;
        let name = format!("{}.mul_add", float.intrinsic_name());
        self.build_float_intrinsic(
            float,
            "llvm.fma",
            &[self.compile_float_type(float).into()],
            &[first.into(), second.into(), third.into()],
            &name,
        )
    }

    /// Reinterprets a float as its unsigned bit pattern.
    pub(crate) fn build_float_to_bits(
        &self,
        float: crate::FloatType,
        value: inkwell::values::FloatValue<'context>,
    ) -> CodeGenerationResult<inkwell::values::IntValue<'context>> {
        let integer = self.compile_integer_type(crate::typecheck::float_bits_integer(float));
        self.builder
            .build_bit_cast(
                value,
                integer,
                &format!("{}.to_bits", float.intrinsic_name()),
            )
            .map_err(compiler_diagnostic)
            .map(|value| value.into_int_value())
    }

    /// Reinterprets an unsigned bit pattern as a float.
    pub(crate) fn build_float_from_bits(
        &self,
        float: crate::FloatType,
        value: inkwell::values::IntValue<'context>,
    ) -> CodeGenerationResult<inkwell::values::FloatValue<'context>> {
        self.builder
            .build_bit_cast(
                value,
                self.compile_float_type(float),
                &format!("{}.from_bits", float.intrinsic_name()),
            )
            .map_err(compiler_diagnostic)
            .map(|value| value.into_float_value())
    }

    fn build_float_intrinsic(
        &self,
        float: crate::FloatType,
        intrinsic: &str,
        parameter_types: &[BasicTypeEnum<'context>],
        arguments: &[inkwell::values::BasicMetadataValueEnum<'context>],
        name: &str,
    ) -> CodeGenerationResult<inkwell::values::FloatValue<'context>> {
        let function = inkwell::intrinsics::Intrinsic::find(intrinsic)
            .and_then(|intrinsic| intrinsic.get_declaration(&self.llvm_module, parameter_types))
            .ok_or_else(|| {
                Diagnostic::new(
                    Span::Compiler,
                    format!(
                        "LLVM does not provide the `{intrinsic}` intrinsic for {}",
                        float.name()
                    ),
                )
            })?;
        self.builder
            .build_call(function, arguments, name)
            .map_err(compiler_diagnostic)
            .map(|call| {
                call.try_as_basic_value()
                    .expect_basic("float intrinsics return a value")
                    .into_float_value()
            })
    }

    /// The emitter's float compare builder with its SSA name (`{type}.compare`).
    pub(crate) fn build_float_compare(
        &self,
        float: crate::FloatType,
        operation: crate::IntegerCompareOperation,
        left: inkwell::values::FloatValue<'context>,
        right: inkwell::values::FloatValue<'context>,
    ) -> CodeGenerationResult<inkwell::values::IntValue<'context>> {
        use crate::IntegerCompareOperation;
        let predicate = match operation {
            IntegerCompareOperation::Equal => inkwell::FloatPredicate::OEQ,
            IntegerCompareOperation::NotEqual => inkwell::FloatPredicate::UNE,
            IntegerCompareOperation::LessThan => inkwell::FloatPredicate::OLT,
            IntegerCompareOperation::LessThanOrEqual => inkwell::FloatPredicate::OLE,
            IntegerCompareOperation::GreaterThan => inkwell::FloatPredicate::OGT,
            IntegerCompareOperation::GreaterThanOrEqual => inkwell::FloatPredicate::OGE,
        };
        self.builder
            .build_float_compare(
                predicate,
                left,
                right,
                &format!("{}.compare", float.intrinsic_name()),
            )
            .map_err(compiler_diagnostic)
    }

    /// The emitter's Bool builder: tag 0 (`False`) or 1 (`True`) in the two-arm sum.
    pub(crate) fn build_bool_value(
        &self,
        condition: inkwell::values::IntValue<'context>,
        sum_type: inkwell::types::StructType<'context>,
        span: Span,
    ) -> CodeGenerationResult<inkwell::values::AnyValueEnum<'context>> {
        // `Bool`'s tag is the condition itself: `False` is 0 and `True` is 1.
        let tag = self
            .builder
            .build_int_z_extend(condition, self.context.i32_type(), "bool.tag")
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
        self.builder
            .build_insert_value(sum_type.const_zero(), tag, 0, "bool.value")
            .map(|value| value.as_any_value_enum())
            .map_err(|error| Diagnostic::new(span, error.to_string()))
    }

    /// The emitter's symbol-initialization check: load the state byte and trap
    /// unless it is 2.
    pub(crate) fn build_initialization_check(
        &self,
        state_slot: inkwell::values::PointerValue<'context>,
        span: Span,
    ) -> CodeGenerationResult<()> {
        let state = self
            .builder
            .build_load(self.context.i8_type(), state_slot, "binding.state")
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?
            .into_int_value();
        let invalid = self
            .builder
            .build_int_compare(
                inkwell::IntPredicate::NE,
                state,
                self.context.i8_type().const_int(2, false),
                "binding.uninitialized",
            )
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
        self.build_trap_if(invalid, span)
    }

    /// The emitter's bounds-checked element pointer: trap when `position >= length`,
    /// then GEP. Shared by slice reads and other index paths.
    pub(crate) fn build_index_pointer(
        &self,
        pointer: inkwell::values::PointerValue<'context>,
        position: inkwell::values::IntValue<'context>,
        length: inkwell::values::IntValue<'context>,
        element_type: inkwell::types::BasicTypeEnum<'context>,
        span: Span,
    ) -> CodeGenerationResult<inkwell::values::PointerValue<'context>> {
        let out_of_bounds = self
            .builder
            .build_int_compare(
                inkwell::IntPredicate::UGE,
                position,
                length,
                "index.out_of_bounds",
            )
            .map_err(compiler_diagnostic)?;
        self.build_trap_if(out_of_bounds, span)?;
        unsafe {
            self.builder
                .build_gep(element_type, pointer, &[position], "index.element")
        }
        .map_err(compiler_diagnostic)
    }

    /// The length field of a SharedBuffer's header.
    pub(crate) fn build_shared_buffer_length(
        &self,
        buffer: inkwell::values::PointerValue<'context>,
        element_type: inkwell::types::BasicTypeEnum<'context>,
    ) -> CodeGenerationResult<inkwell::values::IntValue<'context>> {
        let header = self.buffer_header_type(element_type);
        self.build_buffer_length(
            buffer,
            header,
            "shared_buffer.length.slot",
            "shared_buffer.length",
        )
    }

    /// Bounds-check against the header length and return the element pointer.
    pub(crate) fn build_shared_buffer_get_shared(
        &self,
        buffer: inkwell::values::PointerValue<'context>,
        position: inkwell::values::IntValue<'context>,
        element_type: inkwell::types::BasicTypeEnum<'context>,
        span: Span,
    ) -> CodeGenerationResult<inkwell::values::PointerValue<'context>> {
        let length = self.build_shared_buffer_length(buffer, element_type)?;
        let data = self.buffer_data_pointer(buffer, element_type)?;
        self.build_index_pointer(data, position, length, element_type, span)
    }

    /// The emitter's `{code, environment}` closure value.
    pub(crate) fn build_closure_value(
        &self,
        code: inkwell::values::FunctionValue<'context>,
        environment: inkwell::values::PointerValue<'context>,
    ) -> CodeGenerationResult<inkwell::values::StructValue<'context>> {
        self.build_closure_value_at(code.as_global_value().as_pointer_value(), environment)
    }

    /// A closure over code known only as a pointer, such as a dictionary slot.
    pub(crate) fn build_closure_value_at(
        &self,
        code: inkwell::values::PointerValue<'context>,
        environment: inkwell::values::PointerValue<'context>,
    ) -> CodeGenerationResult<inkwell::values::StructValue<'context>> {
        let mut closure = self.closure_type().const_zero();
        closure = self
            .builder
            .build_insert_value(closure, code, 0, "closure.code")
            .map_err(|error| Diagnostic::new(Span::Compiler, error.to_string()))?
            .into_struct_value();
        self.builder
            .build_insert_value(closure, environment, 1, "closure.environment")
            .map(|value| value.into_struct_value())
            .map_err(|error| Diagnostic::new(Span::Compiler, error.to_string()))
    }

    /// The capture-environment struct layout: one field per capture, in capture
    /// order. `fields` are the per-capture storage types (`capture_field_type`
    /// in the lowered emitter).
    pub(crate) fn capture_environment_type(
        &self,
        fields: &[inkwell::types::BasicTypeEnum<'context>],
    ) -> inkwell::types::StructType<'context> {
        self.context.struct_type(fields, false)
    }

    /// Inserts one capture field with the SSA name capture.
    pub(crate) fn insert_capture(
        &self,
        environment: inkwell::values::StructValue<'context>,
        value: inkwell::values::BasicValueEnum<'context>,
        index: u32,
        span: Span,
    ) -> CodeGenerationResult<inkwell::values::StructValue<'context>> {
        self.builder
            .build_insert_value(environment, value, index, "capture")
            .map(|value| value.into_struct_value())
            .map_err(|error| Diagnostic::new(span, error.to_string()))
    }

    /// Allocates a capture environment on the GC heap and stores its fields.
    pub(crate) fn allocate_capture_environment(
        &self,
        environment_type: inkwell::types::StructType<'context>,
        environment_value: inkwell::values::StructValue<'context>,
        span: Span,
    ) -> CodeGenerationResult<inkwell::values::PointerValue<'context>> {
        let size = self.target_data.get_store_size(&environment_type);
        let pointer = self.build_gc_allocation(
            self.size_type.const_int(size, false),
            "closure.environment",
            span.clone(),
        )?;
        self.builder
            .build_store(pointer, environment_value)
            .map_err(|error| Diagnostic::new(span, error.to_string()))?;
        Ok(pointer)
    }

    /// Build a literal struct from the given values (a single value is returned
    /// unchanged; the empty product is a zero-sized struct only when the caller
    /// passes no values). Shared by the constructor and product paths.
    pub(crate) fn build_product_value(
        &self,
        values: &[inkwell::values::BasicValueEnum<'context>],
        span: Span,
    ) -> CodeGenerationResult<inkwell::values::BasicValueEnum<'context>> {
        if let [value] = values {
            return Ok(*value);
        }
        let types = values
            .iter()
            .map(inkwell::values::BasicValueEnum::get_type)
            .collect::<Vec<_>>();
        let mut product = self.context.struct_type(&types, false).const_zero();
        for (index, value) in values.iter().copied().enumerate() {
            product = self
                .builder
                .build_insert_value(product, value, index as u32, "product.element")
                .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?
                .into_struct_value();
        }
        Ok(product.into())
    }

    /// Builds a checked product using its run layout: each repeated run is one
    /// LLVM array field.
    pub(crate) fn build_checked_product_value(
        &self,
        product: &crate::CheckedProductType,
        values: &[inkwell::values::BasicValueEnum<'context>],
        span: Span,
    ) -> CodeGenerationResult<inkwell::values::BasicValueEnum<'context>> {
        let product = &crate::normalize_checked_product_runs(product.clone());
        if let [value] = values {
            return Ok(*value);
        }
        if product.runs.iter().all(|run| run.positions() == Some(1)) {
            return self.build_product_value(values, span);
        }
        let mut field_types = Vec::with_capacity(product.runs.len());
        let mut fields = Vec::with_capacity(product.runs.len());
        let mut values = values.iter().copied();
        for run in &product.runs {
            let element_type = self.compile_type(&run.element.value_type)?;
            let count = run.positions().unwrap_or(1);
            let group = values
                .by_ref()
                .take(count)
                .collect::<Vec<inkwell::values::BasicValueEnum<'context>>>();
            if group.len() != count {
                return Err(Diagnostic::new(
                    span.clone(),
                    "product value has fewer positions than its type",
                ));
            }
            if count == 1 {
                field_types.push(element_type);
                fields.push(group[0]);
            } else {
                let array_type = element_type.array_type(super::layout::llvm_array_length(count)?);
                let mut array = array_type.const_zero();
                for (index, value) in group.into_iter().enumerate() {
                    array = self
                        .builder
                        .build_insert_value(array, value, index as u32, "product.element")
                        .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?
                        .into_array_value();
                }
                field_types.push(array_type.into());
                fields.push(array.into());
            }
        }
        let product_type = self.context.struct_type(&field_types, false);
        let mut product_value = product_type.const_zero();
        for (index, value) in fields.into_iter().enumerate() {
            product_value = self
                .builder
                .build_insert_value(product_value, value, index as u32, "product.field")
                .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?
                .into_struct_value();
        }
        Ok(product_value.into())
    }

    /// Maps a product position to its LLVM struct field and, for a repeated
    /// run stored as an array, the element index within that field.
    pub(crate) fn product_field_position(
        &self,
        product_type: inkwell::types::StructType<'context>,
        position: usize,
    ) -> Option<(u32, Option<u32>)> {
        let mut remaining = position;
        for index in 0..product_type.count_fields() {
            let field = product_type.get_field_type_at_index(index)?;
            let count = if field.is_array_type() {
                field.into_array_type().len() as usize
            } else {
                1
            };
            if remaining < count {
                return Some((index, (count > 1).then_some(u32::try_from(remaining).ok()?)));
            }
            remaining -= count;
        }
        None
    }

    pub(crate) fn extract_product_element(
        &self,
        product: inkwell::values::StructValue<'context>,
        position: usize,
        name: &str,
    ) -> CodeGenerationResult<BasicValueEnum<'context>> {
        let (field, offset) = self
            .product_field_position(product.get_type(), position)
            .ok_or_else(|| Diagnostic::new(Span::Compiler, "product position out of range"))?;
        let value = self
            .builder
            .build_extract_value(product, field, name)
            .map_err(|error| Diagnostic::new(Span::Compiler, error.to_string()))?;
        match offset {
            Some(offset) => self
                .builder
                .build_extract_value(value.into_array_value(), offset, name)
                .map_err(|error| Diagnostic::new(Span::Compiler, error.to_string())),
            None => Ok(value),
        }
    }

    pub(crate) fn product_element_pointer(
        &self,
        product_type: inkwell::types::StructType<'context>,
        pointer: inkwell::values::PointerValue<'context>,
        position: usize,
        name: &str,
    ) -> CodeGenerationResult<inkwell::values::PointerValue<'context>> {
        let (field, offset) = self
            .product_field_position(product_type, position)
            .ok_or_else(|| Diagnostic::new(Span::Compiler, "product position out of range"))?;
        let field_pointer = self
            .builder
            .build_struct_gep(product_type, pointer, field, name)
            .map_err(|error| Diagnostic::new(Span::Compiler, error.to_string()))?;
        match offset {
            Some(offset) => {
                let array_type = product_type
                    .get_field_type_at_index(field)
                    .expect("field exists")
                    .into_array_type();
                let zero = self.context.i32_type().const_zero();
                let index = self.context.i32_type().const_int(offset as u64, false);
                unsafe {
                    self.builder
                        .build_gep(array_type, field_pointer, &[zero, index], name)
                }
                .map_err(|error| Diagnostic::new(Span::Compiler, error.to_string()))
            }
            None => Ok(field_pointer),
        }
    }

    pub(crate) fn entry_builder(&self) -> inkwell::builder::Builder<'context> {
        let builder = self.context.create_builder();
        let entry = self
            .builder
            .get_insert_block()
            .and_then(|block| block.get_parent())
            .and_then(|function| function.get_first_basic_block());
        if let Some(entry) = entry {
            match entry.get_first_instruction() {
                Some(first) => builder.position_before(&first),
                None => builder.position_at_end(entry),
            }
        }
        builder
    }

    /// Allocates storage for a concrete parameter type and stores its value.
    pub(crate) fn build_argument_temporary(
        &self,
        value: inkwell::values::BasicValueEnum<'context>,
        llvm_type: inkwell::types::BasicTypeEnum<'context>,
        name: &str,
        span: Span,
    ) -> CodeGenerationResult<inkwell::values::PointerValue<'context>> {
        let pointer = self
            .entry_builder()
            .build_alloca(llvm_type, name)
            .map_err(compiler_diagnostic)?;
        self.builder
            .build_store(pointer, value)
            .map_err(|error| Diagnostic::new(span, error.to_string()))?;
        Ok(pointer)
    }

    /// Formats a numeric value in a stack buffer and copies it to a GC String.
    pub(crate) fn build_numeric_to_string(
        &self,
        numeric: crate::NumericType,
        argument: inkwell::values::BasicValueEnum<'context>,
        span: Span,
    ) -> CodeGenerationResult<inkwell::values::AnyValueEnum<'context>> {
        let capacity = self.context.i32_type().const_int(128, false);
        let buffer = self
            .entry_builder()
            .build_array_alloca(self.context.i8_type(), capacity, "to_string.buffer")
            .map_err(compiler_diagnostic)?;
        let format = match numeric {
            crate::NumericType::Integer(integer) if integer.is_signed() => "%lld",
            crate::NumericType::Integer(_) => "%llu",
            crate::NumericType::Float(crate::FloatType::F32) => "%.9g",
            crate::NumericType::Float(crate::FloatType::F64) => "%.17g",
        };
        let format = self
            .builder
            .build_global_string_ptr(format, "to_string.format")
            .map_err(compiler_diagnostic)?
            .as_pointer_value();
        let formatted = match (numeric, argument) {
            (
                crate::NumericType::Integer(integer),
                inkwell::values::BasicValueEnum::IntValue(value),
            ) => {
                let bits = value.get_type().get_bit_width();
                let wide = if bits < 64 {
                    if integer.is_signed() {
                        self.builder.build_int_s_extend(
                            value,
                            self.context.i64_type(),
                            "to_string.integer",
                        )
                    } else {
                        self.builder.build_int_z_extend(
                            value,
                            self.context.i64_type(),
                            "to_string.integer",
                        )
                    }
                    .map_err(compiler_diagnostic)?
                } else {
                    value
                };
                inkwell::values::BasicValueEnum::IntValue(wide)
            }
            (
                crate::NumericType::Float(crate::FloatType::F32),
                inkwell::values::BasicValueEnum::FloatValue(value),
            ) => inkwell::values::BasicValueEnum::FloatValue(
                self.builder
                    .build_float_ext(value, self.context.f64_type(), "to_string.float")
                    .map_err(compiler_diagnostic)?,
            ),
            (
                crate::NumericType::Float(crate::FloatType::F64),
                inkwell::values::BasicValueEnum::FloatValue(value),
            ) => inkwell::values::BasicValueEnum::FloatValue(value),
            _ => {
                return Err(Diagnostic::new(
                    span,
                    "numeric conversion requires a numeric value",
                ));
            }
        };
        let snprintf_type = self.context.i32_type().fn_type(
            &[
                self.context.ptr_type(AddressSpace::default()).into(),
                self.size_type.into(),
                self.context.ptr_type(AddressSpace::default()).into(),
            ],
            true,
        );
        let snprintf = self.declare_named_function("snprintf", snprintf_type);
        let length = self
            .builder
            .build_direct_call(
                snprintf,
                &[
                    buffer.into(),
                    self.size_type.const_int(128, false).into(),
                    format.into(),
                    formatted.into(),
                ],
                "to_string.length",
            )
            .map_err(compiler_diagnostic)?
            .try_as_basic_value()
            .unwrap_basic()
            .into_int_value();
        let length = self
            .builder
            .build_int_z_extend(length, self.size_type, "to_string.size")
            .map_err(compiler_diagnostic)?;
        let (string, data) = self.build_string_allocation(length, span)?;
        self.builder
            .build_memcpy(data, 1, buffer, 1, length)
            .map_err(compiler_diagnostic)?;
        Ok(string.as_any_value_enum())
    }

    /// Concatenates two Strings into one GC allocation, checking length overflow.
    pub(crate) fn build_string_add(
        &self,
        left: inkwell::values::PointerValue<'context>,
        right: inkwell::values::PointerValue<'context>,
        span: Span,
    ) -> CodeGenerationResult<inkwell::values::AnyValueEnum<'context>> {
        let (left_pointer, left_length) = self.string_parts(left)?;
        let (right_pointer, right_length) = self.string_parts(right)?;
        let length = self
            .builder
            .build_int_add(left_length, right_length, "string.add.length")
            .map_err(compiler_diagnostic)?;
        let overflow = self
            .builder
            .build_int_compare(
                inkwell::IntPredicate::ULT,
                length,
                left_length,
                "string.add.overflow",
            )
            .map_err(compiler_diagnostic)?;
        self.build_trap_if(overflow, span.clone())?;
        let (string, pointer) = self.build_string_allocation(length, span.clone())?;
        self.builder
            .build_memcpy(pointer, 1, left_pointer, 1, left_length)
            .map_err(compiler_diagnostic)?;
        let right_target = unsafe {
            self.builder.build_gep(
                self.context.i8_type(),
                pointer,
                &[left_length],
                "string.add.right.target",
            )
        }
        .map_err(compiler_diagnostic)?;
        self.builder
            .build_memcpy(right_target, 1, right_pointer, 1, right_length)
            .map_err(compiler_diagnostic)?;
        Ok(string.as_any_value_enum())
    }

    /// Loads the value reached by following `payloads` (outermost first),
    /// loading the final payload as well. The lowered `Shared` access and nominal
    /// pattern paths share it.
    pub(crate) fn load_shared_payloads(
        &self,
        value: inkwell::values::AnyValueEnum<'context>,
        payloads: &[crate::CheckedType],
        span: Span,
    ) -> CodeGenerationResult<inkwell::values::BasicValueEnum<'context>> {
        let mut value = value_as_basic(value);
        for payload in payloads {
            let Some(inkwell::values::BasicValueEnum::PointerValue(pointer)) = value else {
                return Err(Diagnostic::new(
                    span.clone(),
                    "Shared value has an invalid representation",
                ));
            };
            let payload_type = self.compile_type(payload)?;
            value = Some(
                self.builder
                    .build_load(payload_type, pointer, "shared.payload")
                    .map_err(compiler_diagnostic)?,
            );
        }
        value.ok_or_else(|| Diagnostic::new(span, "Shared value has an invalid representation"))
    }

    /// The address of the payload reached by following `payloads`, leaving
    /// the final payload in place rather than loading it.
    pub(crate) fn shared_payload_pointer(
        &self,
        value: inkwell::values::AnyValueEnum<'context>,
        payloads: &[crate::CheckedType],
        span: Span,
    ) -> CodeGenerationResult<inkwell::values::PointerValue<'context>> {
        let mut pointer = match value_as_basic(value) {
            Some(inkwell::values::BasicValueEnum::PointerValue(pointer)) => pointer,
            _ => {
                return Err(Diagnostic::new(
                    span,
                    "Shared value has an invalid representation",
                ));
            }
        };
        for payload in &payloads[..payloads.len().saturating_sub(1)] {
            pointer = self
                .builder
                .build_load(self.compile_type(payload)?, pointer, "shared.payload")
                .map_err(compiler_diagnostic)?
                .into_pointer_value();
        }
        Ok(pointer)
    }

    /// Field 0 of a sum representation (the `i32` tag).
    pub(crate) fn build_sum_tag(
        &self,
        value: inkwell::values::StructValue<'context>,
        name: &str,
    ) -> CodeGenerationResult<inkwell::values::IntValue<'context>> {
        self.builder
            .build_extract_value(value, 0, name)
            .map(|value| value.into_int_value())
            .map_err(compiler_diagnostic)
    }

    /// Compare a sum tag against one alternative index.
    pub(crate) fn build_sum_tag_compare(
        &self,
        tag: inkwell::values::IntValue<'context>,
        index: usize,
        name: &str,
    ) -> CodeGenerationResult<inkwell::values::IntValue<'context>> {
        self.builder
            .build_int_compare(
                inkwell::IntPredicate::EQ,
                tag,
                self.context.i32_type().const_int(index as u64, false),
                name,
            )
            .map_err(compiler_diagnostic)
    }

    /// The alloca a sum coercion stores its result into, with its tag and
    /// payload projections.
    pub(crate) fn begin_sum_storage(
        &self,
        sum: &crate::CheckedSumType,
        span: &Span,
    ) -> CodeGenerationResult<SumStorageSlot<'context>> {
        let llvm_type = self.compile_sum_type(sum)?;
        let slot = self
            .entry_builder()
            .build_alloca(llvm_type, "sum.target")
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
        self.builder
            .build_store(slot, llvm_type.const_zero())
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
        let tag = self
            .builder
            .build_struct_gep(llvm_type, slot, 0, "sum.target.tag")
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
        let payload = self
            .builder
            .build_struct_gep(llvm_type, slot, 1, "sum.target.payload")
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
        let payload_type = llvm_type.get_field_type_at_index(1).ok_or_else(|| {
            internal_invariant(
                staple_syntax::Span::Compiler,
                "sum layout has a payload field at index 1",
            )
        })?;
        let alignment = self.target_data.get_abi_alignment(&payload_type);
        Ok(SumStorageSlot {
            llvm_type,
            slot,
            storage: super::layout::SumStorage {
                tag,
                payload,
                alignment,
            },
        })
    }

    /// Load the finished sum value out of its storage slot.
    pub(crate) fn load_sum_storage(
        &self,
        storage: &SumStorageSlot<'context>,
        span: &Span,
    ) -> CodeGenerationResult<inkwell::values::AnyValueEnum<'context>> {
        self.builder
            .build_load(storage.llvm_type, storage.slot, "sum.value")
            .map(|value| value.as_any_value_enum())
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))
    }

    /// Write the tag and
    /// memcpy the alternative into the payload field.
    pub(crate) fn store_sum_payload(
        &self,
        value: inkwell::values::AnyValueEnum<'context>,
        value_type: &crate::CheckedType,
        index: usize,
        storage: &super::layout::SumStorage<'context>,
        span: Span,
    ) -> CodeGenerationResult<()> {
        self.builder
            .build_store(
                storage.tag,
                self.context.i32_type().const_int(index as u64, false),
            )
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
        let source_type = self.compile_type(value_type)?;
        let source_value = value_as_basic(value).ok_or_else(|| {
            Diagnostic::new(span.clone(), "sum alternative is not a first-class value")
        })?;
        let source_slot = self
            .entry_builder()
            .build_alloca(source_type, "sum.source")
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
        self.builder
            .build_store(source_slot, source_value)
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
        let size = self
            .size_type
            .const_int(self.target_data.get_store_size(&source_type), false);
        self.builder
            .build_memcpy(
                storage.payload,
                storage.alignment,
                source_slot,
                self.target_data.get_abi_alignment(&source_type),
                size,
            )
            .map_err(|error| Diagnostic::new(span, error.to_string()))?;
        Ok(())
    }

    /// Memcpy the
    /// payload out and reinterpret it as the alternative type.
    pub(crate) fn extract_sum_alternative(
        &self,
        value: inkwell::values::StructValue<'context>,
        sum: &crate::CheckedSumType,
        index: usize,
        span: Span,
    ) -> CodeGenerationResult<inkwell::values::BasicValueEnum<'context>> {
        let sum_type = self.compile_sum_type(sum)?;
        let sum_slot = self
            .entry_builder()
            .build_alloca(sum_type, "sum.extract.source")
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
        self.builder
            .build_store(sum_slot, value)
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
        let payload = self
            .builder
            .build_struct_gep(sum_type, sum_slot, 1, "sum.extract.payload")
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
        let payload_type = sum_type.get_field_type_at_index(1).ok_or_else(|| {
            internal_invariant(
                staple_syntax::Span::Compiler,
                "sum layout has a payload field at index 1",
            )
        })?;
        let alternative = sum.alternatives.get(index).ok_or_else(|| {
            Diagnostic::new(span.clone(), "sum alternative index is out of bounds")
        })?;
        let alternative_type = self.compile_type(alternative)?;
        let alternative_slot = self
            .entry_builder()
            .build_alloca(alternative_type, "sum.extract.value")
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
        self.builder
            .build_memcpy(
                alternative_slot,
                self.target_data.get_abi_alignment(&alternative_type),
                payload,
                self.target_data.get_abi_alignment(&payload_type),
                self.size_type
                    .const_int(self.target_data.get_store_size(&alternative_type), false),
            )
            .map_err(|error| Diagnostic::new(span.clone(), error.to_string()))?;
        self.builder
            .build_load(alternative_type, alternative_slot, "sum.extract.result")
            .map_err(|error| Diagnostic::new(span, error.to_string()))
    }

    /// Tests a String against a literal using a length check and memcmp,
    /// branching to the supplied success or failure block.
    /// Branches on whether an integer-represented value, such as a `Char`,
    /// equals a literal pattern's decoded value.
    pub(crate) fn build_scalar_literal_pattern_compare(
        &self,
        value: inkwell::values::IntValue<'context>,
        scalar: u64,
        success: inkwell::basic_block::BasicBlock<'context>,
        failure: inkwell::basic_block::BasicBlock<'context>,
    ) -> CodeGenerationResult<()> {
        let expected = value.get_type().const_int(scalar, false);
        let matches = self
            .builder
            .build_int_compare(
                inkwell::IntPredicate::EQ,
                value,
                expected,
                "match.scalar.matches",
            )
            .map_err(compiler_diagnostic)?;
        self.builder
            .build_conditional_branch(matches, success, failure)
            .map(|_| ())
            .map_err(compiler_diagnostic)
    }

    pub(crate) fn build_string_literal_pattern_compare(
        &self,
        value: inkwell::values::PointerValue<'context>,
        literal: &str,
        success: inkwell::basic_block::BasicBlock<'context>,
        failure: inkwell::basic_block::BasicBlock<'context>,
        _span: Span,
    ) -> CodeGenerationResult<()> {
        let (pointer, length) = self.string_parts(value)?;
        let expected_length = self.size_type.const_int(literal.len() as u64, false);
        let length_matches = self
            .builder
            .build_int_compare(
                inkwell::IntPredicate::EQ,
                length,
                expected_length,
                "match.string.length_matches",
            )
            .map_err(compiler_diagnostic)?;
        let compare = self.context.append_basic_block(
            success.get_parent().ok_or_else(|| {
                internal_invariant(
                    staple_syntax::Span::Compiler,
                    "match block belongs to an LLVM function",
                )
            })?,
            "match.string.compare",
        );
        self.builder
            .build_conditional_branch(length_matches, compare, failure)
            .map_err(compiler_diagnostic)?;
        self.builder.position_at_end(compare);
        let expected = self.constant_bytes(literal, "match.string.literal");
        let memcmp_type = self.context.i32_type().fn_type(
            &[
                self.context.ptr_type(AddressSpace::default()).into(),
                self.context.ptr_type(AddressSpace::default()).into(),
                self.size_type.into(),
            ],
            false,
        );
        let memcmp = self.declare_named_function("memcmp", memcmp_type);
        let comparison = self
            .builder
            .build_direct_call(
                memcmp,
                &[pointer.into(), expected.into(), expected_length.into()],
                "match.string.bytes",
            )
            .map_err(compiler_diagnostic)?
            .try_as_basic_value()
            .unwrap_basic()
            .into_int_value();
        let matches = self
            .builder
            .build_int_compare(
                inkwell::IntPredicate::EQ,
                comparison,
                self.context.i32_type().const_zero(),
                "match.string.matches",
            )
            .map_err(compiler_diagnostic)?;
        self.builder
            .build_conditional_branch(matches, success, failure)
            .map_err(compiler_diagnostic)?;
        Ok(())
    }

    /// Shared bounds-checked structural load.
    pub(crate) fn build_index_load(
        &self,
        pointer: PointerValue<'context>,
        position: IntValue<'context>,
        length: IntValue<'context>,
        element: &crate::CheckedType,
        span: Span,
    ) -> CodeGenerationResult<BasicValueEnum<'context>> {
        let element_type = self.compile_type(element)?;
        let pointer =
            self.build_index_pointer(pointer, position, length, element_type, span.clone())?;
        self.builder
            .build_load(element_type, pointer, "index.value")
            .map_err(|error| Diagnostic::new(span, error.to_string()))
    }

    /// Shared heterogeneous product dispatch; the emitter supplies recorded coercions.
    pub(crate) fn begin_structural_index(
        &self,
        position: IntValue<'context>,
        length: usize,
        output: &crate::CheckedType,
        span: Span,
    ) -> CodeGenerationResult<StructuralIndexBlocks<'context>> {
        let llvm_length = self.size_type.const_int(length as u64, false);
        let out = self
            .builder
            .build_int_compare(
                inkwell::IntPredicate::UGE,
                position,
                llvm_length,
                "index.out_of_bounds",
            )
            .map_err(compiler_diagnostic)?;
        self.build_trap_if(out, span)?;
        let output_type = self.compile_type(output)?;
        let output_slot = self
            .entry_builder()
            .build_alloca(output_type, "index.result")
            .map_err(compiler_diagnostic)?;
        self.builder
            .build_store(output_slot, output_type.const_zero())
            .map_err(compiler_diagnostic)?;
        let function = self
            .builder
            .get_insert_block()
            .and_then(|block| block.get_parent())
            .ok_or_else(|| {
                Diagnostic::new(Span::Compiler, "structural index is not in a function")
            })?;
        let merge = self.context.append_basic_block(function, "index.done");
        let cases = (0..length)
            .map(|index| {
                (
                    self.size_type.const_int(index as u64, false),
                    self.context.append_basic_block(function, "index.case"),
                )
            })
            .collect::<Vec<_>>();
        self.builder
            .build_switch(position, merge, &cases)
            .map_err(compiler_diagnostic)?;
        Ok(StructuralIndexBlocks {
            output_type,
            slot: output_slot,
            merge,
            cases,
        })
    }

    /// Shared Done/Yield control-flow and result storage.
    pub(crate) fn begin_structural_next(
        &self,
        cursor: IntValue<'context>,
        length: usize,
        result: &crate::CheckedType,
    ) -> CodeGenerationResult<StructuralNextBlocks<'context>> {
        let llvm_length = self.size_type.const_int(length as u64, false);
        let in_range = self
            .builder
            .build_int_compare(
                inkwell::IntPredicate::ULT,
                cursor,
                llvm_length,
                "next.in_range",
            )
            .map_err(compiler_diagnostic)?;

        let function = self
            .builder
            .get_insert_block()
            .and_then(|block| block.get_parent())
            .ok_or_else(|| {
                Diagnostic::new(Span::Compiler, "structural next is not in a function")
            })?;
        let done_block = self.context.append_basic_block(function, "next.done");
        let dispatch_block = self.context.append_basic_block(function, "next.dispatch");
        let unreachable_block = self
            .context
            .append_basic_block(function, "next.unreachable");
        let merge = self.context.append_basic_block(function, "next.merge");

        let result_type = self.compile_type(result)?;
        let result_slot = self
            .entry_builder()
            .build_alloca(result_type, "next.result")
            .map_err(compiler_diagnostic)?;

        self.builder
            .build_conditional_branch(in_range, dispatch_block, done_block)
            .map_err(compiler_diagnostic)?;

        Ok(StructuralNextBlocks {
            result_type,
            slot: result_slot,
            done: done_block,
            dispatch: dispatch_block,
            unreachable: unreachable_block,
            merge,
        })
    }

    /// Dispatch to one recorded product element; impossible cursors are unreachable.
    pub(crate) fn begin_next_dispatch(
        &self,
        cursor: IntValue<'context>,
        length: usize,
        unreachable_block: BasicBlock<'context>,
    ) -> CodeGenerationResult<Vec<(IntValue<'context>, BasicBlock<'context>)>> {
        let function = unreachable_block.get_parent().ok_or_else(|| {
            Diagnostic::new(Span::Compiler, "structural next is not in a function")
        })?;
        let cases = (0..length)
            .map(|index| {
                (
                    self.size_type.const_int(index as u64, false),
                    self.context.append_basic_block(function, "next.case"),
                )
            })
            .collect::<Vec<_>>();
        self.builder
            .build_switch(cursor, unreachable_block, &cases)
            .map_err(compiler_diagnostic)?;

        self.builder.position_at_end(unreachable_block);
        self.builder
            .build_unreachable()
            .map_err(compiler_diagnostic)?;

        Ok(cases)
    }

    /// Shared null-environment call used by structural Debug delegates.
    pub(crate) fn build_debug_delegate(
        &self,
        function: inkwell::values::FunctionValue<'context>,
        value: BasicValueEnum<'context>,
        formatter: BasicValueEnum<'context>,
        name: &str,
    ) -> CodeGenerationResult<()> {
        self.builder
            .build_direct_call(
                function,
                &[
                    self.context
                        .ptr_type(AddressSpace::default())
                        .const_null()
                        .into(),
                    value.into(),
                    formatter.into(),
                ],
                name,
            )
            .map_err(compiler_diagnostic)?;
        Ok(())
    }

    /// The shared sum Debug dispatch skeleton.
    pub(crate) fn begin_debug_sum(
        &self,
        value: inkwell::values::StructValue<'context>,
        length: usize,
        span: Span,
    ) -> CodeGenerationResult<(
        inkwell::basic_block::BasicBlock<'context>,
        Vec<inkwell::basic_block::BasicBlock<'context>>,
    )> {
        let tag = self
            .builder
            .build_extract_value(value, 0, "debug.sum.tag")
            .map_err(compiler_diagnostic)?
            .into_int_value();
        let function = self
            .builder
            .get_insert_block()
            .and_then(|block| block.get_parent())
            .ok_or_else(|| Diagnostic::new(span, "sum Debug is not in a function"))?;
        let merge = self.context.append_basic_block(function, "debug.sum.done");
        let cases = (0..length)
            .map(|index| {
                (
                    self.context.i32_type().const_int(index as u64, false),
                    self.context.append_basic_block(function, "debug.sum.case"),
                )
            })
            .collect::<Vec<_>>();
        self.builder
            .build_switch(tag, merge, &cases)
            .map_err(compiler_diagnostic)?;
        Ok((merge, cases.into_iter().map(|(_, block)| block).collect()))
    }

    /// Allocates a String from literal text and invokes the bound Formatter.write.
    pub(crate) fn build_formatter_write_literal(
        &self,
        function: inkwell::values::FunctionValue<'context>,
        formatter: inkwell::values::BasicValueEnum<'context>,
        literal: &str,
        span: Span,
    ) -> CodeGenerationResult<()> {
        let source = self.constant_bytes(literal, "debug.literal");
        let length = self.size_type.const_int(literal.len() as u64, false);
        let (string, data) = self.build_string_allocation(length, span)?;
        self.builder
            .build_memcpy(data, 1, source, 1, length)
            .map_err(compiler_diagnostic)?;
        self.builder
            .build_direct_call(
                function,
                &[
                    self.context
                        .ptr_type(AddressSpace::default())
                        .const_null()
                        .into(),
                    formatter.into(),
                    string.into(),
                ],
                "formatter.write",
            )
            .map_err(compiler_diagnostic)?;
        Ok(())
    }

    /// Emits the runtime release of a dropped `Scheduler`, `Wait`, `Resolver`,
    /// or `CompletionToken`.
    pub(crate) fn build_runtime_release(
        &self,
        release: crate::RuntimeRelease,
        record: PointerValue<'context>,
        span: Span,
    ) -> CodeGenerationResult<()> {
        let name = match release {
            crate::RuntimeRelease::SchedulerDestroy => "__staple_sched_destroy",
            crate::RuntimeRelease::WaitDrop => "__staple_completion_wait_drop",
            crate::RuntimeRelease::ResolverDrop => "__staple_completion_resolver_drop",
            crate::RuntimeRelease::CompletionTokenRelease => "__staple_completion_token_release",
        };
        let pointer = self.context.ptr_type(AddressSpace::default());
        let function = self.declare_named_function(
            name,
            self.context.void_type().fn_type(&[pointer.into()], false),
        );
        self.builder
            .build_direct_call(function, &[record.into()], "")
            .map(|_| ())
            .map_err(|error| Diagnostic::new(span, error.to_string()))
    }

    /// Dropping a `Coroutine` value calls the frame's idempotent cleanup
    /// function through the header slot.
    pub(crate) fn build_coroutine_frame_cleanup(
        &self,
        frame: PointerValue<'context>,
        span: Span,
    ) -> CodeGenerationResult<()> {
        let header_type = self.coroutine_header_type();
        let pointer = self.context.ptr_type(AddressSpace::default());
        let cleanup_slot = self
            .builder
            .build_struct_gep(
                header_type,
                frame,
                super::layout::CORO_CLEANUP_FN,
                "coro.cleanup.slot",
            )
            .map_err(compiler_diagnostic)?;
        let cleanup_ptr = self
            .builder
            .build_load(pointer, cleanup_slot, "coro.cleanup.fn")
            .map_err(compiler_diagnostic)?
            .into_pointer_value();
        let cleanup_type = self.context.void_type().fn_type(&[pointer.into()], false);
        self.builder
            .build_indirect_call(cleanup_type, cleanup_ptr, &[frame.into()], "")
            .map(|_| ())
            .map_err(|error| Diagnostic::new(span, error.to_string()))
    }

    /// Opens a conditional drop: the live-flag branch, the `drop` block, and
    /// the continue block. Returns `(drop.live, drop.done)` and leaves the
    /// builder in the drop block with the live flag already cleared. The caller
    /// expands the glue, then calls [`Self::end_conditional_drop`].
    pub(crate) fn begin_conditional_drop(
        &self,
        live: PointerValue<'context>,
        span: Span,
    ) -> CodeGenerationResult<(BasicBlock<'context>, BasicBlock<'context>)> {
        let function = self
            .builder
            .get_insert_block()
            .and_then(|block| block.get_parent())
            .ok_or_else(|| Diagnostic::new(span, "drop is not in a function"))?;
        let drop_block = self.context.append_basic_block(function, "drop.live");
        let done_block = self.context.append_basic_block(function, "drop.done");
        let condition = self
            .builder
            .build_load(self.context.bool_type(), live, "drop.is_live")
            .map_err(compiler_diagnostic)?
            .into_int_value();
        self.builder
            .build_conditional_branch(condition, drop_block, done_block)
            .map_err(compiler_diagnostic)?;
        self.builder.position_at_end(drop_block);
        self.builder
            .build_store(live, self.context.bool_type().const_zero())
            .map_err(compiler_diagnostic)?;
        Ok((drop_block, done_block))
    }

    /// Close the skeleton [`Self::begin_conditional_drop`]
    /// opened.
    pub(crate) fn end_conditional_drop(
        &self,
        done_block: BasicBlock<'context>,
    ) -> CodeGenerationResult<()> {
        self.builder
            .build_unconditional_branch(done_block)
            .map_err(compiler_diagnostic)?;
        self.builder.position_at_end(done_block);
        Ok(())
    }

    /// Opens a conditional cell drop: the cell's state test and value load. The
    /// caller expands the loaded value's glue, then calls
    /// [`Self::end_conditional_cell_drop`].
    pub(crate) fn begin_conditional_cell_drop(
        &self,
        cell: PointerValue<'context>,
        llvm_value_type: BasicTypeEnum<'context>,
        span: Span,
    ) -> CodeGenerationResult<CellDropBlocks<'context>> {
        let cell_type = self
            .context
            .struct_type(&[llvm_value_type, self.context.i8_type().into()], false);
        let state = self
            .builder
            .build_struct_gep(cell_type, cell, 1, "cell.drop.state")
            .map_err(compiler_diagnostic)?;
        let live = self
            .builder
            .build_load(self.context.i8_type(), state, "cell.drop.live")
            .map_err(compiler_diagnostic)?
            .into_int_value();
        let live = self
            .builder
            .build_int_compare(
                inkwell::IntPredicate::EQ,
                live,
                self.context.i8_type().const_int(2, false),
                "cell.drop.is_live",
            )
            .map_err(compiler_diagnostic)?;
        let function = self
            .builder
            .get_insert_block()
            .and_then(|block| block.get_parent())
            .ok_or_else(|| Diagnostic::new(span, "cell drop outside a function"))?;
        let drop_block = self.context.append_basic_block(function, "cell.drop");
        let continue_block = self
            .context
            .append_basic_block(function, "cell.drop.continue");
        self.builder
            .build_conditional_branch(live, drop_block, continue_block)
            .map_err(compiler_diagnostic)?;
        self.builder.position_at_end(drop_block);
        let slot = self
            .builder
            .build_struct_gep(cell_type, cell, 0, "cell.drop.value")
            .map_err(compiler_diagnostic)?;
        let value = self
            .builder
            .build_load(llvm_value_type, slot, "cell.drop.loaded")
            .map_err(compiler_diagnostic)?;
        Ok(CellDropBlocks {
            value,
            state,
            continue_block,
        })
    }

    /// Clear the cell state and close the skeleton
    /// [`Self::begin_conditional_cell_drop`] opened.
    pub(crate) fn end_conditional_cell_drop(
        &self,
        blocks: &CellDropBlocks<'context>,
    ) -> CodeGenerationResult<()> {
        self.builder
            .build_store(blocks.state, self.context.i8_type().const_zero())
            .map_err(compiler_diagnostic)?;
        self.builder
            .build_unconditional_branch(blocks.continue_block)
            .map_err(compiler_diagnostic)?;
        self.builder.position_at_end(blocks.continue_block);
        Ok(())
    }

    /// The emitter finalizer bodies open with an `entry` block,
    /// position the builder there, and take the payload pointer parameter.
    /// Restores the caller's position with
    /// [`Self::finish_finalizer_function`].
    pub(crate) fn enter_finalizer_function(
        &self,
        function: FunctionValue<'context>,
        span: Span,
    ) -> CodeGenerationResult<FinalizerBody<'context>> {
        let previous_block = self.builder.get_insert_block();
        let entry = self.context.append_basic_block(function, "entry");
        self.builder.position_at_end(entry);
        let payload = function
            .get_first_param()
            .ok_or_else(|| Diagnostic::new(span, "finalizer payload parameter is missing"))?
            .into_pointer_value();
        Ok(FinalizerBody {
            previous_block,
            payload,
        })
    }

    /// Emit the finalizer's `ret void` and restore the
    /// caller's insertion point.
    pub(crate) fn finish_finalizer_function(
        &self,
        body: &FinalizerBody<'context>,
    ) -> CodeGenerationResult<()> {
        self.builder
            .build_return(None)
            .map_err(compiler_diagnostic)?;
        if let Some(block) = body.previous_block {
            self.builder.position_at_end(block);
        }
        Ok(())
    }

    /// Field 2 of a buffer header, the element data pointer.
    pub(crate) fn buffer_data_pointer(
        &self,
        buffer: PointerValue<'context>,
        element: BasicTypeEnum<'context>,
    ) -> CodeGenerationResult<PointerValue<'context>> {
        self.builder
            .build_struct_gep(self.buffer_header_type(element), buffer, 2, "buffer.data")
            .map_err(compiler_diagnostic)
    }

    /// The capacity overflow trap `Buffer.with_capacity`
    /// performs before allocating its header.
    pub(crate) fn trap_if_buffer_capacity_overflows(
        &self,
        capacity: IntValue<'context>,
        llvm_element: BasicTypeEnum<'context>,
        header: StructType<'context>,
        span: Span,
    ) -> CodeGenerationResult<()> {
        let offset = self
            .target_data
            .offset_of_element(&header, 2)
            .ok_or_else(|| {
                internal_invariant(
                    staple_syntax::Span::Compiler,
                    "buffer header layout has a data pointer at field 2",
                )
            })?;
        let stride = self.target_data.get_abi_size(&llvm_element);
        if stride == 0 {
            return Ok(());
        }
        let maximum = if self.size_type.get_bit_width() == 64 {
            u64::MAX
        } else {
            u32::MAX as u64
        };
        let maximum_capacity = (maximum - offset) / stride;
        let too_large = self
            .builder
            .build_int_compare(
                inkwell::IntPredicate::UGT,
                capacity,
                self.size_type.const_int(maximum_capacity, false),
                "buffer.capacity.overflow",
            )
            .map_err(compiler_diagnostic)?;
        self.build_trap_if(too_large, span)
    }

    /// Allocates the header shared by Buffer.with_capacity, Buffer.clone and
    /// Buffer.into_shared_buffer. The prefix distinguishes their SSA names. An `owned`
    /// buffer is a `Unique` allocation, released eagerly when dropped; a
    /// frozen buffer is a plain GC allocation.
    pub(crate) fn build_buffer_allocation(
        &self,
        capacity: IntValue<'context>,
        llvm_element: BasicTypeEnum<'context>,
        header: StructType<'context>,
        prefix: &str,
        owned: bool,
        span: Span,
    ) -> CodeGenerationResult<PointerValue<'context>> {
        let offset = self
            .target_data
            .offset_of_element(&header, 2)
            .ok_or_else(|| {
                internal_invariant(
                    staple_syntax::Span::Compiler,
                    "buffer header layout has a data pointer at field 2",
                )
            })?;
        let stride = self.target_data.get_abi_size(&llvm_element);
        let bytes = self
            .builder
            .build_int_mul(
                capacity,
                self.size_type.const_int(stride, false),
                &format!("{prefix}.element.bytes"),
            )
            .map_err(compiler_diagnostic)?;
        let no_element_bytes = self
            .builder
            .build_int_compare(
                inkwell::IntPredicate::EQ,
                bytes,
                self.size_type.const_zero(),
                &format!("{prefix}.no.element.bytes"),
            )
            .map_err(compiler_diagnostic)?;
        let bytes = self
            .builder
            .build_select(
                no_element_bytes,
                self.size_type.const_int(1, false),
                bytes,
                &format!("{prefix}.physical.element.bytes"),
            )
            .map_err(compiler_diagnostic)?
            .into_int_value();
        let bytes = self
            .builder
            .build_int_add(
                bytes,
                self.size_type.const_int(offset, false),
                &format!("{prefix}.allocation.bytes"),
            )
            .map_err(compiler_diagnostic)?;
        let buffer = if owned {
            self.build_unique_allocation(bytes, span.clone())?
        } else {
            self.build_gc_allocation(bytes, &format!("{prefix}.allocate"), span.clone())?
        };
        self.builder
            .build_memset(
                buffer,
                self.target_data.get_abi_alignment(&header),
                self.context.i8_type().const_zero(),
                bytes,
            )
            .map_err(|error| Diagnostic::new(span, error.to_string()))?;
        Ok(buffer)
    }

    /// The address of one buffer element within an
    /// already-computed data pointer.
    pub(crate) fn build_buffer_element_pointer(
        &self,
        data: PointerValue<'context>,
        llvm_element: BasicTypeEnum<'context>,
        index: IntValue<'context>,
        name: &str,
    ) -> CodeGenerationResult<PointerValue<'context>> {
        unsafe { self.builder.build_gep(llvm_element, data, &[index], name) }
            .map_err(compiler_diagnostic)
    }

    /// Load one buffer element through its element pointer,
    /// returning the element's address too (a pop clears it after moving out).
    pub(crate) fn build_buffer_element_load(
        &self,
        data: PointerValue<'context>,
        llvm_element: BasicTypeEnum<'context>,
        index: IntValue<'context>,
        pointer_name: &str,
        load_name: &str,
    ) -> CodeGenerationResult<(PointerValue<'context>, BasicValueEnum<'context>)> {
        let slot = self.build_buffer_element_pointer(data, llvm_element, index, pointer_name)?;
        let value = self
            .builder
            .build_load(llvm_element, slot, load_name)
            .map_err(compiler_diagnostic)?;
        Ok((slot, value))
    }

    /// Store one buffer element through its element pointer.
    pub(crate) fn build_buffer_element_store(
        &self,
        data: PointerValue<'context>,
        llvm_element: BasicTypeEnum<'context>,
        index: IntValue<'context>,
        value: BasicValueEnum<'context>,
        pointer_name: &str,
        span: Span,
    ) -> CodeGenerationResult<()> {
        let slot = self.build_buffer_element_pointer(data, llvm_element, index, pointer_name)?;
        self.builder
            .build_store(slot, value)
            .map(|_| ())
            .map_err(|error| Diagnostic::new(span, error.to_string()))
    }

    /// Load a buffer header length field (field 0).
    pub(crate) fn build_buffer_length(
        &self,
        buffer: PointerValue<'context>,
        header: StructType<'context>,
        slot_name: &str,
        load_name: &str,
    ) -> CodeGenerationResult<IntValue<'context>> {
        let slot = self
            .builder
            .build_struct_gep(header, buffer, 0, slot_name)
            .map_err(compiler_diagnostic)?;
        self.builder
            .build_load(self.size_type, slot, load_name)
            .map(|value| value.into_int_value())
            .map_err(compiler_diagnostic)
    }

    /// Load a buffer header capacity field (field 1).
    pub(crate) fn build_buffer_capacity(
        &self,
        buffer: PointerValue<'context>,
        header: StructType<'context>,
        slot_name: &str,
        load_name: &str,
    ) -> CodeGenerationResult<IntValue<'context>> {
        let slot = self
            .builder
            .build_struct_gep(header, buffer, 1, slot_name)
            .map_err(compiler_diagnostic)?;
        self.builder
            .build_load(self.size_type, slot, load_name)
            .map(|value| value.into_int_value())
            .map_err(compiler_diagnostic)
    }

    /// Store a buffer header capacity field (field 1).
    pub(crate) fn build_buffer_capacity_store(
        &self,
        buffer: PointerValue<'context>,
        header: StructType<'context>,
        capacity: IntValue<'context>,
        slot_name: &str,
    ) -> CodeGenerationResult<()> {
        let slot = self
            .builder
            .build_struct_gep(header, buffer, 1, slot_name)
            .map_err(compiler_diagnostic)?;
        self.builder
            .build_store(slot, capacity)
            .map(|_| ())
            .map_err(compiler_diagnostic)
    }

    /// The type-independent phi core the emitter uses for logical
    /// short-circuits and match merges.
    pub(crate) fn build_phi_value(
        &self,
        result_type: inkwell::types::BasicTypeEnum<'context>,
        incoming: &[(
            inkwell::values::BasicValueEnum<'context>,
            inkwell::basic_block::BasicBlock<'context>,
        )],
        name: &str,
    ) -> CodeGenerationResult<inkwell::values::BasicValueEnum<'context>> {
        let phi = self
            .builder
            .build_phi(result_type, name)
            .map_err(compiler_diagnostic)?;
        let incoming = incoming
            .iter()
            .map(|(value, block)| (value as &dyn inkwell::values::BasicValue<'context>, *block))
            .collect::<Vec<_>>();
        phi.add_incoming(&incoming);
        Ok(phi.as_basic_value())
    }
}

/// A sum-coercion storage slot and its tag/payload views.
pub(crate) struct SumStorageSlot<'context> {
    pub llvm_type: inkwell::types::StructType<'context>,
    pub slot: inkwell::values::PointerValue<'context>,
    pub storage: super::layout::SumStorage<'context>,
}

/// [`Backend::begin_structural_index`]'s output: the result slot
/// and its type, the merge block, and one `(position, block)` case per element.
pub(crate) struct StructuralIndexBlocks<'context> {
    pub output_type: BasicTypeEnum<'context>,
    pub slot: PointerValue<'context>,
    pub merge: BasicBlock<'context>,
    pub cases: Vec<(IntValue<'context>, BasicBlock<'context>)>,
}

/// [`Backend::begin_structural_next`]'s output: the result slot and
/// its type, and the `Done`, dispatch, unreachable, and merge blocks.
pub(crate) struct StructuralNextBlocks<'context> {
    pub result_type: BasicTypeEnum<'context>,
    pub slot: PointerValue<'context>,
    pub done: BasicBlock<'context>,
    pub dispatch: BasicBlock<'context>,
    pub unreachable: BasicBlock<'context>,
    pub merge: BasicBlock<'context>,
}

/// The state [`Backend::begin_conditional_cell_drop`] opened:
/// the loaded cell value, its state byte, and the merge block.
pub(crate) struct CellDropBlocks<'context> {
    pub value: BasicValueEnum<'context>,
    pub state: PointerValue<'context>,
    pub continue_block: BasicBlock<'context>,
}

/// The state [`Backend::enter_finalizer_function`] opened.
pub(crate) struct FinalizerBody<'context> {
    pub previous_block: Option<BasicBlock<'context>>,
    pub payload: PointerValue<'context>,
}

pub(crate) fn value_as_basic(
    value: inkwell::values::AnyValueEnum<'_>,
) -> Option<inkwell::values::BasicValueEnum<'_>> {
    use inkwell::values::AnyValueEnum;
    match value {
        AnyValueEnum::ArrayValue(value) => Some(value.into()),
        AnyValueEnum::FloatValue(value) => Some(value.into()),
        AnyValueEnum::FunctionValue(value) => {
            Some(value.as_global_value().as_pointer_value().into())
        }
        AnyValueEnum::IntValue(value) => Some(value.into()),
        AnyValueEnum::PointerValue(value) => Some(value.into()),
        AnyValueEnum::StructValue(value) => Some(value.into()),
        AnyValueEnum::VectorValue(value) => Some(value.into()),
        _ => None,
    }
}

mod coroutines;
pub(crate) use coroutines::{CoroutineFrameType, CoroutineResumeEntry, ExternalAwaitKind};
